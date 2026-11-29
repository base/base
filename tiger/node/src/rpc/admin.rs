//! The `admin_` methods over tiger's devp2p network, answered as base-reth's `AdminApi`: node and
//! peer info, and adding and removing (trusted) peers. Peers are named by enode URLs, parsed by a
//! small parser that gives reth's `url`-crate errors for the common mistakes only (see SCOPE.md).

use std::{
    marker::PhantomData,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    str::FromStr,
};

use alloy_primitives::{hex, keccak256};
use base_tiger_net::{Enr, Network, NodeRecord, PeerId};
use serde::{
    Deserialize, Deserializer,
    de::{Error, Visitor},
};
use serde_json::{Value, json};

use super::param;
use crate::{Node, RpcError};

/// reth's `NodeRecordParseError::InvalidUrl` prefix.
const INVALID_URL: &str = "Failed to parse url: ";

/// A peer as reth's `NodeRecord` parses it: `enode://<id>@<ip>:<port>[?discport=<port>]`.
#[derive(Debug)]
pub(super) struct Enode(NodeRecord);

impl FromStr for Enode {
    type Err = String;

    /// The checks of reth's `NodeRecord::from_str` in its order: the URL (scheme, host, port),
    /// the discovery port, then the id.
    fn from_str(text: &str) -> Result<Self, String> {
        let url = Url::parse(text).map_err(|error| format!("{INVALID_URL}{error}"))?;
        let address = match url.host.strip_prefix('[').and_then(|host| host.strip_suffix(']')) {
            Some(ipv6) => IpAddr::V6(Ipv6Addr::from_str(ipv6).map_err(|_| format!("{INVALID_URL}invalid IPv6 address"))?),
            None => IpAddr::V4(Ipv4Addr::from_str(url.host).map_err(|error| format!("{INVALID_URL}{error}"))?),
        };
        let port = url.port.ok_or_else(|| format!("{INVALID_URL}no port specified"))?;
        let discport = url.query.split('&').find_map(|pair| pair.strip_prefix("discport="));
        let udp_port = match discport {
            Some(port) => port.parse::<u16>().map_err(|error| format!("Failed to discport query: {error}"))?,
            None => port,
        };
        let id = PeerId::from_str(url.username).map_err(|_| "Failed to parse id".to_owned())?;
        Ok(Self(NodeRecord { id, addr: SocketAddr::new(address, port), udp_port }))
    }
}

impl<'de> Deserialize<'de> for Enode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(FromStrVisitor(PhantomData))
    }
}

/// A peer as reth's `AnyNode` parses it: an enode URL, an enode with only an id, or an ENR. The
/// address is `None` when the text names none tiger can dial.
#[derive(Debug)]
pub(super) struct AnyNode {
    id: PeerId,
    record: Option<NodeRecord>,
}

impl FromStr for AnyNode {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        if let Some(rest) = text.strip_prefix("enode://") {
            if let Ok(Enode(record)) = Enode::from_str(text) {
                return Ok(Self { id: record.id, record: Some(record) });
            }
            // reth's `TrustedPeer`, whose host may be a domain name: trusted by id here.
            let named = rest.split_once('@').filter(|(_, host)| {
                host.rsplit_once(':').is_some_and(|(name, port)| !name.is_empty() && port.parse::<u16>().is_ok())
            });
            let id = named.map_or(rest, |(id, _)| id);
            return match PeerId::from_str(id) {
                Ok(id) => Ok(Self { id, record: None }),
                Err(_) => Err(format!("invalid public key: {rest}")),
            };
        }
        if text.starts_with("enr:") {
            let enr = Enr::from_text(text).map_err(|error| format!("invalid ENR: {error:?}"))?;
            let record = enr.tcp_socket().map(|addr| NodeRecord {
                id: enr.peer_id(),
                addr,
                udp_port: enr.udp_socket().map_or(addr.port(), |udp| udp.port()),
            });
            return Ok(Self { id: enr.peer_id(), record });
        }
        Err("missing 'enr:' prefix for base64-encoded record".into())
    }
}

