//! libp2p's noise handshake (`/noise`): `Noise_XX_25519_ChaChaPoly_SHA256` with an empty
//! prologue, each side's identity key and its signature over the static DH key carried in the
//! handshake payload (libp2p-noise 0.46), and the 2-byte length framing for handshake and
//! transport messages.

use std::io::{self, Read, Write};

use ring::{
    aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey},
    digest, hmac,
};

use super::{
    identity::{Keypair, RemoteKey},
    protobuf::{Reader, put_bytes},
    x25519,
};

/// The protocol name, exactly 32 bytes, so it is the initial handshake hash.
const PROTOCOL_NAME: &[u8; 32] = b"Noise_XX_25519_ChaChaPoly_SHA256";
/// The prefix of what an identity key signs: this, then the static DH public key.
const STATIC_KEY_DOMAIN: &[u8] = b"noise-libp2p-static-key:";
/// The longest noise message.
pub(super) const MAX_NOISE_MESSAGE: usize = 65535;
const TAG_LEN: usize = 16;
/// The most plaintext one transport message carries.
pub(super) const MAX_PLAINTEXT: usize = MAX_NOISE_MESSAGE - TAG_LEN;

/// A ChaCha20-Poly1305 key with its nonce counter.
#[derive(Debug)]
pub(super) struct CipherState {
    key: LessSafeKey,
    nonce: u64,
}

impl CipherState {
    fn new(key: &[u8; 32]) -> Self {
        Self {
            key: LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).expect("32-byte key")),
            nonce: 0,
        }
    }

    fn next_nonce(&mut self) -> Nonce {
        let mut bytes = [0u8; 12];
        bytes[4..].copy_from_slice(&self.nonce.to_le_bytes());
        self.nonce += 1;
        Nonce::assume_unique_for_key(bytes)
    }

    /// Encrypts `buf` in place with associated data `ad`, appending the tag.
    pub(super) fn encrypt(&mut self, ad: &[u8], buf: &mut Vec<u8>) {
        let nonce = self.next_nonce();
        self.key.seal_in_place_append_tag(nonce, Aad::from(ad), buf).expect("message fits");
    }

    /// Decrypts `buf` in place, leaving the plaintext.
    pub(super) fn decrypt(&mut self, ad: &[u8], buf: &mut Vec<u8>) -> Result<(), NoiseError> {
        let nonce = self.next_nonce();
        let len = self
            .key
            .open_in_place(nonce, Aad::from(ad), buf)
            .map_err(|_| NoiseError::Decrypt)?
            .len();
        buf.truncate(len);
        Ok(())
    }
}

/// Why a handshake or a transport message failed.
#[derive(Debug)]
pub(super) enum NoiseError {
    /// The socket failed.
    Io(io::Error),
    /// A message is too short or too long.
    Length,
    /// Authentication failed.
    Decrypt,
    /// The payload is malformed, carries a bad identity key, or a bad signature.
    Payload(&'static str),
}

impl std::fmt::Display for NoiseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "noise: {e}"),
            Self::Length => f.write_str("noise: bad message length"),
            Self::Decrypt => f.write_str("noise: decryption failed"),
            Self::Payload(why) => write!(f, "noise: {why}"),
        }
    }
}

impl From<io::Error> for NoiseError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn hkdf2(ck: &[u8; 32], ikm: &[u8]) -> ([u8; 32], [u8; 32]) {
    let temp = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, ck), ikm);
    let temp = hmac::Key::new(hmac::HMAC_SHA256, temp.as_ref());
    let out1: [u8; 32] = hmac::sign(&temp, &[1]).as_ref().try_into().unwrap();
    let mut ctx = hmac::Context::with_key(&temp);
    ctx.update(&out1);
    ctx.update(&[2]);
    let out2: [u8; 32] = ctx.sign().as_ref().try_into().unwrap();
    (out1, out2)
}

