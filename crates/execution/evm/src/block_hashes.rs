//! `BLOCKHASH` answers hidden above the state an RPC call reads.

use alloc::collections::BTreeMap;
use core::ops::RangeInclusive;

use alloy_primitives::{B256, U256};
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
/// supplied block hashes that `BLOCKHASH` can read take precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HiddenBlockHashes {
    /// Number of the block whose state the call reads.
    pub state_block: u64,
}

impl HiddenBlockHashes {
    /// Hides `BLOCKHASH` answers above `state_block`.
    pub const fn new(state_block: u64) -> Self {
        Self { state_block }
    }

    /// Returns the block hash database keys `BLOCKHASH` can read in block `call_block`, or `None`
    /// at block zero.
    ///
    /// `BLOCKHASH` answers the [`BLOCK_HASH_HISTORY`] numbers below `call_block`, compared at full
    /// 256-bit width, and revm saturates each to `u64` before looking it up. Saturation is
    /// monotonic, so the keys form one contiguous range of at most [`BLOCK_HASH_HISTORY`] keys,
    /// each in its own slot of revm's block hash cache.
    pub fn readable(call_block: U256) -> Option<RangeInclusive<u64>> {
        let newest = call_block.checked_sub(U256::from(1))?;
        let oldest = call_block.saturating_sub(U256::from(BLOCK_HASH_HISTORY));
        Some(oldest.saturating_to()..=newest.saturating_to())
    }

    /// Rewrites `overrides.block_hash` into the hashes to insert for a call whose environment
    /// runs at `env_block` unless `overrides` sets the number.
    ///
    /// Keeps the caller's hashes `BLOCKHASH` can read and adds zero for every other readable block
    /// above the state block. Drops caller hashes `BLOCKHASH` cannot read, so they cannot evict a
    /// readable entry sharing their slot in revm's fixed-size block hash cache. Every route must
    /// normalize before applying block overrides, so all of them insert the same hashes.
    pub fn normalize(self, env_block: U256, overrides: &mut BlockOverrides) {
        let pinned = overrides.block_hash.take();
        let Some(readable) = Self::readable(overrides.number.unwrap_or(env_block)) else {
            return;
        };
        let (oldest, newest) = readable.into_inner();
        let mut hashes = pinned.map_or_else(BTreeMap::new, |mut pinned| {
            let mut kept = pinned.split_off(&oldest);
            if let Some(above) = newest.checked_add(1) {
                drop(kept.split_off(&above));
            }
            kept
        });
        if let Some(first_hidden) = self.state_block.checked_add(1) {
            for number in first_hidden.max(oldest)..=newest {
                hashes.entry(number).or_insert(B256::ZERO);
            }
        }
        overrides.block_hash = (!hashes.is_empty()).then_some(hashes);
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

    /// Normalizes `pinned` for a call at `call_block` and applies it to an empty database.
    fn apply(state_block: u64, call_block: U256, pinned: BTreeMap<u64, B256>) -> State<EmptyDB> {
        let mut overrides = BlockOverrides {
            number: Some(call_block),
            block_hash: Some(pinned),
            ..Default::default()
        };
        HiddenBlockHashes::new(state_block).normalize(U256::ZERO, &mut overrides);
        let mut db = State::builder().with_database(EmptyDB::default()).build();
        apply_block_overrides(overrides, &mut db, &mut BlockEnv::default());
        db
    }

    #[test]
    fn readable_window_matches_blockhash_reach() {
        let u64_max = U256::from(u64::MAX);
        assert_eq!(HiddenBlockHashes::readable(U256::ZERO), None);
        assert_eq!(HiddenBlockHashes::readable(U256::from(1)), Some(0..=0));
        assert_eq!(HiddenBlockHashes::readable(U256::from(300)), Some(44..=299));
        assert_eq!(
            HiddenBlockHashes::readable(u64_max + U256::from(1)),
            Some(u64::MAX - 255..=u64::MAX)
        );
        // Numbers above `u64::MAX` collapse onto the `u64::MAX` key.
        assert_eq!(
            HiddenBlockHashes::readable(u64_max + U256::from(10)),
            Some(u64::MAX - 246..=u64::MAX)
        );
        assert_eq!(HiddenBlockHashes::readable(U256::MAX), Some(u64::MAX..=u64::MAX));
    }

    #[test]
    fn hides_blocks_between_state_and_call() {
        let mut db = apply(5, U256::from(12), BTreeMap::new());
        for number in 6..12 {
            assert_eq!(db.block_hash(number).unwrap(), B256::ZERO, "block {number}");
        }
        for number in [4, 5] {
            assert_eq!(db.block_hash(number).unwrap(), canonical(number), "block {number}");
        }
    }

    #[test]
    fn keeps_readable_pins_and_drops_unreadable_ones() {
        let pinned = BTreeMap::from([(3, PINNED), (8, PINNED), (20, PINNED), (300, PINNED)]);
        let mut overrides = BlockOverrides {
            number: Some(U256::from(12)),
            block_hash: Some(pinned),
            ..Default::default()
        };
        HiddenBlockHashes::new(5).normalize(U256::ZERO, &mut overrides);
        let expected = BTreeMap::from([
            (3, PINNED),
            (6, B256::ZERO),
            (7, B256::ZERO),
            (8, PINNED),
            (9, B256::ZERO),
            (10, B256::ZERO),
            (11, B256::ZERO),
        ]);
        assert_eq!(overrides.block_hash, Some(expected));
    }

    #[test]
    fn uses_environment_block_without_number_override() {
        let mut overrides = BlockOverrides::default();
        HiddenBlockHashes::new(5).normalize(U256::from(8), &mut overrides);
        assert_eq!(overrides.block_hash, Some(BTreeMap::from([(6, B256::ZERO), (7, B256::ZERO)])));

        let mut overrides = BlockOverrides::default();
        HiddenBlockHashes::new(5).normalize(U256::from(6), &mut overrides);
        assert_eq!(overrides.block_hash, None, "the successor of the state block hides nothing");
    }

    /// A pin `BLOCKHASH` cannot read shares a cache slot with a readable block. It must not expose
    /// that block's canonical hash or evict a readable pin.
    #[test]
    fn unreadable_pins_do_not_evict_readable_entries() {
        let call_block = 300;
        let oldest_readable = call_block - BLOCK_HASH_HISTORY;
        let pinned = BTreeMap::from([
            (call_block, PINNED),
            (call_block + 1, B256::ZERO),
            (oldest_readable + 1, PINNED),
        ]);
        let mut db = apply(5, U256::from(call_block), pinned);
        assert_eq!(db.block_hash(oldest_readable).unwrap(), B256::ZERO);
        assert_eq!(db.block_hash(oldest_readable + 1).unwrap(), PINNED);
    }

    /// Above `u64::MAX`, `BLOCKHASH` reads the saturated `u64::MAX` key, which stays hidden.
    #[test]
    fn hides_saturated_key_above_u64() {
        let call_block = U256::from(u64::MAX) + U256::from(10);
        let mut db = apply(5, call_block, BTreeMap::new());
        for number in [u64::MAX - 246, u64::MAX - 1, u64::MAX] {
            assert_eq!(db.block_hash(number).unwrap(), B256::ZERO, "block {number}");
        }
        assert_eq!(db.block_hash(5).unwrap(), canonical(5));
    }
}