impl<'de> Deserialize<'de> for AnyNode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(FromStrVisitor(PhantomData))
    }
}

/// serde_with's `DeserializeFromStr`, which reth's peer types derive: a string parsed with
/// `FromStr`, its error placed where the string ends.
struct FromStrVisitor<T>(PhantomData<T>);

impl<T: FromStr<Err = String>> Visitor<'_> for FromStrVisitor<T> {
    type Value = T;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a string")
    }

    fn visit_str<E: Error>(self, text: &str) -> Result<T, E> {
        T::from_str(text).map_err(E::custom)
    }
}

/// The parts of a `scheme://username@host:port?query` URL reth's parsers read, with the `url`
/// crate's error for a missing scheme, an empty host and a bad port.
struct Url<'a> {
    username: &'a str,
    host: &'a str,
    port: Option<u16>,
    query: &'a str,
}

impl<'a> Url<'a> {
    fn parse(text: &'a str) -> Result<Self, String> {
        let scheme_end = text.find(':').filter(|&end| {
            let scheme = &text[..end];
            scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        });
        let Some(scheme_end) = scheme_end else { return Err("relative URL without a base".into()) };
        let (scheme, rest) = (&text[..scheme_end], &text[scheme_end + 1..]);
        let Some(rest) = rest.strip_prefix("//") else {
            // A cannot-be-a-base URL such as `enr:…` has no host: reth prints the URL.
            let (path, query) = rest.split_once('?').map_or((rest, None), |(path, query)| (path, Some(query)));
            return Err(format!(
                "invalid host: Url {{ scheme: {scheme:?}, cannot_be_a_base: true, username: \"\", password: None, \
                 host: None, port: None, path: {path:?}, query: {query:?}, fragment: None }}"
            ));
        };
        let (authority, query) = rest.split_once('?').unwrap_or((rest, ""));
        let authority = authority.split(['/', '#']).next().unwrap_or_default();
        let (username, host_port) = authority.rsplit_once('@').unwrap_or(("", authority));
        let username = username.split(':').next().unwrap_or_default();
        let (host, port) = match host_port.rfind(':').filter(|&at| !host_port[at..].contains(']')) {
            Some(at) => (&host_port[..at], Some(&host_port[at + 1..])),
            None => (host_port, None),
        };
        if host.is_empty() {
            return Err("empty host".into());
        }
        let port = match port.filter(|port| !port.is_empty()) {
            Some(port) => Some(port.parse::<u16>().map_err(|_| "invalid port number".to_owned())?),
            None => None,
        };
        Ok(Self { username, host, port, query })
    }
}

impl Node {
    /// Answers the `admin_` methods; `None` for others.
    pub(super) fn rpc_admin(&self, method: &str, p: &Value) -> Option<Result<Value, RpcError>> {
        if !matches!(
            method,
            "admin_nodeInfo" | "admin_peers" | "admin_addPeer" | "admin_removePeer" | "admin_addTrustedPeer" | "admin_removeTrustedPeer"
        ) {
            return None;
        }
        let Some(network) = self.sync.get().and_then(|sync| sync.network.as_ref()) else {
            return Some(Err(RpcError::internal("the devp2p network is not running".into())));
        };
        Some(match method {
            "admin_nodeInfo" => Ok(self.node_info(network)),
            "admin_peers" => Ok(Self::peers_json(network)),
            "admin_addPeer" => param::<Enode>(p, 0).map(|Enode(record)| network.add_peer(record)).map(|()| json!(true)),
            "admin_removePeer" => param::<AnyNode>(p, 0).map(|node| network.remove_peer(&node.id)).map(|()| json!(true)),
            "admin_addTrustedPeer" => {
                param::<AnyNode>(p, 0).map(|node| network.add_trusted_peer(node.id, node.record)).map(|()| json!(true))
            }
            _ => param::<AnyNode>(p, 0).map(|node| network.remove_trusted_peer(&node.id)).map(|()| json!(true)),
        })
    }

