//! The session's secrets: the access key a viewer must hold, the keys derived from it for one
//! session, and the sealing of everything sent after the greeting.

use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use hkdf::Hkdf;
use sha2::Sha256;

use crate::bytes::{ByteReader, ByteWriter};
use crate::wire::WireError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRole {
    Host,
    Client,
}

/// The shared secret a viewer needs to control a host. 20 characters from a 32-symbol alphabet
/// = 100 bits, so capturing a handshake does not allow an offline guess.
pub struct AccessKey;

impl AccessKey {
    const ALPHABET: &'static [u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    pub const LENGTH: usize = 20;

    pub fn generate() -> String {
        let mut bytes = [0u8; Self::LENGTH];
        getrandom::fill(&mut bytes).expect("the system's random numbers");
        // 256 is a multiple of 32: every symbol is as likely as any other.
        let symbols: String = bytes.iter().map(|b| Self::ALPHABET[(b % 32) as usize] as char).collect();
        Self::format(&symbols)
    }

    /// Strip separators and whitespace and upper-case, so the key can be typed loosely.
    pub fn normalize(s: &str) -> String {
        s.to_uppercase().chars().filter(|c| c.is_ascii() && Self::ALPHABET.contains(&(*c as u8))).collect()
    }

    pub fn is_valid(s: &str) -> bool {
        Self::normalize(s).len() == Self::LENGTH
    }

    /// XXXXX-XXXXX-XXXXX-XXXXX
    pub fn format(s: &str) -> String {
        let n = Self::normalize(s);
        n.as_bytes().chunks(5).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("-")
    }
}

/// Per-session directional keys. Both sides contribute a fresh nonce, so a recorded session
/// can't be replayed against either end.
#[derive(Clone)]
pub struct SessionKeys {
    pub send: [u8; 32],
    pub receive: [u8; 32],
}

impl SessionKeys {
    pub fn derive(access_key: &str, client_nonce: &[u8], host_nonce: &[u8], role: PeerRole) -> SessionKeys {
        let ikm = AccessKey::normalize(access_key);
        let mut salt = Vec::with_capacity(client_nonce.len() + host_nonce.len());
        salt.extend_from_slice(client_nonce);
        salt.extend_from_slice(host_nonce);
        let hkdf = Hkdf::<Sha256>::new(Some(&salt), ikm.as_bytes());
        let key = |info: &str| {
            let mut out = [0u8; 32];
            hkdf.expand(info.as_bytes(), &mut out).expect("32 bytes is a valid HKDF output length");
            out
        };
        let c2h = key("remotemac/v1/client-to-host");
        let h2c = key("remotemac/v1/host-to-client");
        match role {
            PeerRole::Client => SessionKeys { send: c2h, receive: h2c },
            PeerRole::Host => SessionKeys { send: h2c, receive: c2h },
        }
    }
}

impl std::fmt::Debug for SessionKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionKeys(..)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    Malformed,
    Replayed,
    AuthenticationFailed,
}

impl std::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CryptoError::Malformed => "malformed",
            CryptoError::Replayed => "replayed",
            CryptoError::AuthenticationFailed => "authentication failed",
        })
    }
}

impl std::error::Error for CryptoError {}

fn nonce(channel: u32, counter: u64) -> Nonce<aes_gcm::aead::consts::U12> {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(&channel.to_be_bytes());
    n[4..].copy_from_slice(&counter.to_be_bytes());
    n.into()
}

/// AES-256-GCM sealing with an explicit 64-bit counter nonce.
/// Wire layout: `[counter: 8][ciphertext][tag: 16]`.
pub struct Sealer {
    cipher: Aes256Gcm,
    channel: u32,
    counter: u64,
}

impl Sealer {
    pub const OVERHEAD: usize = 24;

    /// `channel` separates nonce spaces when one key protects several flows (TCP = 0, UDP = 1).
    pub fn new(key: &[u8; 32], channel: u32) -> Self {
        Self { cipher: Aes256Gcm::new(&(*key).into()), channel, counter: 0 }
    }

