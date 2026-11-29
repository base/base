//! The proofs-history store in base-reth's `RocksdbProofsStorage` layout (base/base
//! `crates/execution/trie/src/db/rocksdb.rs` and `models/`), written and read byte for byte, so
//! tiger opens the `proofs/` directory of a base-reth node or of Base's "Archive + Proofs"
//! snapshot, and base-reth opens tiger's.
//!
//! Four history column families hold every version of a key: the key's fixed-width prefix, then
//! `u64::MAX - block` (big-endian, so a key's newest version sorts first), mapping to `block`
//! (big-endian) followed by the value, or by nothing for a deleted entry. The state at block `N`
//! is each key's newest version at or below `N`. The initial state is stored at version 0.
//!
//! | Column family | Key prefix | Value |
//! | --- | --- | --- |
//! | `AccountTrieHistory` | packed path (32 bytes, then the nibble count) | `BranchNodeCompact` |
//! | `StorageTrieHistory` | hashed address, packed path | `BranchNodeCompact` |
//! | `HashedAccountHistory` | hashed address | `Account` (reth `Compact`) |
//! | `HashedStorageHistory` | hashed address, hashed slot | value, 32 bytes big-endian (zero clears) |
//!
//! `ProofWindow` holds the earliest and latest block (number and hash, 40 bytes) under keys 0 and
//! 1, and the block an initialization started from under key 2. `BlockChangeSet` maps a block
//! number (big-endian) to the keys it wrote, bincode-encoded, which unwinds and prunes follow.
//! As in base-reth, a storage wipe writes nothing: on Base no wipe since Cancun can remove a
//! stored slot.

use std::{collections::HashMap, path::Path, sync::{Mutex, atomic::{AtomicU64, Ordering}}};

use alloy_primitives::{B256, hex};
use base_tiger_store::{Db, Fault, Ro, StorageEntry, Table, TrieCodec, Txn};
use base_tiger_trie::{HashedState, TrieUpdates};
use rocksdb::{
    BlockBasedIndexType, BlockBasedOptions, Cache, ColumnFamily, ColumnFamilyDescriptor, CompactionPri,
    DBCompressionType, Direction, IteratorMode, Options, ReadOptions, SliceTransform, WriteBatch, WriteOptions, DB,
};

/// History key prefixes, one list per [`History`] family in [`History::ALL`] order: what one block
/// changed (its `BlockChangeSet`).
pub type Keys = [Vec<Vec<u8>>; 4];

/// One of the four history column families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum History {
    /// Account trie branch nodes.
    AccountTrie,
    /// Storage trie branch nodes.
    StorageTrie,
    /// Hashed accounts.
    Account,
    /// Hashed storage slots.
    Storage,
}

impl History {
    /// In `ChangeSet` field order.
    pub const ALL: [Self; 4] = [Self::AccountTrie, Self::StorageTrie, Self::Account, Self::Storage];

    /// The column family name (base-reth's table name).
    pub const fn name(self) -> &'static str {
        match self {
            Self::AccountTrie => "AccountTrieHistory",
            Self::StorageTrie => "StorageTrieHistory",
            Self::Account => "HashedAccountHistory",
            Self::Storage => "HashedStorageHistory",
        }
    }

    /// The fixed width of a key before its block suffix.
    pub const fn key_len(self) -> usize {
        match self {
            Self::AccountTrie => 33,
            Self::StorageTrie => 65,
            Self::Account => 32,
            Self::Storage => 64,
        }
    }
}

const PROOF_WINDOW: &str = "ProofWindow";
const BLOCK_CHANGE_SET: &str = "BlockChangeSet";
const EARLIEST: u8 = 0;
const LATEST: u8 = 1;
const ANCHOR: u8 = 2;
/// Rows per write while copying the initial state.
const INIT_BATCH_ROWS: usize = 100_000;
/// base-reth's defaults (`RocksdbProofsStorageOptions`).
const BLOCK_CACHE: usize = 1 << 30;
const WRITE_BUFFER: usize = 64 << 20;

