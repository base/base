//! A full recomputation of every derived value, compared with what the pool maintains
//! incrementally. Used by tests after every input; cheap enough to run on a sample in production.

use alloy_primitives::U256;

use crate::{CondKind, CondRef, Key, Pool, Status, Terms, Test};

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
        let mut usage = [crate::Usage::default(); 2];
        let mut indexed = 0;
        for (id, entry) in self.entries.iter() {
            let id = crate::EntryId(id);
            ensure!(self.by_hash.get(&entry.hash) == Some(&id), "hash index of {id:?}");
            let used = &mut usage[entry.budget.index()];
            used.count += 1;
            used.bytes += entry.size as usize;
            ensure!(
                entry.unexplained == self.unexplained.contains(&id),
                "unexplained set of {id:?}"
            );

            let (mut below_base_fee, mut unmet) = (false, 0);
            for (index, live) in entry.conds.iter().enumerate() {
                let key = live.cond.subject.key();
                ensure!(live.test == live.cond.test(), "normal form of {id:?}");
                let value = self.watches.value(key).or_else(|| self.env.value(key));
                let holds = match (live.test, value) {
                    (Test::Always(holds), _) => holds,
                    (test, Some(value)) => test.holds(live.cond.subject.field().read(value)),
                    (_, None) => return Err(AuditError(format!("unwatched key of {id:?}"))),
                };
                ensure!(live.holds == holds, "truth of condition {index} of {id:?}");
                if !matches!(live.test, Test::Always(_)) {
                    indexed += 1;
                    let cond = CondRef { entry: id, index: index as u8 };
                    let field = live.cond.subject.field();
                    ensure!(self.watches.contains(key, field, live.test, cond), "index of {id:?}");
                }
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
                let account = self.accounts.get(live.account.0);
                ensure!(
                    account.is_some_and(|account| account.address == live.charge.account),
                    "account of {id:?}"
                );
                ensure!(
                    account.is_some_and(|account| account.charged.contains(&(id, index as u8))),
                    "charge list of {id:?}"
                );
                ensure!(
                    live.cost == live.charge.cost(&entry.fees, &self.env.prices),
                    "cost of {id:?}"
                );
                short += u8::from(live.short);
            }
            ensure!(entry.short == short, "short count of {id:?}");
            ensure!(
                self.lanes.get(entry.lane.0).is_some_and(|lane| lane.txs.contains(&id)),
                "lane of {id:?}"
            );
        }
        ensure!(usage == self.usage, "budget usage");
        ensure!(indexed == self.watches.len(), "condition index size");

        for key in crate::Env::KEYS {
            if let Some(value) = self.watches.value(key) {
                ensure!(Some(value) == self.env.value(key), "watched {key:?}");
            }
        }

        for (index, account) in self.accounts.iter() {
            ensure!(
                self.account_ids.get(&account.address).map(|id| id.0) == Some(index),
                "account index"
            );
            ensure!(!account.charged.is_empty(), "empty account {:?}", account.address);
            ensure!(account.charged.len() <= self.config.max_account_txs, "account cap");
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
                let entry = &self.entries[id.0];
                (entry.terms.arrival, entry.nonce)
            });
            let mut sum = U256::ZERO;
            for (id, index) in charged {
                let live = &self.entries[id.0].charges[index as usize];
                sum = sum.saturating_add(live.cost);
                ensure!(live.short == (sum > account.state.balance), "funding of {id:?}");
            }
        }
        ensure!(self.account_ids.len() == self.accounts.len(), "account index size");

        for (index, lane) in self.lanes.iter() {
            ensure!(self.lane_ids.get(&lane.key).map(|id| id.0) == Some(index), "lane index");
            ensure!(!lane.txs.is_empty(), "empty lane");
            ensure!(lane.next.is_some() || lane.txs.len() == 1, "one-time lane size");
            let mut prefix: Option<Terms> = None;
            let mut ready = 0;
            let mut blocked = false;
            for (position, id) in lane.txs.iter().enumerate() {
                let entry = &self.entries[id.0];
                ensure!(entry.lane.0 == index, "lane back-reference of {id:?}");
                if position > 0 {
                    ensure!(
                        self.entries[lane.txs[position - 1].0].nonce < entry.nonce,
                        "lane order"
                    );
                }
                let own = crate::Entry::<T>::own_terms(&entry.fees, entry.seq);
                let terms = prefix.map_or(own, |prefix| Terms {
                    tip: prefix.tip.min(own.tip),
                    cap: prefix.cap.min(own.cap),
                    arrival: prefix.arrival.max(own.arrival),
                });
                ensure!(entry.terms == terms, "terms of {id:?}");
                prefix = Some(terms);
                let in_order = lane.next.is_none_or(|next| entry.nonce == next + position as u64);
                blocked |= !in_order || !entry.waits().is_empty();
                let status = if blocked { Status::Parked } else { Status::Ready };
                ready += usize::from(!blocked);
                ensure!(entry.status == Some(status), "status of {id:?}");
                let place = self.order.place(entry.budget, status, terms, entry.nonce, *id);
                ensure!(entry.place == Some(place), "place of {id:?}");
            }
            ensure!(usize::from(lane.ready) == ready, "ready prefix");
        }
        ensure!(self.lane_ids.len() == self.lanes.len(), "lane index size");
        ensure!(self.order.len() == self.entries.len(), "order size");
        ensure!(self.order.thresholds_len() == self.entries.len(), "threshold index size");
        Ok(())
    }
}
