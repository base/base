//! multistream-select 1.0, which picks the security protocol and the muxer on a connection
//! and the protocol of every yamux stream. A message is an unsigned-varint length, then the
//! text and a newline; `na` refuses a proposal.

use std::io::{self, Read, Write};

use super::protobuf::{put_varint, uvarint};

/// The header both sides send first.
pub(super) const HEADER: &str = "/multistream/1.0.0";
/// The refusal.
pub(super) const NA: &str = "na";
/// rust-libp2p's limit on a message (two varint bytes of length).
const MAX_MESSAGE: usize = 16383;
/// Proposals a listener answers before it gives up on a stream.
pub(super) const MAX_PROPOSALS: usize = 16;

/// Appends `text` as a message.
pub(super) fn put_message(out: &mut Vec<u8>, text: &str) {
    put_varint(out, text.len() as u64 + 1);
    out.extend_from_slice(text.as_bytes());
    out.push(b'\n');
}

/// Takes one message from the front of `buf`: `Ok(None)` while incomplete, an error for a
/// malformed one.
pub(super) fn take_message(buf: &mut Vec<u8>) -> io::Result<Option<String>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "bad multistream message");
    let Some((len, used)) = uvarint(buf).map_err(|()| invalid())? else {
        return if buf.len() > 2 { Err(invalid()) } else { Ok(None) };
    };
    if used > 2 || len as usize > MAX_MESSAGE || len == 0 {
        return Err(invalid());
    }
    let end = used + len as usize;
    if buf.len() < end {
        return Ok(None);
    }
    let body = &buf[used..end];
    if body.last() != Some(&b'\n') {
        return Err(invalid());
    }
    let text = std::str::from_utf8(&body[..body.len() - 1]).map_err(|_| invalid())?.to_string();
    buf.drain(..end);
    Ok(Some(text))
}

fn read_message(stream: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<String> {
    loop {
        if let Some(message) = take_message(buf)? {
            return Ok(message);
        }
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte)?;
        buf.push(byte[0]);
    }
}

/// Proposes `protocols` in order as the dialer; returns the index of the accepted one, or
/// `None` when all were refused. Sends the header and the first proposal together.
pub(super) fn dialer_select<S: Read + Write>(
    stream: &mut S,
    protocols: &[&str],
) -> io::Result<Option<usize>> {
    let mut out = Vec::new();
    put_message(&mut out, HEADER);
    let mut buf = Vec::new();
    for (i, protocol) in protocols.iter().enumerate() {
        put_message(&mut out, protocol);
        stream.write_all(&out)?;
        stream.flush()?;
        out.clear();
        if i == 0 && read_message(stream, &mut buf)? != HEADER {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad multistream header"));
        }
        let answer = read_message(stream, &mut buf)?;
        if answer == *protocol {
            return Ok(Some(i));
        }
        if answer != NA {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected multistream answer",
            ));
        }
    }
    Ok(None)
}

/// Answers proposals as the listener until one of `supported` is proposed; returns its index.
pub(super) fn listener_select<S: Read + Write>(
    stream: &mut S,
    supported: &[&str],
) -> io::Result<usize> {
    let mut buf = Vec::new();
    if read_message(stream, &mut buf)? != HEADER {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad multistream header"));
    }
    let mut out = Vec::new();
    put_message(&mut out, HEADER);
    for _ in 0..MAX_PROPOSALS {
        let proposal = read_message(stream, &mut buf)?;
        if let Some(i) = supported.iter().position(|p| *p == proposal) {
            put_message(&mut out, &proposal);
            stream.write_all(&out)?;
            stream.flush()?;
            return Ok(i);
        }
        put_message(&mut out, NA);
        stream.write_all(&out)?;
        stream.flush()?;
        out.clear();
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "too many multistream proposals"))
}

#[cfg(test)]
mod tests {
    use std::{net::TcpListener, thread};

    use super::*;

    #[test]
    fn negotiates_after_refusals() {
        let mut buf = Vec::new();
        put_message(&mut buf, HEADER);
        assert_eq!(buf[0] as usize, HEADER.len() + 1);
        assert_eq!(take_message(&mut buf).unwrap().as_deref(), Some(HEADER));
        assert!(take_message(&mut vec![3, b'n', b'a']).unwrap().is_none());
        assert!(take_message(&mut vec![2, b'n', b'a']).is_err());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            listener_select(&mut stream, &["/yamux/1.0.0"]).unwrap()
        });
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        assert_eq!(dialer_select(&mut stream, &["/mplex/6.7.0", "/yamux/1.0.0"]).unwrap(), Some(1));
        assert_eq!(server.join().unwrap(), 0);
    }
}