/// The blocks the store holds: proofs are served for blocks `earliest..=latest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// The earliest block (number, hash).
    pub earliest: (u64, B256),
    /// The latest block (number, hash).
    pub latest: (u64, B256),
}

/// One block's changes to append: the hashed state it wrote and the trie nodes its state root
/// changed, as tiger commits them to the datadir.
#[derive(Debug, Clone, Copy)]
pub struct BlockDiff<'a> {
    /// The block number.
    pub number: u64,
    /// The block hash.
    pub hash: B256,
    /// The parent hash.
    pub parent: B256,
    /// Accounts and slots after the block.
    pub state: &'a HashedState,
    /// Trie nodes the block's state root rewrote or removed.
    pub trie: &'a TrieUpdates,
}

/// The proofs-history store.
pub struct ProofsStore {
    /// The database.
    pub db: DB,
    /// Serializes appends, unwinds and prunes; readers use snapshots.
    writer: Mutex<()>,
    /// Unwinds so far: a prune scanned outside `writer` commits only if none ran meanwhile.
    unwinds: AtomicU64,
}

impl std::fmt::Debug for ProofsStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProofsStore").field("path", &self.db.path()).finish()
    }
}

impl ProofsStore {
    /// Opens (creating if needed) the store at `dir` with base-reth's options.
    pub fn open(dir: &Path) -> Result<Self, String> {
        if dir.join("mdbx.dat").exists() {
            let dir = dir.display();
            return Err(format!("{dir} holds base-reth's MDBX proofs history (--proofs-history.db=mdbx); tiger reads only the RocksDB backend (--proofs-history.db=rocksdb), which Base's proofs snapshots use"));
        }
        Fault::init();
        let cache = Cache::new_lru_cache(BLOCK_CACHE);
        let mut options = Options::default();
        options.set_block_based_table_factory(&table_options(&cache, false));
        options.create_if_missing(true);
        options.create_missing_column_families(true);
        options.set_max_background_jobs(8);
        options.set_bytes_per_sync(1 << 20);
        options.set_compaction_pri(CompactionPri::MinOverlappingRatio);
        options.set_max_open_files(-1);
        options.set_max_total_wal_size(6 * 3 * WRITE_BUFFER as u64);
        options.set_use_direct_io_for_flush_and_compaction(true);
        let names = History::ALL.map(History::name).into_iter().chain([PROOF_WINDOW, BLOCK_CHANGE_SET]);
        let descriptors = names.map(|name| {
            let history = History::ALL.into_iter().find(|table| table.name() == name);
            let mut cf = Options::default();
            cf.set_block_based_table_factory(&table_options(&cache, history.is_some()));
            if let Some(table) = history {
                cf.set_prefix_extractor(SliceTransform::create_fixed_prefix(table.key_len()));
            }
            cf.set_level_compaction_dynamic_level_bytes(true);
            cf.set_max_write_buffer_number(3);
            cf.set_target_file_size_base(256 << 20);
            cf.set_write_buffer_size(WRITE_BUFFER);
            let compression = if name == PROOF_WINDOW { DBCompressionType::None } else { DBCompressionType::Lz4 };
            cf.set_compression_type(compression);
            cf.set_bottommost_compression_type(compression);
            ColumnFamilyDescriptor::new(name, cf)
        });
        let db = DB::open_cf_descriptors(&options, dir, descriptors).map_err(|error| format!("opening {}: {error}", dir.display()))?;
        Ok(Self { db, writer: Mutex::new(()), unwinds: AtomicU64::new(0) })
    }

    /// A column family.
    pub fn cf(&self, name: &str) -> &ColumnFamily {
        self.db.cf_handle(name).expect("every column family is opened")
    }

    /// The window, `None` before the store is initialized.
    pub fn window(&self) -> Result<Option<Window>, String> {
        Window::read(|key| self.db.get_cf(self.cf(PROOF_WINDOW), [key]).map_err(|error| error.to_string()))
    }

