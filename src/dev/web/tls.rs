//! A minimal TLS 1.3 server (RFC 8446), enough for the guest's HTTPS clients: one cipher suite
//! (TLS_AES_128_GCM_SHA256), X25519 or P-256 key shares, an ECDSA P-256 certificate minted for
//! the name the client asked for (SNI). Every current OpenSSL, Node, Python, Go, Rust and Java
//! client offers that. Sessions resume with the tickets it issues (psk_dhe_ke: a fresh key
//! exchange every time, so forward secrecy holds); no 0-RTT, no client certificates. A client
//! that supports X25519 or P-256 but sent a key share for neither (rustls leads with P-384) is
//! asked for one with a HelloRetryRequest.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use hmac::{Hmac, Mac};
use p256::ecdsa::signature::Signer;
use sha2::{Digest, Sha256};

use super::cert::TlsKeys;
use super::{host_name, Rng};

const CCS: u8 = 20;
const ALERT: u8 = 21;
const HANDSHAKE: u8 = 22;
const APPDATA: u8 = 23;
const CLIENT_HELLO: u8 = 1;
const SERVER_HELLO: u8 = 2;
const ENCRYPTED_EXTENSIONS: u8 = 8;
const CERTIFICATE: u8 = 11;
const CERTIFICATE_VERIFY: u8 = 15;
const NEW_SESSION_TICKET: u8 = 4;
const FINISHED: u8 = 20;
const TLS13: u16 = 0x0304;
const AES_128_GCM_SHA256: u16 = 0x1301;
const ECDSA_P256_SHA256: u16 = 0x0403;
/// The handshake type that stands for the first ClientHello in the transcript after a retry
const MESSAGE_HASH: u8 = 254;
/// The ServerHello random that makes it a HelloRetryRequest (RFC 8446, 4.1.3)
const RETRY_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];
const X25519: u16 = 0x001d;
const SECP256R1: u16 = 0x0017;
const MAX_RECORD: usize = 16384;
/// The longest ClientHello buffered (real ones are a few kilobytes, post-quantum shares included)
const MAX_CLIENT_HELLO: usize = 1 << 16;
/// What a ClientHello after a HelloRetryRequest may change: padding, pre_shared_key,
/// early_data, cookie and key_share (RFC 8446, 4.1.2)
const MAY_CHANGE: [u16; 5] = [21, 41, 42, 44, 51];
/// How long a session ticket can be used (seconds)
const TICKET_LIFETIME: u32 = 86400;
/// Sealed tickets say what they are (and which version of this layout)
const TICKET_AAD: &[u8] = b"armless ticket 1";

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn hmac(key: &[u8], data: &[&[u8]]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).unwrap();
    for d in data {
        m.update(d);
    }
    m.finalize().into_bytes().into()
}

/// HKDF-Expand-Label; every output here fits in one SHA-256 block.
fn expand_label(secret: &[u8], label: &str, context: &[u8], length: usize) -> Vec<u8> {
    let full = format!("tls13 {label}");
    let mut info = vec![(length >> 8) as u8, length as u8, full.len() as u8];
    info.extend_from_slice(full.as_bytes());
    info.push(context.len() as u8);
    info.extend_from_slice(context);
    info.push(1);
    hmac(secret, &[&info])[..length].to_vec()
}

fn derive_secret(secret: &[u8], label: &str, transcript: &[u8]) -> Vec<u8> {
    expand_label(secret, label, &sha256(&[transcript]), 32)
}

struct Keys {
    aead: Aes128Gcm,
    iv: [u8; 12],
    seq: u64,
}

impl Keys {
    fn new(secret: &[u8]) -> Keys {
        let key = expand_label(secret, "key", &[], 16);
        let iv: [u8; 12] = expand_label(secret, "iv", &[], 12).try_into().unwrap();
        Keys {
            aead: Aes128Gcm::new_from_slice(&key).unwrap(),
            iv,
            seq: 0,
        }
    }

