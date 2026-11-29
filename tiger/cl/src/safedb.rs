//! The safe-head database: for each L1 block, the L2 safe head derived up to it, as
//! base-consensus's redb `SafeDB` keeps it (crates/consensus/safedb) for
//! `optimism_safeHeadAtL1Block`.
//!
//! On disk it is an append-only log of fixed-size records, each fsynced before the call returns:
//! an update inserts (or replaces) one entry, a reset rewinds to the reset safe head. A torn
//! or corrupt tail record is dropped on open. Writes go through [`FileFaults`], so tiger's
//! `TIGER_FAULT` layer counts and breaks them like the store's.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{self, Read},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

use alloy_primitives::B256;
use base_protocol::{BlockInfo, L2BlockInfo};

/// Hooks around the CL's file writes; base-tiger points them at its store's fault layer.
#[derive(Debug, Clone, Copy)]
pub struct FileFaults {
    /// Called before each write of `buf` at `offset` in `path`; an error fails the write.
    pub before_write: fn(&Path, u64, &[u8]) -> io::Result<()>,
    /// Called after each fsync of `path`; an error fails the sync.
    pub after_sync: fn(&Path) -> io::Result<()>,
}

impl FileFaults {
    /// Hooks that never fail.
    pub const NONE: Self = Self { before_write: |_, _, _| Ok(()), after_sync: |_| Ok(()) };
}

/// A safe head entry: the L1 block's hash and the L2 safe head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafeHeadEntry {
    /// The L1 block hash.
    pub l1_hash: B256,
    /// The L2 safe head hash.
    pub l2_hash: B256,
    /// The L2 safe head number.
    pub l2_number: u64,
}

const UPDATE: u8 = 1;
const RESET: u8 = 2;
/// type (1) + l1 number (8) + l1 hash (32) + l2 hash (32) + l2 number (8).
const BODY_LEN: usize = 81;
/// The body and the first 8 bytes of its SHA-256.
pub const RECORD_LEN: usize = BODY_LEN + 8;

/// The safe-head database.
#[derive(Debug)]
pub struct SafeDb {
    path: PathBuf,
    file: File,
    len: u64,
    entries: BTreeMap<u64, SafeHeadEntry>,
    /// The last reset applied, until an update records anything else. The rule is not idempotent
    /// (the re-anchored head is itself a cut point), so repeating the same reset is skipped.
    last_reset: Option<(u64, SafeHeadEntry)>,
    faults: FileFaults,
}

fn checksum(body: &[u8]) -> [u8; 8] {
    let digest = ring::digest::digest(&ring::digest::SHA256, body);
    digest.as_ref()[..8].try_into().expect("8 bytes")
}