    /// Appends `blocks` (ascending, the first one a child of `base`, the datadir tip they commit
    /// on) in one synced write. Blocks above `base` left by a failed or interrupted datadir
    /// commit are unwound first. Returns `false`, writing nothing, when the history cannot follow
    /// `base`: a reorg below its earliest block left it on another branch, or it missed blocks.
    /// It then stays as it is, as base-reth's ExEx leaves it, and serves nothing while its latest
    /// block is not canonical.
    pub fn append(&self, base: (u64, B256), blocks: &[BlockDiff<'_>]) -> Result<bool, String> {
        let _writer = self.writer.lock().expect("proofs writer");
        let window = self.window()?.ok_or("the proofs history is not initialized")?;
        if window.earliest.0 > base.0 || (window.latest.0 <= base.0 && window.latest != base) {
            return Ok(false);
        }
        if window.latest.0 > base.0 {
            self.unwind_locked(base)?;
        }
        let mut batch = WriteBatch::default();
        let mut latest = base;
        for block in blocks {
            if block.number != latest.0 + 1 || block.parent != latest.1 {
                return Err(format!("proofs history block {} {} does not follow {latest:?}", block.number, block.hash));
            }
            let mut keys: Keys = Default::default();
            let mut put = |table: History, key: Vec<u8>, value: Option<&[u8]>| {
                batch.put_cf(self.cf(table.name()), row_key(&key, block.number), row_value(block.number, value));
                keys[table as usize].push(key);
            };
            let mut node = Vec::new();
            for (path, branch) in &block.trie.account_nodes {
                node.clear();
                branch.as_ref().inspect(|branch| TrieCodec::encode_node(branch, &mut node));
                put(History::AccountTrie, TrieCodec::packed_key(path).to_vec(), branch.as_ref().map(|_| &node[..]));
            }
            for (address, storage) in &block.trie.storage_tries {
                for (path, branch) in &storage.nodes {
                    node.clear();
                    branch.as_ref().inspect(|branch| TrieCodec::encode_node(branch, &mut node));
                    let key = [address.as_slice(), &TrieCodec::packed_key(path)].concat();
                    put(History::StorageTrie, key, branch.as_ref().map(|_| &node[..]));
                }
            }
            for (key, account) in &block.state.accounts {
                put(History::Account, key.to_vec(), account.map(|account| account.to_bytes()).as_deref());
            }
            for (address, storage) in &block.state.storages {
                for (slot, value) in &storage.slots {
                    put(History::Storage, [address.as_slice(), slot.as_slice()].concat(), Some(&value.to_be_bytes::<32>()));
                }
            }
            batch.put_cf(self.cf(BLOCK_CHANGE_SET), block.number.to_be_bytes(), ChangeSet::encode(&keys));
            latest = (block.number, block.hash);
        }
        batch.put_cf(self.cf(PROOF_WINDOW), [LATEST], window_value(latest));
        self.write(batch).map(|()| true)
    }

    /// Removes the blocks above `to` (number, hash), which becomes the latest block.
    pub fn unwind(&self, to: (u64, B256)) -> Result<(), String> {
        let _writer = self.writer.lock().expect("proofs writer");
        self.unwind_locked(to)
    }

    fn unwind_locked(&self, to: (u64, B256)) -> Result<(), String> {
        let window = self.window()?.ok_or("the proofs history is not initialized")?;
        if to.0 >= window.latest.0 {
            return Ok(());
        }
        if to.0 < window.earliest.0 {
            return Err(format!("unwinding the proofs history to block {} below its earliest block {}", to.0, window.earliest.0));
        }
        let mut batch = WriteBatch::default();
        for (block, keys) in self.change_sets(to.0 + 1, window.latest.0)? {
            for (table, keys) in History::ALL.into_iter().zip(&keys) {
                for key in keys {
                    batch.delete_cf(self.cf(table.name()), row_key(key, block));
                }
            }
            batch.delete_cf(self.cf(BLOCK_CHANGE_SET), block.to_be_bytes());
        }
        batch.put_cf(self.cf(PROOF_WINDOW), [LATEST], window_value(to));
        // After the write, so a prune that read the count before it sees the change.
        self.write(batch).map(|()| _ = self.unwinds.fetch_add(1, Ordering::SeqCst))
    }

    /// Empties the store in one write, so it is whole or uninitialized; opening initializes it again.
    pub fn clear(&self) -> Result<(), String> {
        let _writer = self.writer.lock().expect("proofs writer");
        let mut batch = WriteBatch::default();
        for name in History::ALL.map(History::name).into_iter().chain([PROOF_WINDOW, BLOCK_CHANGE_SET]) {
            // Past every key: the longest is 73 bytes.
            batch.delete_range_cf(self.cf(name), &[][..], &[0xff; 128][..]);
        }
        self.write(batch)
    }

    /// Moves the earliest block up to `target`, at most `max_blocks` at a time, as base-reth's
    /// pruner does: of each key the blocks after the old earliest block changed, every version
    /// older than its newest one up to the new earliest block goes, and that one too when it
    /// deletes. `hash` names a block's hash. Returns the earliest block after the step.
    pub fn prune(&self, target: u64, max_blocks: u64, hash: impl Fn(u64) -> Result<B256, String>) -> Result<u64, String> {
        // The scan runs without `writer`, so appends go on meanwhile: they only add versions above
        // the latest block, and the scan reads versions up to `target`, below it. An unwind
        // meanwhile can remove those, so the step then commits nothing and the next one rescans.
        let unwinds = self.unwinds.load(Ordering::SeqCst);
        let window = self.window()?.ok_or("the proofs history is not initialized")?;
        let earliest = window.earliest.0;
        let target = target.min(window.latest.0).min(earliest.saturating_add(max_blocks));
        if target <= earliest {
            return Ok(earliest);
        }
        let mut survivors: [HashMap<Vec<u8>, u64>; 4] = Default::default();
        for (block, keys) in self.change_sets(earliest + 1, target)? {
            for (survivors, keys) in survivors.iter_mut().zip(keys) {
                for key in keys {
                    survivors.insert(key, block);
                }
            }
        }
        let mut batch = WriteBatch::default();
        for (table, survivors) in History::ALL.into_iter().zip(survivors) {
            let cf = self.cf(table.name());
            let mut iter = self.db.raw_iterator_cf_opt(cf, total_order());
            for (key, survivor) in survivors {
                // Under the reversed suffix this starts at the survivor and steps to older versions.
                iter.seek(row_key(&key, survivor));
                while let (Some(raw), Some(value)) = (iter.key(), iter.value()) {
                    if raw.len() != table.key_len() + 8 || !raw.starts_with(&key) {
                        break;
                    }
                    if row_block(raw) < survivor || value.len() == 8 {
                        batch.delete_cf(cf, raw);
                    }
                    iter.next();
                }
                iter.status().map_err(|error| error.to_string())?;
            }
        }
        let changes = self.cf(BLOCK_CHANGE_SET);
        batch.delete_range_cf(changes, (earliest + 1).to_be_bytes(), (target + 1).to_be_bytes());
        batch.put_cf(self.cf(PROOF_WINDOW), [EARLIEST], window_value((target, hash(target)?)));
        let _writer = self.writer.lock().expect("proofs writer");
        let now = self.window()?.ok_or("the proofs history is not initialized")?;
        if self.unwinds.load(Ordering::SeqCst) != unwinds || now.earliest != window.earliest {
            return Ok(now.earliest.0);
        }
        self.write(batch)?;
        Ok(target)
    }

    /// Initializes an empty store from the datadir's state at its tip `tip` (number, hash), as
    /// base-reth's `proofs init` does: every trie node and hashed entry at version 0, then the
    /// earliest block. An interrupted initialization starts over from the same tip.
    pub fn init(&self, txn: &Txn<Ro>, db: &Db, tip: (u64, B256)) -> Result<(), String> {
        let _writer = self.writer.lock().expect("proofs writer");
        assert!(self.window()?.is_none(), "the proofs history is initialized already");
        let window = self.cf(PROOF_WINDOW);
        match self.db.get_cf(window, [ANCHOR]).map_err(|error| error.to_string())? {
            Some(anchor) if anchor[..] != window_value(tip)[..] => {
                let dir = self.db.path().display();
                return Err(format!("the proofs history's unfinished initialization started at another block than the datadir tip {tip:?}; delete {dir} to start over"));
            }
            Some(_) => {}
            None => {
                let mut batch = WriteBatch::default();
                batch.put_cf(window, [ANCHOR], window_value(tip));
                self.write(batch)?;
            }
        }
        let error = |error: base_tiger_store::MdbxError| error.to_string();
        let copies = [
            (Table::AccountsTrie, History::AccountTrie),
            (Table::StoragesTrie, History::StorageTrie),
            (Table::HashedAccounts, History::Account),
            (Table::HashedStorages, History::Storage),
        ];
        for (source, table) in copies {
            let cf = self.cf(table.name());
            let mut cursor = txn.cursor(db.dbi(source)).map_err(error)?;
            let (mut batch, mut rows, mut entry) = (WriteBatch::default(), 0u64, cursor.first().map_err(error)?);
            while let Some((key, value)) = entry {
                let (prefix, value) = match table {
                    History::AccountTrie | History::Account => (key.to_vec(), value.to_vec()),
                    History::StorageTrie => ([key, &value[..33]].concat(), value[33..].to_vec()),
                    History::Storage => {
                        let slot = StorageEntry::from_bytes(value).map_err(|error| error.to_string())?;
                        ([key, slot.key.as_slice()].concat(), slot.value.to_be_bytes::<32>().to_vec())
                    }
                };
                batch.put_cf(cf, row_key(&prefix, 0), row_value(0, Some(&value)));
                rows += 1;
                if batch.len() >= INIT_BATCH_ROWS {
                    self.write(std::mem::take(&mut batch))?;
                    if rows % (100 * INIT_BATCH_ROWS as u64) == 0 {
                        eprintln!("tiger: proofs history init: {rows} rows of {}", table.name());
                    }
                }
                entry = cursor.next().map_err(error)?;
            }
            self.write(batch)?;
            eprintln!("tiger: proofs history init: copied {rows} rows of {}", table.name());
        }
        let mut batch = WriteBatch::default();
        batch.put_cf(window, [EARLIEST], window_value(tip));
        self.write(batch)
    }

    /// The change sets of blocks `from..=to`, ascending.
    fn change_sets(&self, from: u64, to: u64) -> Result<Vec<(u64, Keys)>, String> {
        let start = from.to_be_bytes();
        let iter = self.db.iterator_cf(self.cf(BLOCK_CHANGE_SET), IteratorMode::From(&start, Direction::Forward));
        let mut sets = Vec::new();
        for item in iter {
            let (key, value) = item.map_err(|error| error.to_string())?;
            let block = u64::from_be_bytes(key[..].try_into().map_err(|_| "change set key")?);
            if block > to {
                break;
            }
            sets.push((block, ChangeSet::decode(&value).ok_or_else(|| format!("change set of block {block}"))?));
        }
        Ok(sets)
    }

    /// One synced write; one counted write under `TIGER_FAULT`.
    fn write(&self, batch: WriteBatch) -> Result<(), String> {
        let mut options = WriteOptions::default();
        options.set_sync(true);
        let mut result = Ok(());
        Fault::opaque_write("proofs-history", || result = self.db.write_opt(batch, &options)).map_err(|error| error.to_string())?;
        result.map_err(|error| format!("writing the proofs history: {error}"))
    }
}

impl Window {
    /// Reads the window through `get` (a `ProofWindow` lookup); the latest block defaults to the
    /// earliest one, as after an initialization.
    pub fn read(get: impl Fn(u8) -> Result<Option<Vec<u8>>, String>) -> Result<Option<Self>, String> {
        let decode = |value: Vec<u8>| -> Result<(u64, B256), String> {
            if value.len() != 40 {
                return Err("proofs history window value".into());
            }
            Ok((u64::from_be_bytes(value[..8].try_into().expect("8 bytes")), B256::from_slice(&value[8..])))
        };
        let Some(earliest) = get(EARLIEST)?.map(decode).transpose()? else { return Ok(None) };
        let latest = get(LATEST)?.map(decode).transpose()?.unwrap_or(earliest);
        Ok(Some(Self { earliest, latest }))
    }
}

/// Read options that seek in key order across prefixes (the history families have prefix
/// extractors).
pub fn total_order() -> ReadOptions {
    let mut options = ReadOptions::default();
    options.set_total_order_seek(true);
    options
}

/// A history row's key: `prefix`, then the reversed block.
pub fn row_key(prefix: &[u8], block: u64) -> Vec<u8> {
    [prefix, &(u64::MAX - block).to_be_bytes()].concat()
}

/// The block of a history row's key.
pub fn row_block(key: &[u8]) -> u64 {
    u64::MAX - u64::from_be_bytes(key[key.len() - 8..].try_into().expect("8 bytes"))
}

fn row_value(block: u64, value: Option<&[u8]>) -> Vec<u8> {
    [&block.to_be_bytes()[..], value.unwrap_or_default()].concat()
}

fn window_value((number, hash): (u64, B256)) -> Vec<u8> {
    [&number.to_be_bytes()[..], hash.as_slice()].concat()
}

fn table_options(cache: &Cache, history: bool) -> BlockBasedOptions {
    let mut options = BlockBasedOptions::default();
    options.set_block_size(16 * 1024);
    options.set_cache_index_and_filter_blocks(true);
    options.set_pin_l0_filter_and_index_blocks_in_cache(true);
    options.set_block_cache(cache);
    if history {
        options.set_bloom_filter(10.0, false);
        options.set_whole_key_filtering(true);
        options.set_optimize_filters_for_memory(true);
        options.set_index_type(BlockBasedIndexType::TwoLevelIndexSearch);
        options.set_partition_filters(true);
        options.set_pin_top_level_index_and_filter(true);
    }
    options
}

/// base-reth's `ChangeSet`, `bincode::serde` with the standard configuration: four sequences
/// (varint length), of trie paths as `"0x"`-prefixed hex strings of nibbles, and of hashes as
/// byte strings; a storage trie key is a hash then a path, a slot key two hashes. Held here as
/// the history keys' prefixes, per [`History::ALL`].
struct ChangeSet;

impl ChangeSet {
    fn encode(keys: &Keys) -> Vec<u8> {
        let mut out = Vec::new();
        let path = |out: &mut Vec<u8>, packed: &[u8]| {
            let text = format!("0x{}", &hex::encode(&packed[..32])[..packed[32] as usize]);
            Self::put_bytes(out, text.as_bytes());
        };
        for (table, keys) in History::ALL.into_iter().zip(keys) {
            Self::put_len(&mut out, keys.len());
            for key in keys {
                match table {
                    History::AccountTrie => path(&mut out, key),
                    History::StorageTrie => {
                        Self::put_bytes(&mut out, &key[..32]);
                        path(&mut out, &key[32..]);
                    }
                    History::Account => Self::put_bytes(&mut out, key),
                    History::Storage => {
                        Self::put_bytes(&mut out, &key[..32]);
                        Self::put_bytes(&mut out, &key[32..]);
                    }
                }
            }
        }
        out
    }