    /// This node's record: the listen address, loopback when unspecified, as reth's
    /// `local_node_record`.
    fn local_record(network: &Network) -> NodeRecord {
        let config = network.config();
        let mut addr = config.listen_addr.unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
        if addr.ip().is_unspecified() {
            addr.set_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
        }
        let udp_port = config.discovery_addr.map_or(addr.port(), |discovery| discovery.port());
        NodeRecord { id: network.local_id(), addr, udp_port }
    }

    /// reth's `admin_nodeInfo`.
    fn node_info(&self, network: &Network) -> Value {
        let record = Self::local_record(network);
        let enr = network.local_enr().unwrap_or_else(|| {
            let ip = match record.addr.ip() {
                IpAddr::V4(ip) => Some(ip),
                IpAddr::V6(_) => None,
            };
            Enr::build(&network.config().secret_key, 1, ip, record.addr.port(), record.udp_port, None).to_text()
        });
        let (genesis, head) = {
            let chain = self.chain.read().expect("chain lock");
            (chain.genesis.hash, chain.head().hash)
        };
        json!({
            "id": hex::encode(keccak256(record.id)),
            "name": network.config().client_id,
            "enode": record.to_string(),
            "enr": enr,
            "ip": record.addr.ip(),
            "ports": { "discovery": record.udp_port, "listener": record.addr.port() },
            "listenAddr": record.addr,
            "protocols": { "eth": {
                "network": self.spec.chain_id,
                "difficulty": null,
                "genesis": genesis,
                "config": self.debug_chain_config(),
                "head": head,
            } },
        })
    }

    /// reth's `admin_peers`.
    fn peers_json(network: &Network) -> Value {
        let local = Self::local_record(network).addr;
        let peers = network.peers().into_iter().map(|peer| {
            let enode = NodeRecord { id: peer.id, addr: peer.addr, udp_port: peer.addr.port() };
            json!({
                "enode": enode.to_string(),
                "id": hex::encode(keccak256(peer.id)),
                "name": peer.client_id,
                "caps": [format!("eth/{}", peer.eth_version)],
                "network": {
                    "localAddress": local,
                    "remoteAddress": peer.addr,
                    "inbound": peer.inbound,
                    "trusted": peer.trusted,
                    "static": false,
                },
                "protocols": { "eth": { "version": peer.eth_version } },
            })
        });
        Value::Array(peers.collect())
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::{AnyNode, Enode};

    const ID: &str = "6f8a80d14311c39f35f516fa664deaaaa13e85b2f7493f37f6144d86991ec012937307647bd3b9a82abe2974e1407241d54947bbb39763a4cac9f77166ad92a0";

    #[test]
    fn enodes_parse_with_reths_errors() {
        let record = Enode::from_str(&format!("enode://{ID}@127.0.0.1:30303?discport=30301")).unwrap().0;
        assert_eq!((record.addr.to_string(), record.udp_port), ("127.0.0.1:30303".to_owned(), 30301));
        let error = |text: &str| Enode::from_str(text).unwrap_err();
        assert_eq!(error("x"), "Failed to parse url: relative URL without a base");
        assert_eq!(error("enode://abc@1.2.3.4:1"), "Failed to parse id");
        assert_eq!(error(&format!("enode://{ID}")), "Failed to parse url: invalid IPv4 address syntax");
        assert_eq!(error(&format!("enode://{ID}@1.2.3.4")), "Failed to parse url: no port specified");
        assert_eq!(error(&format!("enode://{ID}@1.2.3.4:70000")), "Failed to parse url: invalid port number");
        assert_eq!(error(&format!("enode://{ID}@:1")), "Failed to parse url: empty host");
        assert!(error("enr:-IS4").starts_with("Failed to parse url: invalid host: Url { scheme: \"enr\", cannot_be_a_base: true"));

        assert!(AnyNode::from_str(&format!("enode://{ID}")).unwrap().record.is_none());
        assert_eq!(AnyNode::from_str("enode://abc@1.2.3.4:1").unwrap_err(), "invalid public key: abc@1.2.3.4:1");
        assert_eq!(AnyNode::from_str("x").unwrap_err(), "missing 'enr:' prefix for base64-encoded record");
    }
}
