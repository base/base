//! The gossipsub RPC protobuf (`gossipsub.pb.RPC`, libp2p-gossipsub 0.49), decoded the way
//! rust-libp2p's `GossipsubCodec` does under base-consensus's `ValidationMode::None`: the
//! `from`, `seqno`, `signature` and `key` fields are not checked, missing strings read as
//! empty, and PX peer ids that do not parse are dropped.

use super::{
    Libp2pPeerId,
    protobuf::{ProtoError, Reader, put_bytes, put_uint, put_varint, varint_len},
};

/// A message id as gossipsub carries it (any length on the wire; base-consensus's are 20).
pub(super) type Mid = Vec<u8>;

/// A published message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RawMessage {
    pub(super) data: Vec<u8>,
    pub(super) topic: String,
    /// Kept when forwarding, as rust-libp2p keeps them; `from` and `seqno` are dropped in
    /// `ValidationMode::None`.
    pub(super) signature: Option<Vec<u8>>,
    pub(super) key: Option<Vec<u8>>,
}

impl RawMessage {
    fn put(&self, out: &mut Vec<u8>) {
        put_bytes(out, 2, &self.data);
        put_bytes(out, 4, self.topic.as_bytes());
        if let Some(signature) = &self.signature {
            put_bytes(out, 5, signature);
        }
        if let Some(key) = &self.key {
            put_bytes(out, 6, key);
        }
    }

    /// The encoded size of the message (rust-libp2p's `raw_protobuf_len`).
    pub(super) fn protobuf_len(&self) -> usize {
        let field = |len: usize| 1 + varint_len(len as u64) + len;
        field(self.data.len())
            + field(self.topic.len())
            + self.signature.as_ref().map_or(0, |s| field(s.len()))
            + self.key.as_ref().map_or(0, |k| field(k.len()))
    }
}

/// A received or sent RPC.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Rpc {
    /// (subscribe, topic).
    pub(super) subscriptions: Vec<(bool, String)>,
    pub(super) messages: Vec<RawMessage>,
    pub(super) control: Vec<Control>,
}

/// One control action, in the order rust-libp2p handles them: IHAVEs, IWANTs, GRAFTs, PRUNEs,
/// IDONTWANTs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Control {
    IHave(String, Vec<Mid>),
    IWant(Vec<Mid>),
    Graft(String),
    /// Topic, PX peers, backoff in seconds.
    Prune(String, Vec<Libp2pPeerId>, Option<u64>),
    IDontWant(Vec<Mid>),
}

fn read_message(r: &mut Reader<'_>) -> Result<RawMessage, ProtoError> {
    let mut message = RawMessage::default();
    while !r.is_eof() {
        match r.tag()? {
            10 | 26 => drop(r.bytes()?), // from, seqno
            18 => message.data = r.bytes()?.to_vec(),
            34 => message.topic = r.string()?.to_string(),
            42 => message.signature = Some(r.bytes()?.to_vec()),
            50 => message.key = Some(r.bytes()?.to_vec()),
            tag => r.skip(tag)?,
        }
    }
    Ok(message)
}

fn read_ids(r: &mut Reader<'_>, field_tag: u32) -> Result<Vec<Mid>, ProtoError> {
    let mut ids = Vec::new();
    while !r.is_eof() {
        match r.tag()? {
            tag if tag == field_tag => ids.push(r.bytes()?.to_vec()),
            tag => r.skip(tag)?,
        }
    }
    Ok(ids)
}

fn read_control(r: &mut Reader<'_>, rpc: &mut Rpc) -> Result<(), ProtoError> {
    let (mut ihave, mut iwant, mut graft, mut prune, mut idontwant) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    while !r.is_eof() {
        match r.tag()? {
            10 => ihave.push(r.message(|r| {
                let (mut topic, mut ids) = (String::new(), Vec::new());
                while !r.is_eof() {
                    match r.tag()? {
                        10 => topic = r.string()?.to_string(),
                        18 => ids.push(r.bytes()?.to_vec()),
                        tag => r.skip(tag)?,
                    }
                }
                Ok(Control::IHave(topic, ids))
            })?),
            18 => iwant.push(Control::IWant(r.message(|r| read_ids(r, 10))?)),
            26 => graft.push(r.message(|r| {
                let mut topic = String::new();
                while !r.is_eof() {
                    match r.tag()? {
                        10 => topic = r.string()?.to_string(),
                        tag => r.skip(tag)?,
                    }
                }
                Ok(Control::Graft(topic))
            })?),
            34 => prune.push(r.message(|r| {
                let (mut topic, mut peers, mut backoff) = (String::new(), Vec::new(), None);
                while !r.is_eof() {
                    match r.tag()? {
                        10 => topic = r.string()?.to_string(),
                        18 => {
                            let id = r.message(|r| {
                                let mut id = None;
                                while !r.is_eof() {
                                    match r.tag()? {
                                        10 => id = Some(r.bytes()?.to_vec()),
                                        18 => drop(r.bytes()?),
                                        tag => r.skip(tag)?,
                                    }
                                }
                                Ok(id)
                            })?;
                            peers.extend(id.and_then(|id| Libp2pPeerId::from_bytes(&id)));
                        }
                        24 => backoff = Some(r.varint64()?),
                        tag => r.skip(tag)?,
                    }
                }
                Ok(Control::Prune(topic, peers, backoff))
            })?),
            42 => idontwant.push(Control::IDontWant(r.message(|r| read_ids(r, 10))?)),
            tag => r.skip(tag)?,
        }
    }
    for actions in [ihave, iwant, graft, prune, idontwant] {
        rpc.control.extend(actions);
    }
    Ok(())
}