impl SafeDb {
    /// Opens (or creates) the database at `path`, replaying its log.
    pub fn open(path: &Path, faults: FileFaults) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut db =
            Self { path: path.to_path_buf(), file, len: 0, entries: BTreeMap::new(), last_reset: None, faults };
        for record in bytes.chunks_exact(RECORD_LEN) {
            let (body, sum) = record.split_at(BODY_LEN);
            if checksum(body) != sum {
                break;
            }
            let kind = body[0];
            let l1_number = u64::from_be_bytes(body[1..9].try_into().expect("8 bytes"));
            let entry = SafeHeadEntry {
                l1_hash: B256::from_slice(&body[9..41]),
                l2_hash: B256::from_slice(&body[41..73]),
                l2_number: u64::from_be_bytes(body[73..81].try_into().expect("8 bytes")),
            };
            match kind {
                UPDATE => {
                    db.entries.insert(l1_number, entry);
                }
                RESET => db.apply_reset(l1_number, entry),
                _ => break,
            }
            db.len += RECORD_LEN as u64;
        }
        if db.len != bytes.len() as u64 {
            // A torn or corrupt tail: drop it so the next append starts on a record boundary.
            db.file.set_len(db.len)?;
            db.file.sync_all()?;
            (db.faults.after_sync)(&db.path)?;
        }
        Ok(db)
    }

    fn apply_reset(&mut self, l1_origin: u64, head: SafeHeadEntry) {
        let first = self
            .entries
            .range(l1_origin..)
            .find(|(_, entry)| entry.l2_number >= head.l2_number)
            .map(|(&number, _)| number);
        if let Some(first) = first {
            self.entries.split_off(&first);
            self.entries.insert(l1_origin, head);
        }
    }

    fn append(&mut self, kind: u8, l1_number: u64, entry: SafeHeadEntry) -> io::Result<()> {
        let mut record = [0u8; RECORD_LEN];
        record[0] = kind;
        record[1..9].copy_from_slice(&l1_number.to_be_bytes());
        record[9..41].copy_from_slice(entry.l1_hash.as_slice());
        record[41..73].copy_from_slice(entry.l2_hash.as_slice());
        record[73..81].copy_from_slice(&entry.l2_number.to_be_bytes());
        let sum = checksum(&record[..BODY_LEN]);
        record[BODY_LEN..].copy_from_slice(&sum);
        (self.faults.before_write)(&self.path, self.len, &record)?;
        // At the last record boundary, not appended: a write that failed partway (a full disk)
        // leaves part of a record past it, which this write then covers.
        self.file.write_all_at(&record, self.len)?;
        self.file.sync_data()?;
        (self.faults.after_sync)(&self.path)?;
        self.len += RECORD_LEN as u64;
        Ok(())
    }

    /// Records `safe_head` as derived up to `l1_block` (base-consensus's `safe_head_updated`).
    pub fn update(&mut self, safe_head: L2BlockInfo, l1_block: BlockInfo) -> io::Result<()> {
        let entry = SafeHeadEntry {
            l1_hash: l1_block.hash,
            l2_hash: safe_head.block_info.hash,
            l2_number: safe_head.block_info.number,
        };
        self.append(UPDATE, l1_block.number, entry)?;
        self.entries.insert(l1_block.number, entry);
        // Recording the reset head at its own origin (the engine's safe head report after the
        // reset) changes nothing, so the reset still counts as the last one applied.
        if self.last_reset != Some((l1_block.number, entry)) {
            self.last_reset = None;
        }
        Ok(())
    }

    /// Drops entries from the first one at or after `safe_head`'s L1 origin whose L2 head is at or
    /// beyond `safe_head`, and records `safe_head` at its origin; a no-op when no entry reaches
    /// it, for an unset head (zero hash), so entries below a real reset point always survive, and
    /// for the reset last applied with no update since (a restart resets on both the pipeline
    /// reset and EL sync completion, with the same head).
    pub fn reset(&mut self, safe_head: L2BlockInfo) -> io::Result<()> {
        if safe_head.block_info.hash == B256::ZERO {
            return Ok(());
        }
        let entry = SafeHeadEntry {
            l1_hash: safe_head.l1_origin.hash,
            l2_hash: safe_head.block_info.hash,
            l2_number: safe_head.block_info.number,
        };
        let origin = safe_head.l1_origin.number;
        if self.last_reset == Some((origin, entry)) {
            return Ok(());
        }
        if !self.entries.range(origin..).any(|(_, e)| e.l2_number >= entry.l2_number) {
            return Ok(());
        }
        self.append(RESET, origin, entry)?;
        self.apply_reset(origin, entry);
        self.last_reset = Some((origin, entry));
        Ok(())
    }

    /// The entry at the highest L1 number at or below `l1_number`.
    pub fn safe_head_at(&self, l1_number: u64) -> Option<(u64, SafeHeadEntry)> {
        self.entries.range(..=l1_number).next_back().map(|(&number, &entry)| (number, entry))
    }

    /// Every entry, in L1 order.
    pub const fn entries(&self) -> &BTreeMap<u64, SafeHeadEntry> {
        &self.entries
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use alloy_eips::BlockNumHash;

    use super::*;

    fn l2(number: u64, origin: u64) -> L2BlockInfo {
        L2BlockInfo {
            block_info: BlockInfo { hash: B256::with_last_byte(number as u8), number, ..Default::default() },
            l1_origin: BlockNumHash { number: origin, hash: B256::with_last_byte(100 + origin as u8) },
            seq_num: 0,
        }
    }

    fn l1(number: u64) -> BlockInfo {
        BlockInfo { hash: B256::with_last_byte(200 + number as u8), number, ..Default::default() }
    }

    #[test]
    fn reset_and_reopen_match_base_consensus_rules() {
        let dir = std::env::temp_dir().join(format!("tiger-cl-safedb-{}", std::process::id()));
        let path = dir.join("safedb");
        let _ = std::fs::remove_file(&path);
        let mut db = SafeDb::open(&path, FileFaults::NONE).unwrap();
        db.update(l2(10, 1), l1(3)).unwrap();
        db.update(l2(20, 2), l1(5)).unwrap();
        db.update(l2(30, 3), l1(7)).unwrap();
        // Reset to L2 18 (origin 2): the first entry from L1 2 on with L2 >= 18 is L1 5; it and
        // everything after go, and the head is recorded at its origin.
        db.reset(l2(18, 2)).unwrap();
        let expect: Vec<(u64, u64)> = vec![(2, 18), (3, 10)];
        let got: Vec<(u64, u64)> = db.entries().iter().map(|(k, v)| (*k, v.l2_number)).collect();
        assert_eq!(got, expect);
        // The engine reports the reset head as the safe head, then EL sync completion resets to
        // it again: L1 3 survives.
        db.update(l2(18, 2), BlockInfo { number: 2, hash: B256::with_last_byte(102), ..Default::default() })
            .unwrap();
        db.reset(l2(18, 2)).unwrap();
        let got: Vec<(u64, u64)> = db.entries().iter().map(|(k, v)| (*k, v.l2_number)).collect();
        assert_eq!(got, expect);
        // A reset no entry reaches changes nothing, and neither does an unset head.
        db.reset(l2(50, 9)).unwrap();
        db.reset(L2BlockInfo::default()).unwrap();
        assert_eq!(db.entries().len(), 2);
        assert_eq!(db.safe_head_at(4).unwrap().1.l2_number, 10);
        assert_eq!(db.safe_head_at(2).unwrap().1.l2_number, 18);
        assert!(db.safe_head_at(1).is_none());
        // A torn tail is dropped on reopen; the replayed state is the same.
        drop(db);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[1, 2, 3]).unwrap();
        drop(file);
        let db = SafeDb::open(&path, FileFaults::NONE).unwrap();
        let got: Vec<(u64, u64)> = db.entries().iter().map(|(k, v)| (*k, v.l2_number)).collect();
        assert_eq!(got, expect);
        assert_eq!(std::fs::metadata(&path).unwrap().len() % RECORD_LEN as u64, 0);
        // Part of a record left by a write that failed (a full disk), then a write that succeeds:
        // the record written after it survives a reopen.
        let mut db = db;
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[0xab; 40]).unwrap();
        drop(file);
        db.update(l2(60, 9), l1(9)).unwrap();
        drop(db);
        let db = SafeDb::open(&path, FileFaults::NONE).unwrap();
        assert_eq!(db.safe_head_at(9).unwrap().1.l2_number, 60);
        assert_eq!(db.entries().len(), expect.len() + 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
