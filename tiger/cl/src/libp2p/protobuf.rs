//! Hand-written protobuf for the few libp2p messages tiger reads and writes. The reader is a
//! port of `quick-protobuf` 0.8's `BytesReader` (what rust-libp2p decodes with), so malformed
//! input is accepted or rejected the same way: tags and lengths are read as truncating
//! 32-bit varints, unknown fields (including a known field number with another wire type) are
//! skipped, groups are an error, and a nested length is not clipped to its parent.

/// Why a protobuf message is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProtoError {
    /// The input ends inside a field.
    Eof,
    /// A varint of more than 10 bytes.
    Varint,
    /// A string that is not UTF-8.
    Utf8,
    /// A group or an unknown wire type.
    WireType,
}

/// A cursor over a message, with quick-protobuf's `start`/`end` semantics.
#[derive(Debug)]
pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    start: usize,
    end: usize,
}

impl<'a> Reader<'a> {
    /// A reader over the whole of `bytes`.
    pub(super) const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, start: 0, end: bytes.len() }
    }

    /// Whether the current message is done.
    pub(super) const fn is_eof(&self) -> bool {
        self.start == self.end
    }

    fn read_u8(&mut self) -> Result<u8, ProtoError> {
        let b = *self.bytes.get(self.start).ok_or(ProtoError::Eof)?;
        self.start += 1;
        Ok(b)
    }

    /// quick-protobuf's `read_varint32`: five bytes, the fifth's top bits dropped, then up to
    /// five more bytes skipped.
    pub(super) fn varint32(&mut self) -> Result<u32, ProtoError> {
        let mut r = 0u32;
        for i in 0..4 {
            let b = self.read_u8()?;
            r |= ((b & 0x7f) as u32) << (7 * i);
            if b & 0x80 == 0 {
                return Ok(r);
            }
        }
        let b = self.read_u8()?;
        r |= ((b & 0xf) as u32) << 28;
        if b & 0x80 == 0 {
            return Ok(r);
        }
        for _ in 0..5 {
            if self.read_u8()? & 0x80 == 0 {
                return Ok(r);
            }
        }
        Err(ProtoError::Varint)
    }

    /// quick-protobuf's `read_varint64`: ten bytes at most, extra bits dropped.
    pub(super) fn varint64(&mut self) -> Result<u64, ProtoError> {
        let mut r = 0u64;
        for i in 0..9 {
            let b = self.read_u8()?;
            r |= ((b & 0x7f) as u64) << (7 * i);
            if b & 0x80 == 0 {
                return Ok(r);
            }
        }
        let b = self.read_u8()?;
        // The tenth byte: quick-protobuf keeps its bits as `r2 |= b << 7` in a u32 shifted by
        // 56, so only its lowest bit lands inside 64 bits.
        r |= (b as u64) << 63;
        if b & 0x80 == 0 {
            return Ok(r);
        }
        Err(ProtoError::Varint)
    }

    /// The next tag (field number << 3 | wire type).
    pub(super) fn tag(&mut self) -> Result<u32, ProtoError> {
        self.varint32()
    }

    /// A length-delimited field's bytes.
    pub(super) fn bytes(&mut self) -> Result<&'a [u8], ProtoError> {
        let len = self.varint32()? as usize;
        let end = self.start.checked_add(len).ok_or(ProtoError::Eof)?;
        let value = self.bytes.get(self.start..end).ok_or(ProtoError::Eof)?;
        self.start = end;
        Ok(value)
    }

    /// A length-delimited UTF-8 string.
    pub(super) fn string(&mut self) -> Result<&'a str, ProtoError> {
        std::str::from_utf8(self.bytes()?).map_err(|_| ProtoError::Utf8)
    }

    /// A bool (any nonzero varint).
    pub(super) fn bool(&mut self) -> Result<bool, ProtoError> {
        Ok(self.varint32()? != 0)
    }

    /// A nested message: `read` runs with the end set to the declared length, which (as in
    /// quick-protobuf) is not checked against the parent's end.
    pub(super) fn message<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, ProtoError>,
    ) -> Result<T, ProtoError> {
        let len = self.varint32()? as usize;
        let outer_end = self.end;
        self.end = self.start.wrapping_add(len);
        let value = read(self)?;
        self.start = self.end;
        self.end = outer_end;
        Ok(value)
    }

    /// Skips a field with `tag` by its wire type.
    pub(super) fn skip(&mut self, tag: u32) -> Result<(), ProtoError> {
        let len = match tag & 7 {
            0 => {
                self.varint64()?;
                return Ok(());
            }
            1 => 8,
            5 => 4,
            2 => self.varint64()? as usize,
            _ => return Err(ProtoError::WireType),
        };
        if self.end.wrapping_sub(self.start) < len || self.end < self.start {
            return Err(ProtoError::Eof);
        }
        self.start += len;
        Ok(())
    }
}