/// The symmetric state of a handshake (Noise spec section 5.2).
struct SymmetricState {
    ck: [u8; 32],
    h: [u8; 32],
    cipher: Option<CipherState>,
}

impl SymmetricState {
    fn new() -> Self {
        let mut state = Self { ck: *PROTOCOL_NAME, h: *PROTOCOL_NAME, cipher: None };
        state.mix_hash(&[]); // the empty prologue
        state
    }

    fn mix_hash(&mut self, data: &[u8]) {
        let mut ctx = digest::Context::new(&digest::SHA256);
        ctx.update(&self.h);
        ctx.update(data);
        self.h = ctx.finish().as_ref().try_into().unwrap();
    }

    fn mix_key(&mut self, ikm: &[u8; 32]) {
        let (ck, k) = hkdf2(&self.ck, ikm);
        self.ck = ck;
        self.cipher = Some(CipherState::new(&k));
    }

    fn encrypt_and_hash(&mut self, plaintext: &[u8], out: &mut Vec<u8>) {
        let mut buf = plaintext.to_vec();
        if let Some(cipher) = &mut self.cipher {
            cipher.encrypt(&self.h, &mut buf);
        }
        self.mix_hash(&buf);
        out.extend_from_slice(&buf);
    }

    fn decrypt_and_hash(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, NoiseError> {
        let mut buf = ciphertext.to_vec();
        if let Some(cipher) = &mut self.cipher {
            cipher.decrypt(&self.h, &mut buf)?;
        }
        self.mix_hash(ciphertext);
        Ok(buf)
    }

    fn split(&self) -> (CipherState, CipherState) {
        let (k1, k2) = hkdf2(&self.ck, &[]);
        (CipherState::new(&k1), CipherState::new(&k2))
    }
}

/// An XX handshake in progress. Sans-IO: callers move messages; keys are passed in.
pub(super) struct Handshake {
    initiator: bool,
    state: SymmetricState,
    s: [u8; 32],
    s_pub: [u8; 32],
    e: [u8; 32],
    re: [u8; 32],
    rs: [u8; 32],
}

impl std::fmt::Debug for Handshake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handshake").field("initiator", &self.initiator).finish()
    }
}

impl Handshake {
    pub(super) fn new(
        initiator: bool,
        static_secret: [u8; 32],
        ephemeral_secret: [u8; 32],
    ) -> Self {
        Self {
            initiator,
            state: SymmetricState::new(),
            s_pub: x25519::public_key(&static_secret),
            s: static_secret,
            e: ephemeral_secret,
            re: [0; 32],
            rs: [0; 32],
        }
    }

    fn dh(&mut self, secret: [u8; 32], public: [u8; 32]) {
        let shared = x25519::x25519(&secret, &public);
        self.state.mix_key(&shared);
    }

    /// Message 1, `-> e`.
    pub(super) fn write_first(&mut self, payload: &[u8]) -> Vec<u8> {
        debug_assert!(self.initiator);
        let e_pub = x25519::public_key(&self.e);
        self.state.mix_hash(&e_pub);
        let mut out = e_pub.to_vec();
        self.state.encrypt_and_hash(payload, &mut out);
        out
    }

    /// Reads message 1 and returns its payload.
    pub(super) fn read_first(&mut self, msg: &[u8]) -> Result<Vec<u8>, NoiseError> {
        let re: [u8; 32] = msg.get(..32).ok_or(NoiseError::Length)?.try_into().unwrap();
        self.re = re;
        self.state.mix_hash(&re);
        self.state.decrypt_and_hash(&msg[32..])
    }

    /// Message 2, `<- e, ee, s, es`.
    pub(super) fn write_second(&mut self, payload: &[u8]) -> Vec<u8> {
        debug_assert!(!self.initiator);
        let e_pub = x25519::public_key(&self.e);
        self.state.mix_hash(&e_pub);
        let mut out = e_pub.to_vec();
        self.dh(self.e, self.re);
        let s_pub = self.s_pub;
        self.state.encrypt_and_hash(&s_pub, &mut out);
        self.dh(self.s, self.re);
        self.state.encrypt_and_hash(payload, &mut out);
        out
    }

