//! A full recomputation of every derived value, compared with what the pool maintains
//! incrementally. Used by tests after every input; cheap enough to run on a sample in production.

use alloy_primitives::U256;

use crate::{CondKind, CondRef, Env, Key, Lane, LaneKey, Pool, Status, Terms, Usage};

/// A derived value the pool maintains differs from its recomputation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("pool audit failed: {0}")]
pub struct AuditError(pub String);

macro_rules! ensure {
    ($cond:expr, $($arg:tt)+) => {
        if !$cond {
            return Err(AuditError(format!($($arg)+)));
        }
    };
}

impl<T> Pool<T> {
    /// Recomputes every derived value from the entries and compares it with the pool's own.
    pub fn audit(&self) -> Result<(), AuditError> {
        ensure!(self.dirty_lanes.is_empty() && self.dirty_accounts.is_empty(), "unsettled input");
        ensure!(self.by_hash.len() == self.entries.len(), "hash index size");
        let mut usage = [Usage::default(); 2];
        let mut indexed = 0;
        for (id, entry) in self.entries.iter() {
            ensure!(self.by_hash.get(&entry.hash) == Some(&id), "hash index of {id:?}");
            let used = &mut usage[entry.budget.index()];
            used.count += 1;
            used.bytes += entry.size as usize;
            ensure!(!entry.left_out || entry.status() == Status::Parked, "left out of {id:?}");

            let (mut below_base_fee, mut unmet) = (false, 0);
            for (index, live) in entry.conds.iter().enumerate() {
                let key = live.pred.key;
                let value = self.watches.value(key).or_else(|| self.env.value(key));
                let Some(value) = value else {
                    return Err(AuditError(format!("unwatched key of {id:?}")));
                };
                let holds = live.pred.holds(value);
                ensure!(live.holds == holds, "truth of condition {index} of {id:?}");
                indexed += 1;
                let cond = CondRef { entry: id, index: index as u8 };
                ensure!(self.watches.contains(live.pred, cond), "index of {id:?}");
                match live.kind {
                    CondKind::BaseFee => below_base_fee |= !holds,
                    CondKind::Builtin | CondKind::User => unmet += u16::from(!holds),
                }
            }
            ensure!(
                entry.below_base_fee == below_base_fee && entry.unmet == unmet,
                "waits of {id:?}"
            );

            let mut short = 0;
            for (index, live) in entry.charges.iter().enumerate() {
                let account = self.accounts.get(live.account);
                ensure!(account.is_some(), "account of {id:?}");
                ensure!(
                    account.is_some_and(|account| account.charged.contains(&(id, index as u8))),
                    "charge list of {id:?}"
                );
                ensure!(live.cost == live.cost_at(&entry.fees, &self.env.prices), "cost of {id:?}");
                short += u8::from(live.short);
            }
            ensure!(entry.short == short, "short count of {id:?}");
            ensure!(
                self.lanes.get(entry.lane).is_some_and(|lane| lane.txs.contains(&id)),
                "lane of {id:?}"
            );
            if let Some(LaneKey::Nonce(sender)) = self.lanes.get(entry.lane).map(|lane| lane.key) {
                let address = self.accounts[entry.charges[0].account].address;
                ensure!(address == sender, "lane sender of {id:?}");
            }
        }
        ensure!(usage == self.usage, "budget usage");
        ensure!(indexed == self.watches.len(), "condition index size");

        for key in Env::KEYS {
            if let Some(value) = self.watches.value(key) {
                ensure!(Some(value) == self.env.value(key), "watched {key:?}");
            }
        }

        for (index, account) in self.accounts.iter() {
            ensure!(self.account_ids.get(&account.address) == Some(&index), "account index");
            ensure!(!account.charged.is_empty(), "empty account {:?}", account.address);
            ensure!(account.charged.len() <= self.config.max_account_txs.get(), "account cap");
            for key in [Key::Balance(account.address), Key::Nonce(account.address)] {
                if let Some(value) = self.watches.value(key) {
                    let state = match key {
                        Key::Balance(_) => account.state.balance,
                        _ => U256::from(account.state.nonce),
                    };
                    ensure!(value == state, "watched {key:?}");
                }
            }
            let mut charged = account.charged.clone();
            charged.sort_unstable_by_key(|(id, _)| {
                let entry = &self.entries[*id];
                (entry.terms.arrival, entry.nonce)
            });
            let mut sum = U256::ZERO;
            for (id, index) in charged {
                let live = &self.entries[id].charges[index as usize];
                sum = sum.saturating_add(live.cost);
                ensure!(live.short == (sum > account.state.balance), "funding of {id:?}");
            }
        }
        ensure!(self.account_ids.len() == self.accounts.len(), "account index size");

        for (index, lane) in self.lanes.iter() {
            ensure!(self.lane_ids.get(&lane.key) == Some(&index), "lane index");
            ensure!(!lane.txs.is_empty(), "empty lane");
            ensure!(
                !matches!(lane.key, LaneKey::Once(_)) || lane.txs.len() == 1,
                "one-time lane size"
            );
            match lane.key {
                LaneKey::Channel(slot) => {
                    if let Some(value) = self.watches.value(Key::Storage(slot)) {
                        ensure!(value.saturating_to::<u64>() == lane.next, "watched {slot:?}");
                    }
                }
                LaneKey::Nonce(_) | LaneKey::Once(_) => {
                    ensure!(lane.next == 0, "position of a lane without a channel");
                }
            }
            let next = self.lane_next(lane);
            let mut prefix: Option<Terms> = None;
            let mut ready = 0;
            let mut blocked = false;
            for (position, id) in lane.txs.iter().enumerate() {
                let entry = &self.entries[*id];
                ensure!(entry.lane == index, "lane back-reference of {id:?}");
                if position > 0 {
                    ensure!(self.entries[lane.txs[position - 1]].nonce < entry.nonce, "lane order");
                }
                let own = Terms::own(&entry.fees, entry.seq);
                let terms = prefix.map_or(own, |prefix| prefix.then(own));
                ensure!(entry.terms == terms, "terms of {id:?}");
                prefix = Some(terms);
                blocked |=
                    !Lane::in_order(next, position, entry.nonce) || !entry.waits().is_empty();
                let status = if blocked { Status::Parked } else { Status::Ready };
                ready += usize::from(!blocked);
                let place = self.order.place(entry.budget, status, terms, entry.nonce, *id);
                ensure!(entry.place == place, "place of {id:?}");
            }
            ensure!(usize::from(lane.ready) == ready, "ready prefix");
            let record = lane
                .txs
                .get(ready)
                .map(|id| &self.entries[*id])
                .filter(|entry| Lane::in_order(next, ready, entry.nonce))
                .and_then(|entry| Some((entry.hash, entry.terms, entry.waits_only_on()?)));
            ensure!(lane.wakeable == record, "wakeable of lane");
        }
        ensure!(self.lane_ids.len() == self.lanes.len(), "lane index size");
        ensure!(self.order.len() == self.entries.len(), "order size");
        ensure!(self.order.thresholds_len() == self.entries.len(), "threshold index size");
        Ok(())
    }
}