    fn nonce(&mut self) -> [u8; 12] {
        let mut n = self.iv;
        for (i, b) in self.seq.to_be_bytes().iter().enumerate() {
            n[4 + i] ^= b;
        }
        self.seq += 1;
        n
    }
}

fn handshake_msg(ty: u8, body: &[u8]) -> Vec<u8> {
    let n = body.len();
    let mut v = vec![ty, (n >> 16) as u8, (n >> 8) as u8, n as u8];
    v.extend_from_slice(body);
    v
}

fn be16(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(o)?, *b.get(o + 1)?]))
}

struct Hello {
    session_id: Vec<u8>,
    suites: Vec<u16>,
    versions: Vec<u16>,
    /// supported_groups: what the client can do a key exchange with
    groups: Vec<u16>,
    shares: Vec<(u16, Vec<u8>)>,
    host: Option<String>,
    /// psk_key_exchange_modes offers psk_dhe_ke
    psk_dhe: bool,
    psk: Option<Psk>,
}

/// The pre_shared_key extension.
struct Psk {
    /// (ticket, obfuscated_ticket_age)
    identities: Vec<(Vec<u8>, u32)>,
    binders: Vec<Vec<u8>>,
    /// Where the binders start in the ClientHello body: the binders are computed over what
    /// comes before
    binders_at: usize,
}

fn parse_psk(data: &[u8], at: usize) -> Option<Psk> {
    let n = be16(data, 0)? as usize;
    let list = data.get(2..2 + n)?;
    let mut identities = Vec::new();
    let mut q = 0;
    while q < list.len() {
        let len = be16(list, q)? as usize;
        let id = list.get(q + 2..q + 2 + len)?.to_vec();
        let age = u32::from_be_bytes(list.get(q + 2 + len..q + 6 + len)?.try_into().ok()?);
        identities.push((id, age));
        q += 6 + len;
    }
    let rest = data.get(2 + n..)?;
    let bn = be16(rest, 0)? as usize;
    let blist = rest.get(2..2 + bn)?;
    if rest.len() != 2 + bn {
        return None;
    }
    let mut binders = Vec::new();
    let mut q = 0;
    while q < blist.len() {
        let len = *blist.get(q)? as usize;
        binders.push(blist.get(q + 1..q + 1 + len)?.to_vec());
        q += 1 + len;
    }
    (!identities.is_empty() && identities.len() == binders.len()).then_some(Psk {
        identities,
        binders,
        binders_at: at + 2 + n,
    })
}

fn parse_client_hello(b: &[u8]) -> Option<Hello> {
    let mut p = 34; // legacy_version, random
    let sid_len = *b.get(p)? as usize;
    let session_id = b.get(p + 1..p + 1 + sid_len)?.to_vec();
    p += 1 + sid_len;
    let n = be16(b, p)? as usize;
    let suites = (0..n / 2).filter_map(|i| be16(b, p + 2 + 2 * i)).collect();
    p += 2 + n;
    p += 1 + *b.get(p)? as usize; // compression methods
    let end = p + 2 + be16(b, p)? as usize;
    p += 2;
    let mut h = Hello {
        session_id,
        suites,
        versions: Vec::new(),
        groups: Vec::new(),
        shares: Vec::new(),
        host: None,
        psk_dhe: false,
        psk: None,
    };
    while p + 4 <= end.min(b.len()) {
        let ty = be16(b, p)?;
        let len = be16(b, p + 2)? as usize;
        let data = b.get(p + 4..p + 4 + len)?;
        let data_at = p + 4;
        p += 4 + len;
        match ty {
            // server_name: list, type 0 (host_name)
            0 if data.len() > 5 && data[2] == 0 => {
                let n = be16(data, 3)? as usize;
                let name = String::from_utf8_lossy(data.get(5..5 + n)?).to_ascii_lowercase();
                h.host = Some(name).filter(|n| host_name(n));
            },
            10 => {
                let n = be16(data, 0)? as usize;
                h.groups = (0..n / 2).filter_map(|i| be16(data, 2 + 2 * i)).collect();
            },
            // pre_shared_key: only as the last extension; one that doesn't parse is ignored
            41 if p == end && end == b.len() => h.psk = parse_psk(data, data_at),
            45 => {
                let n = *data.first()? as usize;
                h.psk_dhe = data.get(1..1 + n)?.contains(&1);
            },
            43 => {
                let n = *data.first()? as usize;
                h.versions = (0..n / 2).filter_map(|i| be16(data, 1 + 2 * i)).collect();
            },
            51 => {
                let total = be16(data, 0)? as usize;
                let mut q = 2;
                while q + 4 <= (2 + total).min(data.len()) {
                    let group = be16(data, q)?;
                    let n = be16(data, q + 2)? as usize;
                    h.shares.push((group, data.get(q + 4..q + 4 + n)?.to_vec()));
                    q += 4 + n;
                }
            },
            _ => {},
        }
    }
    Some(h)
}