    /// Reads message 2 and returns its payload.
    pub(super) fn read_second(&mut self, msg: &[u8]) -> Result<Vec<u8>, NoiseError> {
        if msg.len() < 32 + 32 + TAG_LEN {
            return Err(NoiseError::Length);
        }
        self.re = msg[..32].try_into().unwrap();
        self.state.mix_hash(&self.re.clone());
        self.dh(self.e, self.re);
        self.rs = self.state.decrypt_and_hash(&msg[32..32 + 32 + TAG_LEN])?.try_into().unwrap();
        self.dh(self.e, self.rs);
        self.state.decrypt_and_hash(&msg[32 + 32 + TAG_LEN..])
    }

    /// Message 3, `-> s, se`.
    pub(super) fn write_third(&mut self, payload: &[u8]) -> Vec<u8> {
        debug_assert!(self.initiator);
        let mut out = Vec::new();
        let s_pub = self.s_pub;
        self.state.encrypt_and_hash(&s_pub, &mut out);
        self.dh(self.s, self.re);
        self.state.encrypt_and_hash(payload, &mut out);
        out
    }

    /// Reads message 3 and returns its payload.
    pub(super) fn read_third(&mut self, msg: &[u8]) -> Result<Vec<u8>, NoiseError> {
        if msg.len() < 32 + TAG_LEN {
            return Err(NoiseError::Length);
        }
        self.rs = self.state.decrypt_and_hash(&msg[..32 + TAG_LEN])?.try_into().unwrap();
        self.dh(self.e, self.rs);
        self.state.decrypt_and_hash(&msg[32 + TAG_LEN..])
    }

    /// The transport ciphers (send, receive) and the remote static DH key.
    pub(super) fn finish(self) -> (CipherState, CipherState, [u8; 32]) {
        let (k1, k2) = self.state.split();
        if self.initiator { (k1, k2, self.rs) } else { (k2, k1, self.rs) }
    }

    pub(super) fn static_public(&self) -> [u8; 32] {
        self.s_pub
    }
}

/// libp2p-noise's `NoiseHandshakePayload`, as far as tiger needs it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Payload {
    identity_key: Vec<u8>,
    identity_sig: Vec<u8>,
    has_extensions: bool,
}

impl Payload {
    fn decode(bytes: &[u8]) -> Result<Self, NoiseError> {
        let bad = |_| NoiseError::Payload("malformed handshake payload");
        let mut r = Reader::new(bytes);
        let mut payload = Self::default();
        while !r.is_eof() {
            let tag = r.tag().map_err(bad)?;
            match tag {
                10 => payload.identity_key = r.bytes().map_err(bad)?.to_vec(),
                18 => payload.identity_sig = r.bytes().map_err(bad)?.to_vec(),
                34 => {
                    // NoiseExtensions { repeated bytes webtransport_certhashes = 1; repeated
                    // string stream_muxers = 2 }: read for its errors, then ignored.
                    r.message(|r| {
                        while !r.is_eof() {
                            match r.tag()? {
                                10 => drop(r.bytes()?),
                                18 => drop(r.string()?),
                                tag => r.skip(tag)?,
                            }
                        }
                        Ok(())
                    })
                    .map_err(bad)?;
                    payload.has_extensions = true;
                }
                _ => r.skip(tag).map_err(bad)?,
            }
        }
        Ok(payload)
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.identity_key.is_empty() {
            put_bytes(&mut out, 1, &self.identity_key);
        }
        if !self.identity_sig.is_empty() {
            put_bytes(&mut out, 2, &self.identity_sig);
        }
        out
    }

