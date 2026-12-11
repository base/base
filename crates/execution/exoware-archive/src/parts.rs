//! Continuation parts of block-family values.
//!
//! A store value holds at most [`VALUE_PART_LEN`] bytes. A block-family value shorter than the
//! part length is stored unchanged in its base row. A longer one, or one of exactly the part
//! length, stores its first part-length bytes in the base row and the rest in continuation rows
//! [`ArchiveKey::block_part`] `1, 2, …`. Every part but the last is exactly the part length and
//! the last is shorter, empty when the value length is a multiple of the part length, so "a part
//! shorter than the part length ends the value" holds without exception.
//!
//! Reassembly bounds total accumulated bytes to [`MAX_ASSEMBLED_VALUE_BYTES`] so a corrupt or
//! adversarial store cannot exhaust reader memory with an unbounded continuation chain.

use bytes::Bytes;

use crate::{ArchiveError, ArchiveKey, Family, VALUE_PART_LEN};

/// Maximum total bytes accepted when reassembling a single continued block-family value
/// (`8 × 32 MiB = 256 MiB`). Protects readers from memory exhaustion on corrupt continuation
/// chains while staying well above valid Base block payloads.
pub const MAX_ASSEMBLED_VALUE_BYTES: usize = 256 * 1024 * 1024;

/// Splits block-family values into parts and reassembles them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValueParts {
    /// Bytes per part; [`VALUE_PART_LEN`] in the format, smaller in tests.
    pub part_len: usize,
    /// Maximum assembled bytes accepted by [`PartAssembly`].
    pub max_assembled_bytes: usize,
}

impl Default for ValueParts {
    fn default() -> Self {
        Self::new(VALUE_PART_LEN)
    }
}

impl ValueParts {
    /// Parts of `part_len` bytes (at least one) with the default assembled byte cap.
    pub const fn new(part_len: usize) -> Self {
        Self::with_max_assembled(part_len, MAX_ASSEMBLED_VALUE_BYTES)
    }

    /// Parts of `part_len` bytes with an explicit assembled byte cap.
    pub const fn with_max_assembled(part_len: usize, max_assembled_bytes: usize) -> Self {
        assert!(part_len > 0, "part length must be positive");
        Self { part_len, max_assembled_bytes }
    }

    /// Number of continuation parts after the base row for a value of `len` bytes.
    pub const fn continuations(&self, len: usize) -> usize {
        len / self.part_len
    }

    /// Largest value length accepted by both [`Self::split`] and [`Self::assemble`]: the smaller
    /// of the `u16::MAX` continuation ceiling and [`Self::max_assembled_bytes`].
    pub const fn max_len(&self) -> usize {
        let wire_max = self.part_len.saturating_mul(u16::MAX as usize + 1).saturating_sub(1);
        if self.max_assembled_bytes < wire_max { self.max_assembled_bytes } else { wire_max }
    }

    /// Splits `value` into its base part followed by its continuation parts `1, 2, …`. Fails
    /// with [`ArchiveError::TooManyParts`] when `value` exceeds [`Self::max_len`].
    pub fn split<'a>(
        &self,
        value: &'a [u8],
    ) -> Result<impl Iterator<Item = &'a [u8]> + 'a, ArchiveError> {
        let len = value.len();
        let max = self.max_len();
        if len > max {
            return Err(ArchiveError::TooManyParts { len, max });
        }
        let part_len = self.part_len;
        Ok((0..=self.continuations(len))
            .map(move |i| &value[(i * part_len).min(len)..((i + 1) * part_len).min(len)]))
    }

    /// Splits block `number`'s `family` value into its rows: the base key and, when it
    /// continues, the continuation keys `1, 2, …`. Payload bytes are sliced zero-copy via
    /// [`Bytes`].
    pub fn rows(
        &self,
        family: Family,
        number: u64,
        value: Vec<u8>,
    ) -> Result<Vec<(Bytes, Bytes)>, ArchiveError> {
        let max = self.max_len();
        if value.len() > max {
            return Err(ArchiveError::TooManyParts { len: value.len(), max });
        }
        let value = Bytes::from(value);
        if value.len() < self.part_len {
            return Ok(vec![(ArchiveKey::block(family, number), value)]);
        }
        let mut out = Vec::with_capacity(value.len() / self.part_len + 1);
        let mut offset = 0usize;
        let mut part = 0u16;
        loop {
            let end = (offset + self.part_len).min(value.len());
            let key = if part == 0 {
                ArchiveKey::block(family, number)
            } else {
                ArchiveKey::block_part(family, number, part)
            };
            out.push((key, value.slice(offset..end)));
            if end - offset < self.part_len {
                break;
            }
            offset = end;
            part += 1;
        }
        Ok(out)
    }

    /// Starts reassembling block `number`'s `family` value from its base row. A base value
    /// longer than the part length or the assembled byte cap is rejected.
    pub fn assemble(
        &self,
        family: Family,
        number: u64,
        base: Bytes,
    ) -> Result<PartAssembly, ArchiveError> {
        let mut assembly =
            PartAssembly { parts: *self, family, number, value: Vec::new(), base, next: Some(1) };
        assembly.check(0, assembly.base.len())?;
        if assembly.base.len() > self.max_assembled_bytes {
            return Err(assembly.corrupt(format!(
                "base row of {} bytes exceeds the {}-byte assembled limit",
                assembly.base.len(),
                self.max_assembled_bytes
            )));
        }
        if assembly.base.len() < self.part_len {
            assembly.next = None;
        } else {
            assembly.value.extend_from_slice(&assembly.base);
        }
        Ok(assembly)
    }
}