/// A digest of what a ClientHello body (one that parses) must say again after a
/// HelloRetryRequest: everything before the extensions, and the extensions but `MAY_CHANGE`, in
/// any order.
fn unchanging(b: &[u8]) -> Option<[u8; 32]> {
    let mut p = 34;
    p += 1 + *b.get(p)? as usize;
    p += 2 + be16(b, p)? as usize;
    p += 1 + *b.get(p)? as usize;
    let fixed = b.get(..p)?;
    let end = (p + 2 + be16(b, p)? as usize).min(b.len());
    p += 2;
    let mut extensions = Vec::new();
    while p + 4 <= end {
        let ty = be16(b, p)?;
        let len = be16(b, p + 2)? as usize;
        let whole = b.get(p..p + 4 + len)?;
        if !MAY_CHANGE.contains(&ty) {
            extensions.push(whole);
        }
        p += 4 + len;
    }
    extensions.sort_unstable();
    Some(sha256(&[fixed, &extensions.concat()]))
}

/// What a ticket holds.
struct Ticket {
    issued_ms: u64,
    age_add: u32,
    psk: [u8; 32],
    host: String,
}

fn ticket_aead(key: &[u8; 32]) -> Aes128Gcm {
    Aes128Gcm::new_from_slice(&hmac(key, &[b"ticket aead"])[..16]).unwrap()
}

fn seal_ticket(key: &[u8; 32], t: &Ticket, rng: &mut Rng) -> Vec<u8> {
    let mut plain = t.issued_ms.to_be_bytes().to_vec();
    plain.extend_from_slice(&t.age_add.to_be_bytes());
    plain.extend_from_slice(&t.psk);
    plain.extend_from_slice(t.host.as_bytes());
    let mut nonce = [0u8; 12];
    rng.fill(&mut nonce);
    let sealed = ticket_aead(key)
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &plain,
                aad: TICKET_AAD,
            },
        )
        .unwrap();
    [&nonce[..], &sealed].concat()
}

/// A ticket we sealed (with the current key), or None for anything else.
fn open_ticket(key: &[u8; 32], ticket: &[u8]) -> Option<Ticket> {
    let nonce: [u8; 12] = ticket.get(..12)?.try_into().ok()?;
    let plain = ticket_aead(key)
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &ticket[12..],
                aad: TICKET_AAD,
            },
        )
        .ok()?;
    if plain.len() < 44 {
        return None;
    }
    Some(Ticket {
        issued_ms: u64::from_be_bytes(plain[..8].try_into().unwrap()),
        age_add: u32::from_be_bytes(plain[8..12].try_into().unwrap()),
        psk: plain[12..44].try_into().unwrap(),
        host: String::from_utf8(plain[44..].to_vec()).ok()?,
    })
}