    /// Whether the decoded message would encode to nothing (libp2p-noise's `recv_empty`).
    fn is_empty(&self) -> bool {
        self.identity_key.is_empty() && self.identity_sig.is_empty() && !self.has_extensions
    }
}

/// An established noise session.
#[derive(Debug)]
pub(super) struct Session {
    pub(super) send: CipherState,
    pub(super) recv: CipherState,
    pub(super) remote: RemoteKey,
}

fn identity_payload(keypair: &Keypair, static_public: &[u8; 32]) -> Vec<u8> {
    let mut signed = STATIC_KEY_DOMAIN.to_vec();
    signed.extend_from_slice(static_public);
    Payload {
        identity_key: keypair.public.encode_protobuf(),
        identity_sig: keypair.sign(&signed),
        has_extensions: false,
    }
    .encode()
}

/// The remote's identity key, checked against its signature over `remote_static`.
fn check_identity(payload: &[u8], remote_static: &[u8; 32]) -> Result<RemoteKey, NoiseError> {
    let payload = Payload::decode(payload)?;
    let key = RemoteKey::decode_protobuf(&payload.identity_key).map_err(NoiseError::Payload)?;
    let mut signed = STATIC_KEY_DOMAIN.to_vec();
    signed.extend_from_slice(remote_static);
    if payload.identity_sig.is_empty() || !key.verify(&signed, &payload.identity_sig) {
        return Err(NoiseError::Payload("bad identity signature"));
    }
    Ok(key)
}

/// Writes one length-prefixed noise message.
pub(super) fn write_message(stream: &mut impl Write, msg: &[u8]) -> io::Result<()> {
    debug_assert!(msg.len() <= MAX_NOISE_MESSAGE);
    let mut framed = Vec::with_capacity(2 + msg.len());
    framed.extend_from_slice(&(msg.len() as u16).to_be_bytes());
    framed.extend_from_slice(msg);
    stream.write_all(&framed)
}

/// Reads one length-prefixed noise message.
pub(super) fn read_message(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 2];
    stream.read_exact(&mut len)?;
    let mut msg = vec![0u8; u16::from_be_bytes(len) as usize];
    stream.read_exact(&mut msg)?;
    Ok(msg)
}

fn random_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).expect("OS randomness");
    key
}

/// Runs the handshake over `stream` (after multistream chose `/noise`). A fresh static DH key
/// is made per connection: libp2p binds it to the identity by signature only.
pub(super) fn handshake<S: Read + Write>(
    stream: &mut S,
    keypair: &Keypair,
    initiator: bool,
) -> Result<Session, NoiseError> {
    let mut hs = Handshake::new(initiator, random_key(), random_key());
    let own_payload = identity_payload(keypair, &hs.static_public());
    let remote_payload = if initiator {
        write_message(stream, &hs.write_first(&[]))?;
        let payload = hs.read_second(&read_message(stream)?)?;
        write_message(stream, &hs.write_third(&own_payload))?;
        payload
    } else {
        let first = hs.read_first(&read_message(stream)?)?;
        if !Payload::decode(&first)?.is_empty() {
            return Err(NoiseError::Payload("expected empty payload"));
        }
        write_message(stream, &hs.write_second(&own_payload))?;
        hs.read_third(&read_message(stream)?)?
    };
    let (send, recv, remote_static) = hs.finish();
    let remote = check_identity(&remote_payload, &remote_static)?;
    Ok(Session { send, recv, remote })
}

#[cfg(test)]
mod tests {
    use std::{net::TcpListener, thread};

    use secp256k1::SecretKey;

    use super::*;

