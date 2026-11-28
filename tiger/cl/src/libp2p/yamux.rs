//! yamux (`/yamux/1.0.0`), the stream muxer base-consensus offers: 12-byte frame headers,
//! per-stream credit windows of 256 KiB, SYN/ACK/FIN/RST flags, pings and go-away. This file
//! holds the frame codec and the send-side credit bookkeeping; the driver owns the streams.

use std::collections::{HashMap, VecDeque};

/// The header length.
pub(super) const HEADER_LEN: usize = 12;
/// A stream's initial window, both directions (yamux spec; yamux 0.13's default).
pub(super) const INITIAL_WINDOW: u32 = 256 * 1024;
/// The largest data frame tiger sends (yamux 0.13's `split_send_size`).
pub(super) const MAX_SEND_FRAME: usize = 16 * 1024;

/// Frame types.
pub(super) const TYPE_DATA: u8 = 0;
pub(super) const TYPE_WINDOW_UPDATE: u8 = 1;
pub(super) const TYPE_PING: u8 = 2;
pub(super) const TYPE_GO_AWAY: u8 = 3;

/// Flags.
pub(super) const SYN: u16 = 1;
pub(super) const ACK: u16 = 2;
pub(super) const FIN: u16 = 4;
pub(super) const RST: u16 = 8;

/// A frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Header {
    pub(super) kind: u8,
    pub(super) flags: u16,
    pub(super) stream: u32,
    pub(super) length: u32,
}

impl Header {
    pub(super) fn encode(&self, out: &mut Vec<u8>) {
        out.push(0);
        out.push(self.kind);
        out.extend_from_slice(&self.flags.to_be_bytes());
        out.extend_from_slice(&self.stream.to_be_bytes());
        out.extend_from_slice(&self.length.to_be_bytes());
    }

    /// Decodes a header; `None` for an unknown version or type.
    pub(super) fn decode(bytes: &[u8; HEADER_LEN]) -> Option<Self> {
        if bytes[0] != 0 || bytes[1] > TYPE_GO_AWAY {
            return None;
        }
        Some(Self {
            kind: bytes[1],
            flags: u16::from_be_bytes([bytes[2], bytes[3]]),
            stream: u32::from_be_bytes(bytes[4..8].try_into().unwrap()),
            length: u32::from_be_bytes(bytes[8..12].try_into().unwrap()),
        })
    }
}

/// Appends a frame with no body (window update, ping, go-away, or an empty data frame).
pub(super) fn put_control(out: &mut Vec<u8>, kind: u8, flags: u16, stream: u32, length: u32) {
    Header { kind, flags, stream, length }.encode(out);
}

/// Send-side state of the streams on one connection: credit and the bytes waiting for it.
#[derive(Debug, Default)]
pub(super) struct SendStreams {
    streams: HashMap<u32, SendStream>,
}

#[derive(Debug)]
struct SendStream {
    credit: u32,
    /// Flags for the next frame (SYN or ACK, sent once).
    open_flags: u16,
    queue: VecDeque<u8>,
    fin: bool,
}

impl SendStreams {
    /// Registers a stream with the flags its first frame carries (SYN for ours, ACK for theirs).
    pub(super) fn open(&mut self, stream: u32, open_flags: u16) {
        self.streams.entry(stream).or_insert(SendStream {
            credit: INITIAL_WINDOW,
            open_flags,
            queue: VecDeque::new(),
            fin: false,
        });
    }

    /// Queues `data` on `stream`; `fin` half-closes it after the data. Unknown streams drop it.
    pub(super) fn push(&mut self, stream: u32, data: &[u8], fin: bool) {
        if let Some(s) = self.streams.get_mut(&stream) {
            s.queue.extend(data);
            s.fin |= fin;
        }
    }

    /// Adds credit from a window update.
    pub(super) fn credit(&mut self, stream: u32, delta: u32) {
        if let Some(s) = self.streams.get_mut(&stream) {
            s.credit = s.credit.saturating_add(delta);
        }
    }

    /// Forgets a stream (reset or fully closed).
    pub(super) fn close(&mut self, stream: u32) {
        self.streams.remove(&stream);
    }

    /// Bytes queued on all streams.
    pub(super) fn queued(&self) -> usize {
        self.streams.values().map(|s| s.queue.len()).sum()
    }

    /// Appends every frame that credit allows to `out`.
    pub(super) fn drain(&mut self, out: &mut Vec<u8>) {
        let mut closed = Vec::new();
        for (&id, s) in &mut self.streams {
            while !s.queue.is_empty() && s.credit > 0 {
                let n = s.queue.len().min(s.credit as usize).min(MAX_SEND_FRAME);
                let last = n == s.queue.len();
                let mut flags = std::mem::take(&mut s.open_flags);
                if last && s.fin {
                    flags |= FIN;
                }
                put_control(out, TYPE_DATA, flags, id, n as u32);
                out.extend(s.queue.drain(..n));
                s.credit -= n as u32;
                if last && s.fin {
                    closed.push(id);
                }
            }
            if s.queue.is_empty() && (s.open_flags != 0 || s.fin) && !closed.contains(&id) {
                let flags = std::mem::take(&mut s.open_flags) | if s.fin { FIN } else { 0 };
                put_control(out, TYPE_WINDOW_UPDATE, flags, id, 0);
                if s.fin {
                    closed.push(id);
                }
            }
        }
        for id in closed {
            self.streams.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(mut bytes: &[u8]) -> Vec<(Header, usize)> {
        let mut out = Vec::new();
        while !bytes.is_empty() {
            let header = Header::decode(bytes[..HEADER_LEN].try_into().unwrap()).unwrap();
            let body = if header.kind == TYPE_DATA { header.length as usize } else { 0 };
            out.push((header, body));
            bytes = &bytes[HEADER_LEN + body..];
        }
        out
    }

    #[test]
    fn data_respects_credit_and_flags() {
        let mut streams = SendStreams::default();
        streams.open(1, SYN);
        streams.push(1, &vec![7u8; INITIAL_WINDOW as usize + 10], false);
        let mut out = Vec::new();
        streams.drain(&mut out);
        let sent = frames(&out);
        assert_eq!(sent[0].0.flags, SYN);
        assert!(sent[1..].iter().all(|(h, _)| h.flags == 0));
        assert_eq!(sent.iter().map(|(_, n)| n).sum::<usize>(), INITIAL_WINDOW as usize);
        assert_eq!(streams.queued(), 10);
        // A window update releases the rest; FIN rides on the last frame.
        streams.push(1, &[], true);
        streams.credit(1, 100);
        out.clear();
        streams.drain(&mut out);
        assert_eq!(
            frames(&out),
            [(Header { kind: TYPE_DATA, flags: FIN, stream: 1, length: 10 }, 10)]
        );
        assert_eq!(streams.queued(), 0);
        // An inbound stream with nothing to send yet is acknowledged with a window update.
        streams.open(2, ACK);
        out.clear();
        streams.drain(&mut out);
        assert_eq!(
            frames(&out),
            [(Header { kind: TYPE_WINDOW_UPDATE, flags: ACK, stream: 2, length: 0 }, 0)]
        );
    }
}
