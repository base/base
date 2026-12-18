//! A full recomputation of every derived value, compared with what the pool maintains
//! incrementally. Walks the whole pool: for tests and diagnostics.

use alloy_primitives::U256;

use crate::{Class, ConditionRef, Conditional, Env, Key, Lane, LaneKey, Pool, Terms, Unmet, Usage};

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

impl<T: Conditional> Pool<T> {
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

            let mut unmet = Unmet::default();
            for (index, condition) in entry.tx.conditions(entry.fees.max_fee_per_gas).enumerate() {
                let key = condition.key;
                let value = self.condition_index.value(key).or_else(|| self.env.value(key));
                let Some(value) = value else {
                    return Err(AuditError(format!("unindexed key of {id:?}")));
                };
                if !condition.holds(value) {
                    unmet.insert(index);
                }
                indexed += 1;
                let reference = ConditionRef { entry: id, index: index as u8 };
                ensure!(self.condition_index.contains(condition, reference), "index of {id:?}");
            }
            ensure!(entry.unmet == unmet, "truth of the conditions of {id:?}");

            for (index, live) in entry.charges.iter().enumerate() {
                let account = self.accounts.get(live.account);
                ensure!(account.is_some(), "account of {id:?}");
                ensure!(
                    account.is_some_and(|account| account.charged.contains(&(id, index as u8))),
                    "charge list of {id:?}"
                );
                ensure!(live.cost == entry.cost(index, &self.env.prices), "cost of {id:?}");
            }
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
        ensure!(indexed == self.condition_index.len(), "condition index size");

        for key in Env::KEYS {
            if let Some(value) = self.condition_index.value(key) {
                ensure!(Some(value) == self.env.value(key), "indexed {key:?}");
            }
        }

        for (index, account) in self.accounts.iter() {
            ensure!(self.account_ids.get(&account.address) == Some(&index), "account index");
            ensure!(!account.charged.is_empty(), "empty account {:?}", account.address);
            ensure!(account.charged.len() <= self.config.max_account_txs.get(), "account cap");
            for key in [Key::Balance(account.address), Key::Nonce(account.address)] {
                if let Some(value) = self.condition_index.value(key) {
                    let state = match key {
                        Key::Balance(_) => account.state.balance,
                        _ => U256::from(account.state.nonce),
                    };
                    ensure!(value == state, "indexed {key:?}");
                }
            }
            let mut charged = account.charged.clone();
            charged.sort_unstable_by_key(|(id, _)| {
                let entry = &self.entries[*id];
                (entry.terms.arrival, entry.nonce)
            });
            let mut sum = U256::ZERO;
            for (id, index) in charged {
                let entry = &self.entries[id];
                let live = &entry.charges[index as usize];
                let lane = &self.lanes[entry.lane];
                let position = lane.txs.iter().position(|other| *other == id);
                let contiguous = position.is_some_and(|position| {
                    Lane::in_order(self.lane_next_nonce(lane), position, entry.nonce)
                });
                ensure!(entry.contiguous == contiguous, "gap ahead of {id:?}");
                // Whether it reserves is checked along its lane below.
                ensure!(
                    live.short
                        == (contiguous && sum.saturating_add(live.cost) > account.state.balance),
                    "funding of {id:?}"
                );
                if entry.reserves {
                    sum = sum.saturating_add(live.cost);
                }
            }
        }
        ensure!(self.account_ids.len() == self.accounts.len(), "account index size");

        let mut followed_lanes = 0;
        for (index, lane) in self.lanes.iter() {
            ensure!(self.lane_ids.get(&lane.key) == Some(&index), "lane index");
            ensure!(!lane.txs.is_empty(), "empty lane");
            ensure!(
                !matches!(lane.key, LaneKey::OneTimeId(_)) || lane.txs.len() == 1,
                "one-time id lane size"
            );
            if let LaneKey::Channel(slot) = lane.key
                && let Some(value) = self.condition_index.value(Key::Storage(slot))
            {
                ensure!(value.saturating_to::<u64>() == lane.next_nonce, "indexed {slot:?}");
            }
            let next_nonce = self.lane_next_nonce(lane);
            let mut prefix: Option<Terms> = None;
            let mut ready = 0;
            let mut blocked = false;
            let mut runnable = true;
            let mut follows = true;
            for (position, id) in lane.txs.iter().enumerate() {
                let entry = &self.entries[*id];
                ensure!(entry.lane == index, "lane back-reference of {id:?}");
                if position > 0 {
                    ensure!(self.entries[lane.txs[position - 1]].nonce < entry.nonce, "lane order");
                }
                let own = Terms::own(&entry.fees, entry.seq);
                let terms = prefix.map_or(own, |prefix| prefix.then(own));
                ensure!(entry.terms == terms, "terms of {id:?}");
                runnable &= entry
                    .tx
                    .conditions(entry.fees.max_fee_per_gas)
                    .enumerate()
                    .all(|(i, c)| c.key.is_state() || !entry.unmet.contains(i))
                    && entry
                        .charges
                        .iter()
                        .all(|live| live.cost <= self.accounts[live.account].state.balance);
                let reserves = Lane::in_order(next_nonce, position, entry.nonce) && runnable;
                ensure!(entry.reserves == reserves, "reservation of {id:?}");
                prefix = Some(terms);
                blocked |=
                    !Lane::in_order(next_nonce, position, entry.nonce) || !entry.waits().is_empty();
                follows &= entry.can_follow();
                let class = match (blocked, follows) {
                    (false, _) => Class::Ready,
                    (true, true) => Class::Follows,
                    (true, false) => Class::Blocked,
                };
                ready += usize::from(!blocked);
                let place = self.order.place(entry.budget, class, terms, entry.nonce, *id);
                ensure!(entry.place == place, "place of {id:?}");
            }
            ensure!(lane.ready == ready, "ready prefix");
            let record = lane
                .txs
                .get(ready)
                .map(|id| &self.entries[*id])
                .filter(|entry| Lane::in_order(next_nonce, ready, entry.nonce))
                .and_then(|entry| Some((entry.hash, entry.terms, entry.waits_only_on()?)));
            ensure!(lane.wakeable == record, "wakeable of lane");
            let followed = record.is_some()
                && lane.txs.get(ready + 1).is_some_and(|id| {
                    let entry = &self.entries[*id];
                    Lane::in_order(next_nonce, ready + 1, entry.nonce) && entry.can_follow()
                });
            ensure!(self.followed.contains(&index) == followed, "followed lane");
            followed_lanes += usize::from(followed);
        }
        ensure!(self.followed.len() == followed_lanes, "followed lane set size");
        ensure!(self.lane_ids.len() == self.lanes.len(), "lane index size");
        ensure!(self.order.len() == self.entries.len(), "order size");
        ensure!(self.order.thresholds_len() == self.entries.len(), "threshold index size");
        Ok(())
    }
}
