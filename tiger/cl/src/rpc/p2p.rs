//! The text forms the `opp2p_*` methods take, checked as base-consensus's libp2p types check
//! them: a peer id (libp2p-identity 0.2 `PeerId::from_str`), a multiaddr (multiaddr 0.18
//! `Multiaddr::from_str`) and a subnet (ipnet 2 `IpNet`, whose serde error text is kept).

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use serde::{
    Deserialize, Deserializer,
    de::{self, Visitor},
};

/// The multihash codes a peer id may use: identity (an inlined public key) and SHA-256.
const IDENTITY: u64 = 0x00;
const SHA2_256: u64 = 0x12;
/// The longest inlined public key libp2p accepts.
const MAX_INLINE_KEY_LENGTH: usize = 42;
/// The largest multihash digest (`Multihash<64>`).
const MAX_DIGEST: u64 = 64;

/// A libp2p peer id, checked but not kept (its text is its canonical form).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PeerId;

impl PeerId {
    /// Parses base58 text as libp2p does; `None` when libp2p would reject it.
    pub(super) fn parse(text: &str) -> Option<Self> {
        Self::from_bytes(&base58_decode(text)?)
    }

    /// A multihash with the identity (at most 42 bytes) or SHA-256 code and nothing after it.
    fn from_bytes(mut bytes: &[u8]) -> Option<Self> {
        let code = read_varint(&mut bytes)?;
        let size = read_varint(&mut bytes)?;
        if size > MAX_DIGEST || bytes.len() as u64 != size {
            return None;
        }
        match code {
            SHA2_256 => Some(Self),
            IDENTITY if bytes.len() <= MAX_INLINE_KEY_LENGTH => Some(Self),
            _ => None,
        }
    }
}

/// An unsigned varint as unsigned-varint 0.8 reads one: at most 10 bytes, minimally encoded.
fn read_varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for i in 0..10 {
        let byte = *bytes.get(i)?;
        value |= u64::from(byte & 0x7f).wrapping_shl(7 * i as u32);
        if byte & 0x80 == 0 {
            if byte == 0 && i > 0 {
                return None;
            }
            *bytes = &bytes[i + 1..];
            return Some(value);
        }
    }
    None
}

/// Bitcoin base58, as `bs58::decode` reads it.
fn base58_decode(text: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let mut out: Vec<u8> = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        let mut carry = ALPHABET.iter().position(|&c| c == byte)? as u32;
        for digit in out.iter_mut().rev() {
            carry += u32::from(*digit) * 58;
            *digit = carry as u8;
            carry >>= 8;
        }
        while carry > 0 {
            out.insert(0, carry as u8);
            carry >>= 8;
        }
    }
    let zeros = text.bytes().take_while(|&b| b == b'1').count();
    let mut decoded = vec![0u8; zeros];
    decoded.extend(out.into_iter().skip_while(|&b| b == 0));
    Some(decoded)
}

/// A multiaddr's text form, checked protocol by protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Multiaddr {
    /// The first peer it names (`/p2p/<id>` or `/ipfs/<id>`), in base58.
    pub(super) peer_id: Option<String>,
}

impl Multiaddr {
    /// Parses `/proto/value/...`; `None` when multiaddr would reject it. The onion, garlic and
    /// certhash protocols are not read and count as invalid.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('/').peekable();
        if parts.next() != Some("") {
            return None;
        }
        let mut peer_id = None;
        while parts.peek().is_some() {
            match parts.next()? {
                "ip4" => {
                    parts.next()?.parse::<Ipv4Addr>().ok()?;
                }
                "ip6" => {
                    parts.next()?.parse::<Ipv6Addr>().ok()?;
                }
                "tcp" | "udp" | "dccp" | "sctp" => {
                    parts.next()?.parse::<u16>().ok()?;
                }
                "memory" => {
                    parts.next()?.parse::<u64>().ok()?;
                }
                "ipcidr" => {
                    parts.next()?.parse::<u8>().ok()?;
                }
                "dns" | "dns4" | "dns6" | "dnsaddr" | "unix" | "ip6zone" | "sni" => {
                    parts.next()?;
                }
                "x-parity-ws" | "x-parity-wss" => percent_decoded_utf8(parts.next()?)?,
                "p2p" | "ipfs" => {
                    let id = parts.next()?;
                    PeerId::from_bytes(&base58_decode(id)?)?;
                    peer_id.get_or_insert_with(|| id.to_owned());
                }
                "tls" | "noise" | "udt" | "utp" | "http" | "https" | "quic" | "quic-v1" | "webtransport" | "ws"
                | "wss" | "p2p-websocket-star" | "p2p-webrtc-star" | "webrtc-direct" | "p2p-webrtc-direct"
                | "p2p-circuit" | "p2p-stardust" | "webrtc" => {}
                _ => return None,
            }
        }
        Some(Self { peer_id })
    }
}

