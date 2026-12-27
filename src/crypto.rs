//! Random codes, their hashes, and authenticated encryption.

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};
use std::io::Read;

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    SystemRandom::new().fill(&mut bytes).expect("the system has no random numbers");
    bytes
}

/// A 256-bit secret as text safe in URLs and headers.
pub fn random_secret() -> String {
    URL_SAFE_NO_PAD.encode(random::<32>())
}

/// Reads what [`hex`] writes, of any even length.
pub fn unhex(text: &str) -> Option<Vec<u8>> {
    let digits: Option<Vec<u32>> = text.chars().map(|digit| digit.to_digit(16)).collect();
    let digits = digits.filter(|digits| digits.len() % 2 == 0)?;
    Some(digits.chunks(2).map(|pair| (pair[0] * 16 + pair[1]) as u8).collect())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random_id() -> String {
    hex(&random::<16>())
}

/// A 100-bit code a person can type, in groups of five, without look-alikes.
pub fn typed_code() -> String {
    const LETTERS: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz023456789";
    let mut code = String::new();
    for (i, byte) in random::<20>().into_iter().enumerate() {
        if i > 0 && i % 5 == 0 {
            code.push('-');
        }
        code.push(LETTERS[usize::from(byte % 32)] as char);
    }
    code
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().try_into().expect("32 bytes")
}

/// How codes and tokens are stored and compared. They are random and long, so
/// they need no salt or slow hash; the password uses Argon2id.
pub fn hash(secret: &str) -> Vec<u8> {
    sha256(secret.trim().as_bytes()).to_vec()
}

/// 32 bytes that other keys are derived from. Never used to encrypt itself.
#[derive(Clone)]
pub struct Root([u8; 32]);

impl Root {
    pub fn new(bytes: [u8; 32]) -> Root {
        Root(bytes)
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The key for one purpose. `salt` may be public.
    pub fn derive(&self, purpose: &str, salt: &[u8]) -> [u8; 32] {
        let mut key = [0; 32];
        hkdf::Salt::new(hkdf::HKDF_SHA256, salt)
            .extract(&self.0)
            .expand(&[purpose.as_bytes()], hkdf::HKDF_SHA256)
            .and_then(|derived| derived.fill(&mut key))
            .expect("32 bytes can be derived");
        key
    }

    pub fn key(&self, purpose: &str) -> Key {
        Key::new(&self.derive(purpose, b""))
    }
}

/// An AES-256-GCM key. `context` ties a sealed value to its place, so one
/// copied to another place doesn't open.
pub struct Key(LessSafeKey);

impl Key {
    pub fn new(bytes: &[u8; 32]) -> Key {
        Key(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, bytes).expect("32 bytes")))
    }

    pub fn seal(&self, context: &str, plain: &[u8]) -> Vec<u8> {
        let nonce = random::<NONCE_LEN>();
        [&nonce[..], &self.seal_with(nonce, context.as_bytes(), plain.to_vec())].concat()
    }

    pub fn open(&self, context: &str, sealed: &[u8]) -> Result<Vec<u8>> {
        let (nonce, data) = sealed.split_first_chunk().context("the sealed value is cut short")?;
        self.open_with(*nonce, context.as_bytes(), data.to_vec())
    }

    fn seal_with(&self, nonce: [u8; NONCE_LEN], context: &[u8], mut data: Vec<u8>) -> Vec<u8> {
        self.0
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(context), &mut data)
            .expect("the value is short enough to encrypt");
        data
    }

    fn open_with(&self, nonce: [u8; NONCE_LEN], context: &[u8], mut data: Vec<u8>) -> Result<Vec<u8>> {
        let length = self
            .0
            .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(context), &mut data)
            .map_err(|_| anyhow!("wrong key, or the data was changed"))?
            .len();
        data.truncate(length);
        Ok(data)
    }
}

// Long content is sealed in chunks, so it needs little memory. Each file has a
// key of its own from a random salt. A chunk's nonce is its number and whether
// it is the last, so chunks can't be moved, dropped or cut off unnoticed.

const CHUNK: usize = 64 * 1024;
const TAG: usize = 16;
const SALT: usize = 32;

fn chunk_nonce(number: u64, last: bool) -> [u8; NONCE_LEN] {
    let mut nonce = [0; NONCE_LEN];
    nonce[..8].copy_from_slice(&number.to_be_bytes());
    nonce[NONCE_LEN - 1] = last.into();
    nonce
}

/// Encrypts content that arrives in pieces.
pub struct Sealer {
    key: Key,
    number: u64,
    held: Vec<u8>,
}