    #[test]
    fn xx_matches_the_cacophony_vector() {
        // cacophony's `Noise_XX_25519_ChaChaPoly_SHA256` vector (snow 0.9.6's
        // tests/vectors/cacophony.txt), whose prologue is "John Galt".
        let hex = |s: &str| -> Vec<u8> {
            (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
        };
        let key = |s: &str| -> [u8; 32] { hex(s).try_into().unwrap() };
        let mut i = Handshake::new(
            true,
            key("e61ef9919cde45dd5f82166404bd08e38bceb5dfdfded0a34c8df7ed542214d1"),
            key("893e28b9dc6ca8d611ab664754b8ceb7bac5117349a4439a6b0569da977c464a"),
        );
        let mut r = Handshake::new(
            false,
            key("4a3acbfdb163dec651dfa3194dece676d437029c62a408b4c5ea9114246e4893"),
            key("bbdb4cdbd309f1a1f2e1456967fe288cadd6f712d65dc7b7793d5e63da6b375b"),
        );
        // Replace the empty prologue with the vector's.
        for hs in [&mut i, &mut r] {
            hs.state = SymmetricState { ck: *PROTOCOL_NAME, h: *PROTOCOL_NAME, cipher: None };
            hs.state.mix_hash(b"John Galt");
        }
        let m1 = i.write_first(&hex("4c756477696720766f6e204d69736573"));
        assert_eq!(
            m1,
            hex(
                "ca35def5ae56cec33dc2036731ab14896bc4c75dbb07a61f879f8e3afa4c79444c756477696720766f6e204d69736573"
            )
        );
        assert_eq!(r.read_first(&m1).unwrap(), hex("4c756477696720766f6e204d69736573"));
        let m2 = r.write_second(&hex("4d757272617920526f746862617264"));
        assert_eq!(
            m2,
            hex(
                "95ebc60d2b1fa672c1f46a8aa265ef51bfe38e7ccb39ec5be34069f14480884381cbad1f276e038c48378ffce2b65285e08d6b68aaa3629a5a8639392490e5b9bd5269c2f1e4f488ed8831161f19b7815528f8982ffe09be9b5c412f8a0db50f8814c7194e83f23dbd8d162c9326ad"
            )
        );
        assert_eq!(i.read_second(&m2).unwrap(), hex("4d757272617920526f746862617264"));
        let m3 = i.write_third(&hex("462e20412e20486179656b"));
        assert_eq!(
            m3,
            hex(
                "c7195ffacac1307ff99046f219750fc47693e23c3cb08b89c2af808b444850a80ae475b9df0f169ae80a89be0865b57f58c9fea0d4ec82a286427402f113e4b6ae769a1d95941d49b25030"
            )
        );
        assert_eq!(r.read_third(&m3).unwrap(), hex("462e20412e20486179656b"));
        // The first transport message goes from the responder to the initiator.
        let (mut r_send, _, _) = r.finish();
        let (_, mut i_recv, _) = i.finish();
        let mut m4 = hex("4361726c204d656e676572");
        r_send.encrypt(&[], &mut m4);
        assert_eq!(m4, hex("96763ed773f8e47bb3712f0e29b3060ffc956ffc146cee53d5e1df"));
        i_recv.decrypt(&[], &mut m4).unwrap();
        assert_eq!(m4, hex("4361726c204d656e676572"));
    }

    #[test]
    fn libp2p_handshake_authenticates_both_sides() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_key = Keypair::new(SecretKey::from_byte_array([2; 32]).unwrap());
        let client_key = Keypair::new(SecretKey::from_byte_array([3; 32]).unwrap());
        let server_public = server_key.public.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut session = handshake(&mut stream, &server_key, false).unwrap();
            let mut msg = read_message(&mut stream).unwrap();
            session.recv.decrypt(&[], &mut msg).unwrap();
            (session.remote, msg)
        });
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        let mut session = handshake(&mut stream, &client_key, true).unwrap();
        assert_eq!(session.remote, server_public);
        let mut msg = b"hello".to_vec();
        session.send.encrypt(&[], &mut msg);
        write_message(&mut stream, &msg).unwrap();
        let (remote, plaintext) = server.join().unwrap();
        assert_eq!(remote, client_key.public);
        assert_eq!(plaintext, b"hello");
    }
}