/// A block-family value being reassembled part by part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartAssembly {
    /// Part length and assembled byte cap.
    pub parts: ValueParts,
    /// Family of the value.
    pub family: Family,
    /// Block number.
    pub number: u64,
    /// Concatenated parts, when the value continues past its base row.
    pub value: Vec<u8>,
    /// Base row value.
    pub base: Bytes,
    /// Index of the next part to read; `None` once a part shorter than the part length ended
    /// the value.
    pub next: Option<u16>,
}

impl PartAssembly {
    /// Index of the next continuation part, or `None` when the value is complete.
    pub const fn next_part(&self) -> Option<u16> {
        self.next
    }

    /// Continuation key of the next part, or `None` when the value is complete.
    pub fn next_key(&self) -> Option<Bytes> {
        self.next.map(|part| ArchiveKey::block_part(self.family, self.number, part))
    }

    /// Bytes accumulated so far across the base row and any pushed continuation parts.
    pub const fn assembled_len(&self) -> usize {
        if self.value.is_empty() { self.base.len() } else { self.value.len() }
    }

    /// Remaining value bytes allowed before exceeding [`ValueParts::max_assembled_bytes`].
    pub const fn remaining_bytes(&self) -> usize {
        self.parts.max_assembled_bytes.saturating_sub(self.assembled_len())
    }

    /// Maximum legal continuation parts remaining from [`Self::next_part`], bounded by both the
    /// remaining byte budget (including a final terminating part) and the `u16` part ceiling.
    pub const fn max_remaining_parts(&self) -> usize {
        let Some(next) = self.next else { return 0 };
        let by_budget = (self.remaining_bytes() / self.parts.part_len).saturating_add(1);
        let by_index = ((u16::MAX - next) as usize).saturating_add(1);
        if by_budget < by_index { by_budget } else { by_index }
    }

    /// Appends continuation part `part`. Fails when the value is already complete, when `part`
    /// is out of order, when the part exceeds `part_len`, or when total bytes exceed
    /// `max_assembled_bytes`.
    pub fn push(&mut self, part: u16, value: &[u8]) -> Result<(), ArchiveError> {
        let Some(next) = self.next else {
            return Err(self.corrupt(format!("has extra data in part {part} after its last part")));
        };
        if part != next {
            return Err(self.missing());
        }
        self.check(part, value.len())?;
        let total = self.value.len().saturating_add(value.len());
        if total > self.parts.max_assembled_bytes {
            return Err(self.corrupt(format!(
                "assembled size {total} exceeds the {}-byte limit at part {part}",
                self.parts.max_assembled_bytes
            )));
        }
        self.value.extend_from_slice(value);
        if value.len() < self.parts.part_len {
            self.next = None;
        } else if part == u16::MAX {
            return Err(self.corrupt("continues past the last possible part".to_string()));
        } else {
            self.next = Some(part + 1);
        }
        Ok(())
    }

    /// The error for a missing next part.
    pub fn missing(&self) -> ArchiveError {
        let part = self.next.unwrap_or_default();
        self.corrupt(format!("is missing continuation part {part}"))
    }