impl Sealer {
    /// Also returns the bytes the sealed content starts with.
    pub fn new(root: &Root, purpose: &str) -> (Sealer, Vec<u8>) {
        let salt = random::<SALT>();
        (Sealer { key: Key::new(&root.derive(purpose, &salt)), number: 0, held: Vec::new() }, salt.to_vec())
    }

    /// Take more content; returns what is ready to be written.
    pub fn push(&mut self, data: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(data);
        let mut ready = Vec::new();
        // The last chunk is marked, so one is always held back.
        while self.held.len() > CHUNK {
            let rest = self.held.split_off(CHUNK);
            let chunk = std::mem::replace(&mut self.held, rest);
            ready.extend(self.key.seal_with(chunk_nonce(self.number, false), b"", chunk));
            self.number += 1;
        }
        ready
    }

    pub fn finish(self) -> Vec<u8> {
        self.key.seal_with(chunk_nonce(self.number, true), b"", self.held)
    }
}

/// Reads what [`Sealer`] wrote. Every byte it returns was authenticated, and
/// content that was cut short ends in an error.
pub struct Opener<R> {
    key: Key,
    number: u64,
    source: R,
    /// Read ahead, to know which chunk is the last.
    next: Vec<u8>,
    open: std::io::Cursor<Vec<u8>>,
    done: bool,
}

impl<R: Read> Opener<R> {
    pub fn new(root: &Root, purpose: &str, mut source: R) -> std::io::Result<Opener<R>> {
        let mut salt = [0; SALT];
        source.read_exact(&mut salt)?;
        let next = read_chunk(&mut source)?;
        Ok(Opener { key: Key::new(&root.derive(purpose, &salt)), number: 0, source, next, open: Default::default(), done: false })
    }
}

fn read_chunk(source: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut chunk = Vec::new();
    source.take((CHUNK + TAG) as u64).read_to_end(&mut chunk)?;
    Ok(chunk)
}

impl<R: Read> Read for Opener<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while !self.done && self.open.position() == self.open.get_ref().len() as u64 {
            let after = read_chunk(&mut self.source)?;
            let sealed = std::mem::replace(&mut self.next, after);
            let last = self.next.is_empty();
            let plain = self.key.open_with(chunk_nonce(self.number, last), b"", sealed).map_err(std::io::Error::other)?;
            self.number += 1;
            self.open = std::io::Cursor::new(plain);
            self.done = last;
        }
        self.open.read(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_values_open_only_in_their_place() {
        let root = Root::new(random());
        let key = root.key("a");
        let sealed = key.seal("place", b"secret");
        assert_eq!(key.open("place", &sealed).unwrap(), b"secret");
        assert!(key.open("other", &sealed).is_err());
        assert!(root.key("b").open("place", &sealed).is_err());
        assert!(key.open("place", &sealed[..5]).is_err());
        assert_ne!(sealed, key.seal("place", b"secret"));
    }

    fn seal(root: &Root, content: &[u8], piece: usize) -> Vec<u8> {
        let (mut sealer, mut sealed) = Sealer::new(root, "file");
        for piece in content.chunks(piece) {
            sealed.extend(sealer.push(piece));
        }
        sealed.extend(sealer.finish());
        sealed
    }

    fn open(root: &Root, sealed: &[u8]) -> std::io::Result<Vec<u8>> {
        let mut content = Vec::new();
        Opener::new(root, "file", sealed)?.read_to_end(&mut content)?;
        Ok(content)
    }

    #[test]
    fn long_content_survives_and_changes_are_noticed() {
        let root = Root::new(random());
        for length in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK, 3 * CHUNK + 7] {
            let content: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
            let sealed = seal(&root, &content, 10_000);
            assert_eq!(open(&root, &sealed).unwrap(), content, "{length}");
            assert!(open(&root, &sealed[..sealed.len() - 1]).is_err());
            assert!(open(&Root::new(random()), &sealed).is_err());
            assert!(open(&root, &[&sealed[..], b"x"].concat()).is_err());
        }
        let sealed = seal(&root, &vec![7; 3 * CHUNK], CHUNK);
        // Cut at a chunk's end, and two chunks swapped.
        assert!(open(&root, &sealed[..SALT + 2 * (CHUNK + TAG)]).is_err());
        let (a, b) = (SALT, SALT + CHUNK + TAG);
        let swapped = [&sealed[..a], &sealed[b..b + CHUNK + TAG], &sealed[a..b], &sealed[b + CHUNK + TAG..]].concat();
        assert!(open(&root, &swapped).is_err());
    }
}
