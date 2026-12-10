//! `BLOCKHASH` answers hidden above the state an RPC call reads.

use alloc::collections::BTreeMap;

use alloy_evm::overrides::OverrideBlockHashes;
use alloy_primitives::B256;
use alloy_rpc_types_eth::BlockOverrides;
use revm::primitives::BLOCK_HASH_HISTORY;

/// Pins `BLOCKHASH` answers above the selected state to zero.
///
/// A block-number override can let `BLOCKHASH` reach blocks above the block whose state is being
/// read. The historical state provider only sees those blocks once they are persisted, so hide
/// them consistently, as for blocks that do not exist. Without this, the same request returns zero
/// before the blocks are persisted and their canonical hashes afterwards.
///
/// Blocks at or below the state block keep resolving to their canonical hashes, and caller-
/// supplied block hashes take precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenBlockHashes {
    hidden: BTreeMap<u64, B256>,
    call_block: u64,
}

impl HiddenBlockHashes {
    /// Returns the hashes to hide, given the block whose state is read, the effective call block
    /// and the hashes the caller pinned explicitly.
    pub fn new(state_block: u64, call_block: u64, pinned: Option<&BTreeMap<u64, B256>>) -> Self {
        let first_hidden =
            state_block.saturating_add(1).max(call_block.saturating_sub(BLOCK_HASH_HISTORY));
        let hidden = (first_hidden..call_block)
            .filter(|number| pinned.is_none_or(|pinned| !pinned.contains_key(number)))
            .map(|number| (number, B256::ZERO))
            .collect();
        Self { hidden, call_block }
    }

    /// Applies the hidden hashes to `db`. Apply them after the caller's block overrides, so a
    /// caller pin that `BLOCKHASH` cannot reach does not evict a hidden hash from a fixed-size
    /// block hash cache.
    pub fn apply<DB: OverrideBlockHashes>(self, db: &mut DB) {
        db.override_block_hashes(self.hidden);
    }

    /// Merges the hidden hashes into `block_hash` so a later block override application inserts
    /// them without discarding the caller's own pins.
    ///
    /// Overrides are inserted in ascending block order, so a caller pin at or above the call
    /// block, which `BLOCKHASH` cannot read, would evict a hidden hash sharing its slot in revm's
    /// 256-entry block hash cache. Such pins are dropped.
    pub fn into_block_overrides(self, mut overrides: BlockOverrides) -> BlockOverrides {
        let block_hash = overrides.block_hash.get_or_insert_with(BTreeMap::new);
        block_hash.retain(|number, _| *number < self.call_block);
        for (number, hash) in self.hidden {
            block_hash.entry(number).or_insert(hash);
        }
        overrides
    }
}

#[cfg(test)]
mod tests {
    use alloy_evm::overrides::apply_block_overrides;
    use alloy_primitives::{b256, keccak256};
    use revm::{
        Database,
        context::BlockEnv,
        database::{EmptyDB, State},
    };

    use super::*;

    const PINNED: B256 =
        b256!("0x1111111111111111111111111111111111111111111111111111111111111111");

    /// The hash [`EmptyDB`] reports for every block, standing in for its canonical hash.
    fn canonical(number: u64) -> B256 {
        keccak256(number.to_string().as_bytes())
    }

    fn state() -> State<EmptyDB> {
        State::builder().with_database(EmptyDB::default()).build()
    }

    #[test]
    fn hides_blocks_between_state_and_call() {
        let mut db = state();
        HiddenBlockHashes::new(5, 12, None).apply(&mut db);
        for number in 6..12 {
            assert_eq!(db.block_hash(number).unwrap(), B256::ZERO, "block {number}");
        }
        for number in [4, 5] {
            assert_eq!(db.block_hash(number).unwrap(), canonical(number), "block {number}");
        }
    }

    #[test]
    fn keeps_caller_pins_inside_the_hidden_range() {
        let pinned = BTreeMap::from([(8, PINNED)]);
        let mut db = state();
        apply_block_overrides(
            BlockOverrides { block_hash: Some(pinned.clone()), ..Default::default() },
            &mut db,
            &mut BlockEnv::default(),
        );
        HiddenBlockHashes::new(5, 12, Some(&pinned)).apply(&mut db);
        assert_eq!(db.block_hash(8).unwrap(), PINNED);
        assert_eq!(db.block_hash(9).unwrap(), B256::ZERO);
    }

    /// A pin at the call block shares a cache slot with the oldest readable block. It must not
    /// expose that block's canonical hash when the hidden hashes travel inside block overrides.
    #[test]
    fn block_overrides_keep_hidden_hashes_against_unreachable_pins() {
        let call_block = 300;
        let oldest_readable = call_block - BLOCK_HASH_HISTORY;
        let pinned = BTreeMap::from([(call_block, PINNED), (oldest_readable + 1, PINNED)]);
        let overrides = HiddenBlockHashes::new(5, call_block, Some(&pinned)).into_block_overrides(
            BlockOverrides { block_hash: Some(pinned), ..Default::default() },
        );
        let mut db = state();
        apply_block_overrides(overrides, &mut db, &mut BlockEnv::default());
        assert_eq!(db.block_hash(oldest_readable).unwrap(), B256::ZERO);
        assert_eq!(db.block_hash(oldest_readable + 1).unwrap(), PINNED);
    }
}