/// A ServerHello, or with `RETRY_RANDOM` a HelloRetryRequest.
fn server_hello(random: &[u8; 32], session_id: &[u8], ext: &[u8]) -> Vec<u8> {
    let mut body = vec![0x03, 0x03];
    body.extend_from_slice(random);
    body.push(session_id.len() as u8);
    body.extend_from_slice(session_id);
    body.extend_from_slice(&AES_128_GCM_SHA256.to_be_bytes());
    body.push(0);
    body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
    body.extend_from_slice(ext);
    handshake_msg(SERVER_HELLO, &body)
}

fn plaintext_record(message: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&[HANDSHAKE, 3, 3]);
    out.extend_from_slice(&(message.len() as u16).to_be_bytes());
    out.extend_from_slice(message);
}

/// Key exchange: our public share and the shared secret.
fn key_share(group: u16, peer: &[u8], rng: &mut Rng) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut seed = [0u8; 32];
    rng.fill(&mut seed);
    match group {
        X25519 => {
            let peer: [u8; 32] = peer.try_into().ok()?;
            let secret = x25519_dalek::StaticSecret::from(seed);
            let ours = x25519_dalek::PublicKey::from(&secret).as_bytes().to_vec();
            let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(peer));
            if !shared.was_contributory() {
                return None;
            }
            Some((ours, shared.as_bytes().to_vec()))
        },
        SECP256R1 => {
            let peer = p256::PublicKey::from_sec1_bytes(peer).ok()?;
            let secret = p256::SecretKey::from_slice(&seed).ok()?;
            // Uncompressed (P-256 does not compress points), as TLS key shares must be
            let ours = secret.public_key().to_sec1_bytes();
            let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), peer.as_affine());
            Some((ours.into_vec(), shared.raw_secret_bytes().to_vec()))
        },
        _ => None,
    }
}

#[derive(PartialEq)]
enum State {
    Hello,
    /// Waiting for the client's Finished
    Finished,
    Open,
    /// The client has sent its close_notify: it sends no more, and can still be sent to
    Ended,
    Closed,
}

/// The TLS side of one connection.
pub struct Tls {
    state: State,
    incoming: Vec<u8>,
    handshake: Vec<u8>,
    read: Option<Keys>,
    write: Option<Keys>,
    client_app: Option<Keys>,
    /// The name the client asked for
    pub host: Option<String>,
    /// The group a HelloRetryRequest asked for, once one was sent
    retry: Option<u16>,
    /// `unchanging` of the ClientHello it answered
    first_hello: Option<[u8; 32]>,
    /// Until the client's Finished: the transcript so far (before the second ClientHello:
    /// what stands for the first, and the HelloRetryRequest), the key its Finished is made
    /// with, and the master secret (for the resumption secret)
    transcript: Vec<u8>,
    client_finished_key: Vec<u8>,
    master: [u8; 32],
    /// This session was resumed from a ticket
    pub resumed: bool,
}

/// What `receive` produced.
#[derive(Default)]
pub struct Received {
    /// Records for the client
    pub out: Vec<u8>,
    /// Decrypted application data
    pub data: Vec<u8>,
    /// The client has finished sending, after `data`
    pub ended: bool,
    /// The connection failed (or the client gave it up): close it
    pub closed: bool,
}

impl Default for Tls {
    fn default() -> Self {
        Tls {
            state: State::Hello,
            incoming: Vec::new(),
            handshake: Vec::new(),
            read: None,
            write: None,
            client_app: None,
            host: None,
            retry: None,
            first_hello: None,
            transcript: Vec::new(),
            client_finished_key: Vec::new(),
            master: [0; 32],
            resumed: false,
        }
    }
}

impl Tls {
    /// What is held of the client's, records and handshake messages still arriving.
    pub(crate) fn buffered(&self) -> usize {
        self.incoming.len() + self.handshake.len()
    }

