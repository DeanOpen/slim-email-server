use anyhow::{Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use ring::{hkdf, hmac};

/// The keys for content and for names.
pub struct Seal {
    content: LessSafeKey,
    names: hmac::Key,
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    SystemRandom::new().fill(&mut bytes).expect("the system has random numbers");
    bytes
}

pub fn random_name() -> String {
    URL_SAFE_NO_PAD.encode(random::<9>())
}

impl Seal {
    pub fn new(key: &[u8; 32]) -> Seal {
        let root = hkdf::Salt::new(hkdf::HKDF_SHA256, b"slim-email-replica 1").extract(key);
        let content: UnboundKey = root.expand(&[b"content"], &AES_256_GCM).expect("one key fits").into();
        let names: hmac::Key = root.expand(&[b"names"], hmac::HMAC_SHA256).expect("one key fits").into();
        Seal { content: LessSafeKey::new(content), names }
    }

    /// The same for the same input. Nobody without the key can tell which.
    pub fn name(&self, input: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(&hmac::sign(&self.names, input).as_ref()[..24])
    }

    /// `name` is part of the seal, so a piece moved to another name is refused.
    pub fn seal(&self, name: &str, mut plain: Vec<u8>) -> Result<Vec<u8>> {
        let nonce = random::<NONCE_LEN>();
        self.content
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(name.as_bytes()), &mut plain)
            .map_err(|_| anyhow!("too large to encrypt"))?;
        plain.extend_from_slice(&nonce);
        Ok(plain)
    }

    pub fn open(&self, name: &str, mut sealed: Vec<u8>) -> Result<Vec<u8>> {
        let refused = || anyhow!("a piece of the copy was changed, or belongs to another key");
        let nonce: [u8; NONCE_LEN] = *sealed.last_chunk().ok_or_else(refused)?;
        sealed.truncate(sealed.len() - NONCE_LEN);
        let length = self
            .content
            .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(name.as_bytes()), &mut sealed)
            .map_err(|_| refused())?
            .len();
        sealed.truncate(length);
        Ok(sealed)
    }
}
