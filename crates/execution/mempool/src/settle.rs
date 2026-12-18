//! Settling: the one place that derives lane terms, funding, readiness and order positions,
//! once per touched lane and account at the end of every input.

use std::sync::Arc;

use alloy_primitives::U256;

use crate::{
    AccountIdx, Conditional, Effects, EntryId, Lane, LaneIdx, Pool, Status, Terms, Wakeable,
};

impl<T: Conditional> Pool<T> {
    /// Recomputes everything derived for the lanes and accounts the input touched, in
    /// dependency order: lane terms, then funding (which orders charges by those terms), then
    /// readiness and order positions (which read funding).
    pub(crate) fn settle(&mut self, fx: &mut Effects<T>) {
        let mut lanes = core::mem::take(&mut self.dirty_lanes);
        for lane in &lanes {
            self.derive_terms(*lane);
        }
        let accounts = core::mem::take(&mut self.dirty_accounts);
        for account in accounts {
            self.fund(account);
        }
        lanes.append(&mut self.dirty_lanes);
        for lane in lanes {
            self.derive_readiness(lane, fx);
        }
    }

    /// Prefix minimums of the rank terms and prefix maximum of arrival, along the lane, and
    /// whether a nonce gap is ahead of each transaction. A change of either changes the funding
    /// of the transaction's accounts.
    fn derive_terms(&mut self, lane: LaneIdx) {
        let Some(state) = self.lanes.get(lane) else { return };
        let next_nonce = self.lane_next_nonce(state);
        let mut prefix: Option<Terms> = None;
        let mut moved_accounts = Vec::new();
        for (index, id) in state.txs.iter().enumerate() {
            let entry = &mut self.entries[*id];
            let own = Terms::own(&entry.fees, entry.seq);
            let terms = prefix.map_or(own, |prefix| prefix.then(own));
            let contiguous = Lane::in_order(next_nonce, index, entry.nonce);
            if entry.contiguous != contiguous || entry.terms.arrival != terms.arrival {
                moved_accounts.extend(entry.charges.iter().map(|live| live.account));
            }
            entry.contiguous = contiguous;
            entry.terms = terms;
            prefix = Some(terms);
        }
        for account in moved_accounts {
            self.touch_account(account);
        }
    }

    /// Walks the charges on one account in funding order (arrival, then nonce) and marks the
    /// ones its balance no longer covers. Every pooled charge with no nonce gap ahead of it in
    /// its lane counts, Ready or Parked, so the rule has no fixed point to solve. A charge behind
    /// a gap cannot execute, so it neither counts nor waits for funds: a payer's balance is not
    /// held by a transaction that cannot run. Admission still refuses a transaction an account
    /// cannot pay for alone.
    fn fund(&mut self, account: AccountIdx) {
        let Some(state) = self.accounts.get_mut(account) else { return };
        state.dirty = false;
        let entries = &self.entries;
        state.charged.sort_unstable_by_key(|(id, _)| {
            let entry = &entries[*id];
            (entry.terms.arrival, entry.nonce)
        });
        let balance = state.state.balance;
        let mut sum = U256::ZERO;
        let mut changed: Vec<EntryId> = Vec::new();
        for &(id, index) in &self.accounts[account].charged {
            let entry = &mut self.entries[id];
            let live = &mut entry.charges[index as usize];
            let short = entry.contiguous && {
                sum = sum.saturating_add(live.cost);
                sum > balance
            };
            if live.short != short {
                live.short = short;
                changed.push(id);
            }
        }
        for id in changed {
            let lane = self.entries[id].lane;
            self.touch_lane(lane);
        }
    }

    /// The Ready prefix of a lane, its wakeable transaction, whether a transaction can follow
    /// that one ([`Pool::successors`]), and every member's status and place in the order. The
    /// wake record changes only when the wakeable transaction, its
    /// terms or its unmet conditions do, so a flip that leaves them as they were costs the index
    /// nothing.
    fn derive_readiness(&mut self, lane: LaneIdx, fx: &mut Effects<T>) {
        let Some(next_nonce) = self.lanes.get(lane).map(|state| self.lane_next_nonce(state)) else {
            return;
        };
        let state = &mut self.lanes[lane];
        state.dirty = false;
        let ready = state
            .txs
            .iter()
            .enumerate()
            .take_while(|(index, id)| {
                let entry = &self.entries[**id];
                Lane::in_order(next_nonce, *index, entry.nonce) && entry.waits().is_empty()
            })
            .count();
        state.ready = ready;
        let wakeable = state
            .txs
            .get(ready)
            .map(|id| &self.entries[*id])
            .filter(|entry| Lane::in_order(next_nonce, ready, entry.nonce))
            .and_then(|entry| Some((entry, entry.waits_only_on()?)));
        let followed = wakeable.is_some()
            && state.txs.get(ready + 1).is_some_and(|id| {
                let entry = &self.entries[*id];
                entry.contiguous && entry.can_follow()
            });
        if followed {
            self.followed.insert(lane);
        } else if state.wakeable.is_some() {
            self.followed.remove(&lane);
        }
        let record = wakeable.map(|(entry, unmet)| (entry.hash, entry.terms, unmet));
        if state.wakeable != record {
            if let Some((old, ..)) = state.wakeable
                && Some(old) != record.map(|(hash, ..)| hash)
            {
                fx.wake.push((old, None));
            }
            if let Some((entry, unmet)) = wakeable {
                let record = Wakeable::new(entry, state.key, unmet);
                fx.wake.push((entry.hash, Some(Arc::new(record))));
            }
            state.wakeable = record;
        }
        for (index, id) in state.txs.iter().enumerate() {
            let status = if index < ready { Status::Ready } else { Status::Parked };
            let entry = &mut self.entries[*id];
            let place = self.order.place(entry.budget, status, entry.terms, entry.nonce, *id);
            if entry.place != place {
                self.order.remove(entry.place);
                self.order.insert(place);
                if entry.place.status != status {
                    fx.moved.push((entry.hash, status));
                }
                entry.place = place;
            }
        }
    }
}