/// Whether percent-decoding `text` gives UTF-8.
fn percent_decoded_utf8(text: &str) -> Option<()> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (bytes.get(i + 1).and_then(|&b| hex(b)), bytes.get(i + 2).and_then(|&b| hex(b)))
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok().map(|_| ())
}

/// A subnet param, read as ipnet's `IpNet` reads one (and failing with its text): the address as
/// given, not truncated to the prefix, and the prefix length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IpNetParam(pub(super) IpAddr, pub(super) u8);

impl fmt::Display for IpNetParam {
    /// ipnet's `address/prefix` text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.0, self.1)
    }
}

impl<'de> Deserialize<'de> for IpNetParam {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct IpNetVisitor;

        impl Visitor<'_> for IpNetVisitor {
            type Value = IpNetParam;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("IPv4 or IPv6 network address")
            }

            fn visit_str<E: de::Error>(self, s: &str) -> Result<IpNetParam, E> {
                let (address, prefix) = ip_net(s).ok_or_else(|| E::custom("invalid IP address syntax"))?;
                Ok(IpNetParam(address, prefix))
            }
        }

        deserializer.deserialize_str(IpNetVisitor)
    }
}

/// `address/prefix` as ipnet's parser takes it: IPv4 octets of up to three digits (leading zeros
/// allowed) with a prefix of up to two digits below 33, or IPv6 with a prefix of up to three
/// digits below 129.
fn ip_net(text: &str) -> Option<(IpAddr, u8)> {
    let (address, prefix) = text.split_once('/')?;
    let number = |text: &str, digits: usize, below: u32| {
        (!text.is_empty() && text.len() <= digits && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<u32>().ok().filter(|n| *n < below))
            .flatten()
    };
    let octets: Vec<&str> = address.split('.').collect();
    if octets.len() == 4 {
        let octets = octets.iter().map(|octet| number(octet, 3, 256).map(|n| n as u8)).collect::<Option<Vec<u8>>>();
        if let Some(octets) = octets {
            let prefix = number(prefix, 2, 33)? as u8;
            return Some((IpAddr::from([octets[0], octets[1], octets[2], octets[3]]), prefix));
        }
    }
    Some((IpAddr::V6(address.parse::<Ipv6Addr>().ok()?), number(prefix, 3, 129)? as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A secp256k1 peer id (identity multihash of the protobuf public key), as base-consensus
    /// logs them.
    const PEER: &str = "16Uiu2HAmEEeSJrgmzQiNHvBkLFxsJVDKE1eta5rE9wLnfH4YQ4o8";

    #[test]
    fn peer_ids_and_multiaddrs_parse_as_libp2p_does() {
        assert!(PeerId::parse(PEER).is_some());
        // A SHA-256 peer id of any digest length up to 64.
        assert!(PeerId::parse("QmYyQSo1c1Ym7orWxLYvCrM2EmxFTANf8wXmmE7DWjhx5N").is_some());
        for bad in ["", "0", "16Uiu2HAmEEeSJrgmzQiNHvBkLFxsJVDKE1eta5rE9wLnfH4YQ4o", "1111"] {
            assert!(PeerId::parse(bad).is_none(), "{bad}");
        }
        let named = Multiaddr::parse(&format!("/ip4/192.0.2.1/tcp/9222/p2p/{PEER}"));
        assert_eq!(named, Some(Multiaddr { peer_id: Some(PEER.into()) }));
        assert_eq!(Multiaddr::parse("/dns4/example.com/tcp/1"), Some(Multiaddr { peer_id: None }));
        // The empty string is the empty multiaddr.
        assert_eq!(Multiaddr::parse(""), Some(Multiaddr { peer_id: None }));
        for bad in ["/", "ip4/1.2.3.4", "/ip4/1.2.3.4/", "/ip4/1.2.3", "/tcp/65536", "/p2p/x", "/foo"] {
            assert!(Multiaddr::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn subnets_parse_as_ipnet_does() {
        // ipnet keeps the address as given and prints it normalized.
        for (text, shown) in [
            ("192.0.2.7/24", "192.0.2.7/24"),
            ("010.0.0.1/08", "10.0.0.1/8"),
            ("2001:0db8::0/32", "2001:db8::/32"),
            ("::/0", "::/0"),
        ] {
            assert_eq!(ip_net(text).map(|(a, p)| IpNetParam(a, p).to_string()).as_deref(), Some(shown), "{text}");
        }
        for bad in ["192.0.2.0", "192.0.2.0/33", "1.2.3.4/008", "2001:db8::/129", "1.2.3.256/8", "x/1"] {
            assert!(ip_net(bad).is_none(), "{bad}");
        }
        let error = serde_json::from_str::<IpNetParam>(r#""1.2.3.4""#).unwrap_err().to_string();
        assert_eq!(error, "invalid IP address syntax at line 1 column 9");
    }
}