    pub fn seal(&mut self, plaintext: &[u8]) -> Vec<u8> {
        self.seal_parts(&[plaintext])
    }

    /// Seal a message that is in pieces (a header and its payload) without putting it together first.
    pub fn seal_parts(&mut self, parts: &[&[u8]]) -> Vec<u8> {
        self.counter = self.counter.wrapping_add(1);
        let length: usize = parts.iter().map(|p| p.len()).sum();
        let mut out = Vec::with_capacity(length + Self::OVERHEAD);
        out.extend_from_slice(&self.counter.to_be_bytes());
        for part in parts {
            out.extend_from_slice(part);
        }
        // Only fails for a message longer than GCM allows (64 GiB), never on anything sent here.
        let tag = self
            .cipher
            .encrypt_inout_detached(&nonce(self.channel, self.counter), b"", (&mut out[8..]).into())
            .expect("message within AES-GCM's limits");
        out.extend_from_slice(&tag);
        out
    }
}

pub struct Opener {
    cipher: Aes256Gcm,
    channel: u32,
    enforce_order: bool,
    last_counter: u64,
}

impl Opener {
    /// `enforce_order` rejects anything that is not strictly newer than the last accepted
    /// message. Used on the ordered TCP channel so recorded input can't be replayed.
    pub fn new(key: &[u8; 32], channel: u32, enforce_order: bool) -> Self {
        Self { cipher: Aes256Gcm::new(&(*key).into()), channel, enforce_order, last_counter: 0 }
    }

    pub fn open(&mut self, sealed: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if sealed.len() < Sealer::OVERHEAD {
            return Err(CryptoError::Malformed);
        }
        let counter = u64::from_be_bytes(sealed[..8].try_into().unwrap());
        if self.enforce_order && counter <= self.last_counter {
            return Err(CryptoError::Replayed);
        }
        let body = &sealed[8..sealed.len() - 16];
        let tag = Tag::<aes_gcm::aead::consts::U16>::try_from(&sealed[sealed.len() - 16..]).map_err(|_| CryptoError::Malformed)?;
        let mut plain = body.to_vec();
        self.cipher
            .decrypt_inout_detached(&nonce(self.channel, counter), b"", plain.as_mut_slice().into(), &tag)
            .map_err(|_| CryptoError::AuthenticationFailed)?;
        if self.enforce_order {
            self.last_counter = counter;
        }
        Ok(plain)
    }
}

/// The plaintext nonce exchange that precedes key derivation.
pub struct Handshake;

impl Handshake {
    pub const MAGIC: u32 = 0x524D_4143; // "RMAC"
    pub const VERSION: u16 = 1;
    pub const NONCE_LENGTH: usize = 16;

    pub fn random_nonce() -> Vec<u8> {
        let mut nonce = vec![0u8; Self::NONCE_LENGTH];
        getrandom::fill(&mut nonce).expect("the system's random numbers");
        nonce
    }

    pub fn greeting(nonce: &[u8]) -> Vec<u8> {
        let mut w = ByteWriter::with_capacity(24);
        w.u32(Self::MAGIC);
        w.u16(Self::VERSION);
        w.raw(nonce);
        w.into_inner()
    }

    /// Returns the peer's nonce, or an error if this is not one of our greetings.
    pub fn parse_greeting(data: &[u8]) -> Result<Vec<u8>, WireError> {
        let mut r = ByteReader::new(data);
        if r.u32()? != Self::MAGIC {
            return Err(WireError::Malformed);
        }
        if r.u16()? != Self::VERSION {
            return Err(WireError::UnknownType);
        }
        let nonce = r.raw(Self::NONCE_LENGTH)?.to_vec();
        if r.remaining() != 0 {
            return Err(WireError::Malformed);
        }
        Ok(nonce)
    }
}