    /// The complete value; fails while a part is still missing.
    pub fn finish(self) -> Result<Bytes, ArchiveError> {
        if self.next.is_some() {
            return Err(self.missing());
        }
        Ok(if self.value.is_empty() { self.base } else { Bytes::from(self.value) })
    }

    /// Fails when part `part` of `len` bytes is longer than the part length.
    fn check(&self, part: u16, len: usize) -> Result<(), ArchiveError> {
        if len > self.parts.part_len {
            return Err(self.corrupt(format!(
                "part {part} has {len} bytes, above the {}-byte part length",
                self.parts.part_len
            )));
        }
        Ok(())
    }

    /// An [`ArchiveError::Unavailable`] for this value with `reason`.
    fn corrupt(&self, reason: String) -> ArchiveError {
        ArchiveError::unavailable(
            self.family.domain(),
            format!("value of block {} {reason} (corrupt store)", self.number),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ArchiveDomain;

    /// Values at, below, and above the part boundary split and reassemble identically, with
    /// exact multiples terminating in an empty final part.
    #[test]
    fn split_and_reassemble_boundaries() {
        let parts = ValueParts::new(4);
        for len in [0usize, 3, 4, 5, 8, 9] {
            let value: Vec<u8> = (0..len).map(|i| (i * 17 + 3) as u8).collect();
            let rows = parts.rows(Family::Body, 7, value.clone()).unwrap();
            assert_eq!(rows.len(), len / 4 + 1, "row count for len {len}");
            assert!(rows.windows(2).all(|w| w[0].0 < w[1].0), "keys strictly increasing");
            let mut assembly = parts.assemble(Family::Body, 7, rows[0].1.clone()).unwrap();
            for (i, (_, part)) in rows[1..].iter().enumerate() {
                assembly.push((i + 1) as u16, part).unwrap();
            }
            assert_eq!(assembly.finish().unwrap().as_ref(), value.as_slice(), "roundtrip {len}");
        }
    }

    /// Missing, skipped, extra, over-long, and over-budget parts are all rejected as
    /// `Unavailable`.
    #[test]
    fn reassembly_rejects_corrupt_and_over_budget_parts() {
        let parts = ValueParts::with_max_assembled(4, 10);
        // Over-long base row
        assert!(matches!(
            parts.assemble(Family::Body, 1, Bytes::from_static(b"12345")),
            Err(ArchiveError::Unavailable { domain: ArchiveDomain::Body, .. })
        ));
        // Missing continuation
        let incomplete = parts.assemble(Family::Body, 1, Bytes::from_static(b"1234")).unwrap();
        assert!(matches!(
            incomplete.finish(),
            Err(ArchiveError::Unavailable { domain: ArchiveDomain::Body, .. })
        ));
        // Out-of-order part
        let mut skipped = parts.assemble(Family::Body, 1, Bytes::from_static(b"1234")).unwrap();
        assert!(matches!(
            skipped.push(2, b"56"),
            Err(ArchiveError::Unavailable { domain: ArchiveDomain::Body, .. })
        ));
        // Extra part after terminator
        let mut done = parts.assemble(Family::Body, 1, Bytes::from_static(b"1234")).unwrap();
        done.push(1, b"56").unwrap();
        assert!(matches!(
            done.push(2, b"7"),
            Err(ArchiveError::Unavailable { domain: ArchiveDomain::Body, .. })
        ));
        // Exceeding assembled byte cap (DoS protection)
        let mut bounded = parts.assemble(Family::Body, 1, Bytes::from_static(b"1234")).unwrap();
        bounded.push(1, b"5678").unwrap();
        assert!(matches!(
            bounded.push(2, b"9ab"),
            Err(ArchiveError::Unavailable { domain: ArchiveDomain::Body, .. })
        ));
        // Split and rows enforce the same assembled byte cap as PartAssembly
        assert!(matches!(
            parts.split(&[0u8; 11]),
            Err(ArchiveError::TooManyParts { len: 11, max: 10 })
        ));
        assert!(matches!(
            parts.rows(Family::Body, 1, vec![0u8; 11]),
            Err(ArchiveError::TooManyParts { len: 11, max: 10 })
        ));
        // Split enforces u16::MAX continuation cap
        let tiny = ValueParts::new(1);
        assert!(matches!(
            tiny.split(&vec![0u8; tiny.max_len() + 1]),
            Err(ArchiveError::TooManyParts { .. })
        ));
    }
}