    pub fn receive(&mut self, bytes: &[u8], keys: Option<&mut TlsKeys>, rng: &mut Rng) -> Received {
        let mut r = Received::default();
        if self.state == State::Closed {
            r.closed = true;
            return r;
        }
        // What follows a close_notify is ignored (RFC 8446 6.1)
        if self.state == State::Ended {
            return r;
        }
        self.incoming.extend_from_slice(bytes);
        let mut keys = keys;
        while self.incoming.len() >= 5 {
            let len = be16(&self.incoming, 3).unwrap() as usize;
            if self.incoming.len() < 5 + len {
                break;
            }
            let header: [u8; 5] = self.incoming[..5].try_into().unwrap();
            let fragment = self.incoming[5..5 + len].to_vec();
            self.incoming.drain(..5 + len);
            if let Err(alert) = self.record(&header, &fragment, keys.as_deref_mut(), rng, &mut r) {
                if let Some(desc) = alert {
                    self.alert(desc, &mut r.out);
                }
                self.state = State::Closed;
                r.closed = true;
                return r;
            }
            if self.state == State::Closed {
                r.closed = true;
                return r;
            }
            if self.state == State::Ended {
                self.incoming = Vec::new();
                r.ended = true;
                return r;
            }
        }
        r
    }

    /// Err(Some(alert)) / Err(None): fail the connection (with an alert, or silently).
    fn record(
        &mut self,
        header: &[u8; 5],
        fragment: &[u8],
        keys: Option<&mut TlsKeys>,
        rng: &mut Rng,
        r: &mut Received,
    ) -> Result<(), Option<u8>> {
        match header[0] {
            CCS => return Ok(()), // middlebox compatibility; meaningless in TLS 1.3
            ALERT if self.read.is_none() => {
                self.state = State::Closed;
                return Ok(());
            },
            HANDSHAKE if self.state == State::Hello => {
                self.handshake.extend_from_slice(fragment);
                if self.handshake.len() < 4 {
                    return Ok(());
                }
                let n = (self.handshake[1] as usize) << 16
                    | (self.handshake[2] as usize) << 8
                    | self.handshake[3] as usize;
                if n > MAX_CLIENT_HELLO {
                    return Err(Some(50)); // decode_error
                }
                if self.handshake.len() < 4 + n {
                    return Ok(());
                }
                // Nothing may follow it in its record: the keys change next (RFC 8446, 5.1)
                if self.handshake[0] != CLIENT_HELLO || self.handshake.len() > 4 + n {
                    return Err(Some(10)); // unexpected_message
                }
                // Taken: after a HelloRetryRequest the second ClientHello starts afresh
                let hello = std::mem::take(&mut self.handshake);
                let keys = keys.ok_or(Some(40u8))?;
                return self.server_handshake(&hello, keys, rng, &mut r.out);
            },
            APPDATA if self.read.is_some() => {},
            _ => return Err(Some(10)),
        }
        let read = self.read.as_mut().unwrap();
        let nonce = read.nonce();
        let plain = read
            .aead
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: fragment,
                    aad: header,
                },
            )
            .map_err(|_| Some(20u8))?; // bad_record_mac
                                       // The last non-zero byte is the real content type
        let end = plain.iter().rposition(|&b| b != 0).ok_or(Some(10u8))?;
        let inner = plain[end];
        let content = &plain[..end];
        match inner {
            HANDSHAKE if self.state == State::Finished && content.first() == Some(&FINISHED) => {
                let expected = handshake_msg(
                    FINISHED,
                    &hmac(&self.client_finished_key, &[&sha256(&[&self.transcript])]),
                );
                if content != expected {
                    return Err(Some(51)); // decrypt_error
                }
                // From here on the client sends with its application keys
                self.read = self.client_app.take();
                self.state = State::Open;
                let mut transcript = std::mem::take(&mut self.transcript);
                transcript.extend_from_slice(content);
                if let Some(keys) = keys {
                    let resumption = derive_secret(&self.master, "res master", &transcript);
                    self.issue_ticket(&resumption, keys, rng, &mut r.out);
                }
            },
            APPDATA if self.state == State::Open => r.data.extend_from_slice(content),
            // close_notify, whatever its level
            ALERT if self.state == State::Open && content.get(1) == Some(&0) => {
                self.state = State::Ended;
            },
            ALERT => self.state = State::Closed,
            // Post-handshake messages (tickets, key updates we don't ask for): ignored
            _ => {},
        }
        Ok(())
    }

    fn server_handshake(
        &mut self,
        hello: &[u8],
        keys: &mut TlsKeys,
        rng: &mut Rng,
        out: &mut Vec<u8>,
    ) -> Result<(), Option<u8>> {
        let h = parse_client_hello(&hello[4..]).ok_or(Some(50u8))?; // decode_error
        if !h.versions.contains(&TLS13) || !h.suites.contains(&AES_128_GCM_SHA256) {
            return Err(Some(70)); // protocol_version
        }
        // An IP literal sends no SNI: there is no name to make a certificate for
        let host = h.host.clone().ok_or(Some(112u8))?; // unrecognized_name
        if self.retry.is_some() && self.first_hello != unchanging(&hello[4..]) {
            return Err(Some(47)); // illegal_parameter
        }
        self.host = Some(host.clone());
        // After a retry, only the group it asked for will do
        let wanted = match &self.retry {
            Some(g) => vec![*g],
            None => vec![X25519, SECP256R1],
        };
        let exchange = wanted.iter().find_map(|&g| {
            let (_, peer) = h.shares.iter().find(|(gg, _)| *gg == g)?;
            key_share(g, peer, rng).map(|(o, s)| (g, o, s))
        });
        let Some((group, ours, shared)) = exchange else {
            if self.retry.is_some() {
                return Err(Some(47)); // illegal_parameter
            }
            // A group it can do but sent no share for. (A share that is there and doesn't
            // work is a failure, not a reason to retry)
            let group = wanted
                .into_iter()
                .find(|g| h.groups.contains(g) && h.shares.iter().all(|(s, _)| s != g))
                .ok_or(Some(40u8))?; // handshake_failure
            self.hello_retry(group, hello, &h.session_id, out);
            return Ok(());
        };
        let before = std::mem::take(&mut self.transcript);
        let psk = self.resumable(&h, &before, hello, &host, keys)?;
        self.resumed = psk.is_some();

        let mut ext = Vec::new();
        ext.extend_from_slice(&[0, 43, 0, 2, 0x03, 0x04]);
        ext.extend_from_slice(&[0, 51]);
        ext.extend_from_slice(&((4 + ours.len()) as u16).to_be_bytes());
        ext.extend_from_slice(&group.to_be_bytes());
        ext.extend_from_slice(&(ours.len() as u16).to_be_bytes());
        ext.extend_from_slice(&ours);
        if let Some((index, _)) = psk {
            ext.extend_from_slice(&[0, 41, 0, 2]);
            ext.extend_from_slice(&(index as u16).to_be_bytes());
        }
        let mut random = [0u8; 32];
        rng.fill(&mut random);
        let server_hello = server_hello(&random, &h.session_id, &ext);
        plaintext_record(&server_hello, out);
        // The one change_cipher_spec goes after the first of the server's hellos
        if !h.session_id.is_empty() && self.retry.is_none() {
            out.extend_from_slice(&[CCS, 3, 3, 0, 1, 1]);
        }

        let zeros = [0u8; 32];
        let mut transcript = [&before[..], hello, &server_hello[..]].concat();
        let early = match &psk {
            Some((_, early)) => *early,
            None => hmac(&zeros, &[&zeros]),
        };
        let hs_secret = hmac(&derive_secret(&early, "derived", &[]), &[&shared]);
        let client_hs = derive_secret(&hs_secret, "c hs traffic", &transcript);
        let server_hs = derive_secret(&hs_secret, "s hs traffic", &transcript);
        self.read = Some(Keys::new(&client_hs));
        self.write = Some(Keys::new(&server_hs));

        let ee = handshake_msg(ENCRYPTED_EXTENSIONS, &[0, 0]);
        transcript.extend_from_slice(&ee);
        let mut flight = ee;
        if psk.is_none() {
            self.authenticate(&host, keys, rng, &mut transcript, &mut flight);
        }

        let finished_key = expand_label(&server_hs, "finished", &[], 32);
        let finished = handshake_msg(FINISHED, &hmac(&finished_key, &[&sha256(&[&transcript])]));
        transcript.extend_from_slice(&finished);
        flight.extend_from_slice(&finished);
        self.seal(HANDSHAKE, &flight, out);

        let master = hmac(&derive_secret(&hs_secret, "derived", &[]), &[&zeros]);
        self.client_app = Some(Keys::new(&derive_secret(
            &master,
            "c ap traffic",
            &transcript,
        )));
        self.write = Some(Keys::new(&derive_secret(
            &master,
            "s ap traffic",
            &transcript,
        )));
        self.client_finished_key = expand_label(&client_hs, "finished", &[], 32);
        self.master = master;
        self.transcript = transcript;
        self.state = State::Finished;
        Ok(())
    }

    /// Ask for a second ClientHello with a key share for `group`.
    fn hello_retry(&mut self, group: u16, first: &[u8], session_id: &[u8], out: &mut Vec<u8>) {
        let mut ext = vec![0, 43, 0, 2, 0x03, 0x04, 0, 51, 0, 2];
        ext.extend_from_slice(&group.to_be_bytes());
        let retry = server_hello(&RETRY_RANDOM, session_id, &ext);
        plaintext_record(&retry, out);
        if !session_id.is_empty() {
            out.extend_from_slice(&[CCS, 3, 3, 0, 1, 1]);
        }
        self.transcript = handshake_msg(MESSAGE_HASH, &sha256(&[first]));
        self.transcript.extend_from_slice(&retry);
        self.retry = Some(group);
        self.first_hello = unchanging(&first[4..]);
    }

    /// The PSK to resume with, if the client offered a ticket of ours (for this name, still
    /// fresh) and psk_dhe_ke: its index and the early secret. A wrong binder on it fails the
    /// handshake; any other ticket just means a full handshake.
    fn resumable(
        &self,
        h: &Hello,
        before: &[u8],
        hello: &[u8],
        host: &str,
        keys: &TlsKeys,
    ) -> Result<Option<(usize, [u8; 32])>, Option<u8>> {
        let (Some(psk), Some(key), true) = (&h.psk, keys.current_ticket_key(), h.psk_dhe) else {
            return Ok(None);
        };
        let lifetime = TICKET_LIFETIME as u64 * 1000;
        let found = psk
            .identities
            .iter()
            .enumerate()
            .find_map(|(i, (id, age))| {
                let t = open_ticket(&key, id)?;
                let age_ms = age.wrapping_sub(t.age_add) as u64;
                let elapsed = keys.now_ms.saturating_sub(t.issued_ms);
                (t.host == host && age_ms <= lifetime && elapsed <= lifetime).then_some((i, t.psk))
            });
        let Some((index, secret)) = found else {
            return Ok(None);
        };
        let zeros = [0u8; 32];
        let early = hmac(&zeros, &[&secret]);
        let binder_key = derive_secret(&early, "res binder", &[]);
        let finished_key = expand_label(&binder_key, "finished", &[], 32);
        // The ClientHello up to its binders (header included: it carries the full length)
        let truncated = &hello[..4 + psk.binders_at];
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&finished_key).unwrap();
        mac.update(&sha256(&[before, truncated]));
        mac.verify_slice(&psk.binders[index])
            .map_err(|_| Some(51u8))?; // decrypt_error
        Ok(Some((index, early)))
    }

    /// Certificate and CertificateVerify (a full handshake).
    fn authenticate(
        &mut self,
        host: &str,
        keys: &mut TlsKeys,
        rng: &mut Rng,
        transcript: &mut Vec<u8>,
        flight: &mut Vec<u8>,
    ) {
        let cert = keys.certificate(host, rng);
        let mut cbody = vec![0];
        let entry = cert.len() + 5;
        cbody.extend_from_slice(&[(entry >> 16) as u8, (entry >> 8) as u8, entry as u8]);
        cbody.extend_from_slice(&[
            (cert.len() >> 16) as u8,
            (cert.len() >> 8) as u8,
            cert.len() as u8,
        ]);
        cbody.extend_from_slice(&cert);
        cbody.extend_from_slice(&[0, 0]);
        let cert_msg = handshake_msg(CERTIFICATE, &cbody);
        transcript.extend_from_slice(&cert_msg);

        let mut signed = vec![0x20u8; 64];
        signed.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
        signed.extend_from_slice(&sha256(&[transcript]));
        let sig: p256::ecdsa::Signature = keys.leaf_key.sign(&signed);
        let sig = sig.to_der();
        let mut vbody = ECDSA_P256_SHA256.to_be_bytes().to_vec();
        vbody.extend_from_slice(&(sig.as_bytes().len() as u16).to_be_bytes());
        vbody.extend_from_slice(sig.as_bytes());
        let verify = handshake_msg(CERTIFICATE_VERIFY, &vbody);
        transcript.extend_from_slice(&verify);
        flight.extend_from_slice(&cert_msg);
        flight.extend_from_slice(&verify);
    }

    /// A NewSessionTicket for this session (no early data).
    fn issue_ticket(
        &mut self,
        resumption: &[u8],
        keys: &mut TlsKeys,
        rng: &mut Rng,
        out: &mut Vec<u8>,
    ) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let nonce = [0u8];
        let mut age_add = [0u8; 4];
        rng.fill(&mut age_add);
        let t = Ticket {
            issued_ms: keys.now_ms,
            age_add: u32::from_be_bytes(age_add),
            psk: expand_label(resumption, "resumption", &nonce, 32)
                .try_into()
                .unwrap(),
            host,
        };
        let key = keys.ticket_key(rng);
        let ticket = seal_ticket(&key, &t, rng);
        let mut body = TICKET_LIFETIME.to_be_bytes().to_vec();
        body.extend_from_slice(&age_add);
        body.push(nonce.len() as u8);
        body.extend_from_slice(&nonce);
        body.extend_from_slice(&(ticket.len() as u16).to_be_bytes());
        body.extend_from_slice(&ticket);
        body.extend_from_slice(&[0, 0]);
        self.seal(HANDSHAKE, &handshake_msg(NEW_SESSION_TICKET, &body), out);
    }

    fn seal(&mut self, ty: u8, data: &[u8], out: &mut Vec<u8>) {
        let w = self.write.as_mut().unwrap();
        for chunk in data
            .chunks(MAX_RECORD)
            .chain(data.is_empty().then_some(&[][..]))
        {
            let mut inner = chunk.to_vec();
            inner.push(ty);
            let len = inner.len() + 16;
            let header = [APPDATA, 3, 3, (len >> 8) as u8, len as u8];
            let nonce = w.nonce();
            let sealed = w
                .aead
                .encrypt(
                    &Nonce::from(nonce),
                    Payload {
                        msg: &inner,
                        aad: &header,
                    },
                )
                .unwrap();
            out.extend_from_slice(&header);
            out.extend_from_slice(&sealed);
        }
    }

    /// Application data for the client.
    pub fn send(&mut self, data: &[u8], out: &mut Vec<u8>) {
        if self.write.is_some() && self.state != State::Closed && !data.is_empty() {
            self.seal(APPDATA, data, out);
        }
    }

    /// close_notify.
    pub fn close(&mut self, out: &mut Vec<u8>) {
        if self.write.is_some() && self.state != State::Closed {
            self.seal(ALERT, &[1, 0], out);
        }
        self.state = State::Closed;
    }

    fn alert(&mut self, desc: u8, out: &mut Vec<u8>) {
        if self.write.is_some() && self.state != State::Hello {
            self.seal(ALERT, &[2, desc], out);
        } else {
            out.extend_from_slice(&[ALERT, 3, 3, 0, 2, 2, desc]);
        }
    }
}