impl Rpc {
    /// Decodes one RPC body (without its length prefix).
    pub(super) fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut r = Reader::new(bytes);
        let mut rpc = Self::default();
        let mut control_seen = false;
        while !r.is_eof() {
            match r.tag()? {
                10 => rpc.subscriptions.push(r.message(|r| {
                    let (mut subscribe, mut topic) = (None, String::new());
                    while !r.is_eof() {
                        match r.tag()? {
                            8 => subscribe = Some(r.bool()?),
                            18 => topic = r.string()?.to_string(),
                            tag => r.skip(tag)?,
                        }
                    }
                    Ok((subscribe == Some(true), topic))
                })?),
                18 => rpc.messages.push(r.message(read_message)?),
                26 => {
                    // `optional ControlMessage control = 3`: a repeated field replaces the
                    // earlier value in quick-protobuf.
                    if control_seen {
                        rpc.control.clear();
                    }
                    control_seen = true;
                    let mut control = Self::default();
                    r.message(|r| read_control(r, &mut control))?;
                    rpc.control = control.control;
                }
                tag => r.skip(tag)?,
            }
        }
        Ok(rpc)
    }

    /// Encodes the RPC with its varint length prefix.
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for (subscribe, topic) in &self.subscriptions {
            let mut sub = Vec::new();
            put_uint(&mut sub, 1, *subscribe as u64);
            put_bytes(&mut sub, 2, topic.as_bytes());
            put_bytes(&mut body, 1, &sub);
        }
        for message in &self.messages {
            let mut m = Vec::with_capacity(message.protobuf_len());
            message.put(&mut m);
            put_bytes(&mut body, 2, &m);
        }
        if !self.control.is_empty() {
            let mut control = Vec::new();
            for action in &self.control {
                let mut a = Vec::new();
                let field = match action {
                    Control::IHave(topic, ids) => {
                        put_bytes(&mut a, 1, topic.as_bytes());
                        ids.iter().for_each(|id| put_bytes(&mut a, 2, id));
                        1
                    }
                    Control::IWant(ids) => {
                        ids.iter().for_each(|id| put_bytes(&mut a, 1, id));
                        2
                    }
                    Control::Graft(topic) => {
                        put_bytes(&mut a, 1, topic.as_bytes());
                        3
                    }
                    Control::Prune(topic, peers, backoff) => {
                        put_bytes(&mut a, 1, topic.as_bytes());
                        for peer in peers {
                            let mut info = Vec::new();
                            put_bytes(&mut info, 1, peer.as_bytes());
                            put_bytes(&mut a, 2, &info);
                        }
                        if let Some(backoff) = backoff {
                            put_uint(&mut a, 3, *backoff);
                        }
                        4
                    }
                    Control::IDontWant(ids) => {
                        ids.iter().for_each(|id| put_bytes(&mut a, 1, id));
                        5
                    }
                };
                put_bytes(&mut control, field, &a);
            }
            put_bytes(&mut body, 3, &control);
        }
        let mut out = Vec::with_capacity(body.len() + 5);
        put_varint(&mut out, body.len() as u64);
        out.extend_from_slice(&body);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libp2p::protobuf::split_frame;

    #[test]
    fn round_trips_and_orders_control() {
        let rpc = Rpc {
            subscriptions: vec![(true, "/optimism/8453/3/blocks".into()), (false, "t".into())],
            messages: vec![RawMessage {
                data: vec![1, 2, 3],
                topic: "t".into(),
                signature: None,
                key: Some(vec![9]),
            }],
            control: vec![
                Control::IHave("t".into(), vec![vec![1; 20]]),
                Control::IWant(vec![vec![2; 20]]),
                Control::Graft("t".into()),
                Control::Prune("t".into(), vec![], Some(60)),
                Control::IDontWant(vec![vec![3; 20]]),
            ],
        };
        let encoded = rpc.encode();
        let (used, len) = split_frame(&encoded, 1 << 20).unwrap().unwrap();
        assert_eq!(Rpc::decode(&encoded[used..used + len]).unwrap(), rpc);
        assert_eq!(rpc.messages[0].protobuf_len(), {
            let mut m = Vec::new();
            rpc.messages[0].put(&mut m);
            m.len()
        });
        // `from` and `seqno` are read and dropped; a bad UTF-8 topic fails the whole RPC.
        let mut m = Vec::new();
        put_bytes(&mut m, 1, b"peer");
        put_bytes(&mut m, 3, &[0; 8]);
        put_bytes(&mut m, 4, b"t");
        let mut body = Vec::new();
        put_bytes(&mut body, 2, &m);
        assert_eq!(Rpc::decode(&body).unwrap().messages[0].topic, "t");
        let mut bad = Vec::new();
        put_bytes(&mut bad, 4, &[0xff]);
        let mut body = Vec::new();
        put_bytes(&mut body, 2, &bad);
        assert_eq!(Rpc::decode(&body), Err(ProtoError::Utf8));
    }
}