/// Appends an unsigned varint.
pub(super) fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// The encoded length of a varint.
pub(super) const fn varint_len(value: u64) -> usize {
    let bits = 64 - (value | 1).leading_zeros() as usize;
    bits.div_ceil(7)
}

/// Appends a length-delimited field.
pub(super) fn put_bytes(out: &mut Vec<u8>, field: u32, value: &[u8]) {
    put_varint(out, (field << 3 | 2) as u64);
    put_varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

/// Appends a varint field.
pub(super) fn put_uint(out: &mut Vec<u8>, field: u32, value: u64) {
    put_varint(out, (field << 3) as u64);
    put_varint(out, value);
}

/// Reads a varint-length-prefixed frame from the front of `buf`: `Ok(None)` when incomplete,
/// an error when the length is malformed (unsigned-varint's rules: at most 10 bytes, minimal
/// encoding, no overflow) or above `max`.
pub(super) fn split_frame(buf: &[u8], max: usize) -> Result<Option<(usize, usize)>, ()> {
    match uvarint(buf) {
        Ok(Some((len, used))) => {
            if len > max as u64 {
                return Err(());
            }
            let len = len as usize;
            if buf.len() - used < len { Ok(None) } else { Ok(Some((used, len))) }
        }
        Ok(None) => Ok(None),
        Err(()) => Err(()),
    }
}

/// unsigned-varint 0.8's u64 decoding: `Ok(None)` while the input is incomplete, an error for
/// an overlong (more than 10 bytes), overflowing or non-minimal encoding.
pub(super) fn uvarint(buf: &[u8]) -> Result<Option<(u64, usize)>, ()> {
    let mut value = 0u64;
    for (i, &b) in buf.iter().enumerate() {
        if i >= 10 {
            return Err(());
        }
        // The tenth byte's bits above 2^64 are dropped, as unsigned-varint 0.8's `u64` does.
        value |= ((b & 0x7f) as u64) << (7 * i);
        if b & 0x80 == 0 {
            if b == 0 && i > 0 {
                return Err(());
            }
            return Ok(Some((value, i + 1)));
        }
    }
    if buf.len() >= 10 { Err(()) } else { Ok(None) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_match_quick_protobuf_and_unsigned_varint() {
        // Truncating 32-bit varint: 2^32 + 5 reads as 5.
        let mut buf = Vec::new();
        put_varint(&mut buf, (1 << 32) + 5);
        assert_eq!(Reader::new(&buf).varint32(), Ok(5));
        assert_eq!(Reader::new(&buf).varint64(), Ok((1 << 32) + 5));
        assert_eq!(Reader::new(&[0xff; 11]).varint64(), Err(ProtoError::Varint));
        assert_eq!(varint_len(0), 1);
        assert_eq!(varint_len(127), 1);
        assert_eq!(varint_len(128), 2);
        // unsigned-varint: minimal encodings only.
        assert_eq!(uvarint(&[0x80, 0x00]), Err(()));
        assert_eq!(uvarint(&[0x00]), Ok(Some((0, 1))));
        assert_eq!(uvarint(&[0x80]), Ok(None));
        assert_eq!(uvarint(&[0xac, 0x02]), Ok(Some((300, 2))));
        // Ten bytes: the last byte's bits past 2^64 are dropped, an eleventh byte overflows.
        let mut ten = [0x80u8; 10];
        ten[9] = 0x02;
        assert_eq!(uvarint(&ten), Ok(Some((0, 10))));
        ten[9] = 0x03;
        assert_eq!(uvarint(&ten), Ok(Some((1 << 63, 10))));
        assert_eq!(uvarint(&[0xff; 11]), Err(()));
        assert_eq!(split_frame(&[3, 1, 2], 10), Ok(None));
        assert_eq!(split_frame(&[3, 1, 2, 3], 2), Err(()));
        assert_eq!(split_frame(&[3, 1, 2, 3, 9], 10), Ok(Some((1, 3))));
    }

    #[test]
    fn skips_unknown_fields_and_rejects_groups() {
        let mut buf = Vec::new();
        put_uint(&mut buf, 9, 7);
        put_bytes(&mut buf, 1, b"x");
        let mut r = Reader::new(&buf);
        let tag = r.tag().unwrap();
        r.skip(tag).unwrap();
        assert_eq!(r.tag(), Ok(10));
        assert_eq!(r.bytes(), Ok(&b"x"[..]));
        assert!(r.is_eof());
        assert_eq!(Reader::new(&[0x0b]).skip(0x0b), Err(ProtoError::WireType));
    }
}