    fn decode(mut bytes: &[u8]) -> Option<Keys> {
        let input = &mut bytes;
        let mut keys: Keys = Default::default();
        for (table, keys) in History::ALL.into_iter().zip(&mut keys) {
            for _ in 0..Self::len(input)? {
                let key = match table {
                    History::AccountTrie => Self::path(input)?,
                    History::StorageTrie => [Self::hash(input)?, Self::path(input)?].concat(),
                    History::Account => Self::hash(input)?,
                    History::Storage => [Self::hash(input)?, Self::hash(input)?].concat(),
                };
                keys.push(key);
            }
        }
        input.is_empty().then_some(keys)
    }

    fn put_len(out: &mut Vec<u8>, len: usize) {
        match len {
            0..=250 => out.push(len as u8),
            251..=0xffff => out.extend([&[251u8][..], &(len as u16).to_le_bytes()].concat()),
            _ => out.extend([&[252u8][..], &(len as u32).to_le_bytes()].concat()),
        }
    }

    fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
        Self::put_len(out, bytes.len());
        out.extend_from_slice(bytes);
    }

    fn take<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let (head, rest) = input.split_at_checked(n)?;
        *input = rest;
        Some(head)
    }

    fn len(input: &mut &[u8]) -> Option<usize> {
        Some(match Self::take(input, 1)?[0] {
            byte @ 0..=250 => byte as usize,
            251 => u16::from_le_bytes(Self::take(input, 2)?.try_into().ok()?) as usize,
            252 => u32::from_le_bytes(Self::take(input, 4)?.try_into().ok()?) as usize,
            _ => return None,
        })
    }

    fn hash(input: &mut &[u8]) -> Option<Vec<u8>> {
        (Self::len(input)? == 32).then(|| Self::take(input, 32).map(<[u8]>::to_vec))?
    }

    /// A path string as its packed key.
    fn path(input: &mut &[u8]) -> Option<Vec<u8>> {
        let len = Self::len(input)?;
        let digits = Self::take(input, len)?.strip_prefix(b"0x")?;
        if digits.len() > 64 {
            return None;
        }
        let mut packed = vec![0u8; 33];
        for (i, digit) in digits.iter().enumerate() {
            let nibble = (*digit as char).to_digit(16)? as u8;
            packed[i / 2] |= if i % 2 == 0 { nibble << 4 } else { nibble };
        }
        packed[32] = digits.len() as u8;
        Some(packed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// base-reth's encoding of a `ChangeSet` with account trie paths `[]` and `[a, 1, f]`, storage
    /// trie key `(0x11.., [0, 0, 5])`, hashed account `0x22..` and slot `(0x33.., 0x44..)`,
    /// printed by `bincode::serde::encode_to_vec(.., standard())` (bincode 2.0.1).
    #[test]
    fn change_set_matches_base_reth() {
        let expected = hex::decode(concat!(
            "02023078053078613166",
            "0120", "1111111111111111111111111111111111111111111111111111111111111111", "053078303035",
            "0120", "2222222222222222222222222222222222222222222222222222222222222222",
            "0120", "3333333333333333333333333333333333333333333333333333333333333333",
            "20", "4444444444444444444444444444444444444444444444444444444444444444",
        ))
        .unwrap();
        let path = |nibbles: &[u8]| TrieCodec::packed_key(&alloy_trie::Nibbles::from_nibbles(nibbles)).to_vec();
        let keys = [
            vec![path(&[]), path(&[0xa, 1, 0xf])],
            vec![[&[0x11; 32][..], &path(&[0, 0, 5])].concat()],
            vec![vec![0x22; 32]],
            vec![[[0x33; 32], [0x44; 32]].concat()],
        ];
        assert_eq!(ChangeSet::encode(&keys), expected);
        assert_eq!(ChangeSet::decode(&expected), Some(keys));
        let many = [vec![path(&[]); 300], Vec::new(), Vec::new(), Vec::new()];
        assert_eq!(&ChangeSet::encode(&many)[..3], &[0xfb, 0x2c, 0x01]);
        assert_eq!(ChangeSet::decode(&ChangeSet::encode(&many)), Some(many));
    }
}
