//! Settling: the one place that derives lane terms, funding, readiness and order positions,
//! once per touched lane and account at the end of every input.

use alloy_primitives::U256;

use crate::{Effects, EntryId, Pool, Status, Terms};

impl<T> Pool<T> {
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

    /// Prefix minimums of the rank terms and prefix maximum of arrival, along the lane.
    fn derive_terms(&mut self, lane: crate::LaneIdx) {
        let Some(state) = self.lanes.get(lane.0) else { return };
        let mut prefix: Option<Terms> = None;
        let mut moved_accounts = Vec::new();
        for id in &state.txs {
            let entry = &mut self.entries[id.0];
            let own = crate::Entry::<T>::own_terms(&entry.fees, entry.seq);
            let terms = prefix.map_or(own, |prefix| Terms {
                tip: prefix.tip.min(own.tip),
                cap: prefix.cap.min(own.cap),
                arrival: prefix.arrival.max(own.arrival),
            });
            if entry.terms.arrival != terms.arrival || entry.status.is_none() {
                moved_accounts.extend(entry.charges.iter().map(|live| live.account));
            }
            entry.terms = terms;
            prefix = Some(terms);
        }
        for account in moved_accounts {
            self.touch_account(account);
        }
    }

    /// Walks the charges on one account in funding order (arrival, then nonce) and marks the
    /// ones its balance no longer covers. Every pooled charge counts, Ready or Parked, so the
    /// rule has no fixed point to solve.
    fn fund(&mut self, account: crate::AccountIdx) {
        let Some(state) = self.accounts.get_mut(account.0) else { return };
        state.dirty = false;
        let entries = &self.entries;
        state.charged.sort_unstable_by_key(|(id, _)| {
            let entry = &entries[id.0];
            (entry.terms.arrival, entry.nonce)
        });
        let balance = state.state.balance;
        let mut sum = U256::ZERO;
        let mut changed: Vec<EntryId> = Vec::new();
        for &(id, index) in &self.accounts[account.0].charged {
            let entry = &mut self.entries[id.0];
            let live = &mut entry.charges[index as usize];
            sum = sum.saturating_add(live.cost);
            let short = sum > balance;
            if live.short != short {
                live.short = short;
                let was_short = entry.short > 0;
                if short {
                    entry.short += 1;
                } else {
                    entry.short -= 1;
                }
                if was_short != (entry.short > 0) {
                    changed.push(id);
                }
            }
        }
        for id in changed {
            let lane = self.entries[id.0].lane;
            self.touch_lane(lane);
        }
    }

    /// The Ready prefix of a lane, and every member's status and place in the order.
    fn derive_readiness(&mut self, lane: crate::LaneIdx, fx: &mut Effects<T>) {
        let Some(state) = self.lanes.get_mut(lane.0) else { return };
        state.dirty = false;
        let mut ready = 0u16;
        for (index, id) in state.txs.iter().enumerate() {
            let entry = &self.entries[id.0];
            let in_order = state.next.is_none_or(|next| entry.nonce == next + index as u64);
            if !in_order || !entry.waits().is_empty() {
                break;
            }
            ready += 1;
        }
        state.ready = ready;
        for (index, id) in state.txs.iter().enumerate() {
            let status = if index < usize::from(ready) { Status::Ready } else { Status::Parked };
            let entry = &mut self.entries[id.0];
            let place = self.order.place(entry.budget, status, entry.terms, entry.nonce, *id);
            if entry.place != Some(place) {
                if let Some(old) = entry.place {
                    self.order.remove(old);
                }
                self.order.insert(place);
                entry.place = Some(place);
            }
            if entry.status != Some(status) {
                entry.status = Some(status);
                fx.moved.push((entry.hash, status));
            }
        }
    }
}
