//! Password hashing and delays against guessing.

use anyhow::{Result, anyhow};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{LazyLock, Mutex};
use tokio::sync::Semaphore;

/// Each hash takes 19 MiB, so only one runs at a time on a small server.
static HASHING: Semaphore = Semaphore::const_new(1);

/// Checked for a wrong login, so it takes as long as the right one.
static NOBODY: LazyLock<String> = LazyLock::new(|| hash_now("nobody").expect("Argon2 works"));

fn argon2() -> Argon2<'static> {
    // OWASP's recommended Argon2id settings: 19 MiB, 2 passes, 1 lane.
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::new(19 * 1024, 2, 1, None).expect("valid settings"))
}

fn hash_now(password: &str) -> Result<String> {
    let salt = SaltString::encode_b64(&crate::crypto::random::<16>()).map_err(|e| anyhow!("salt: {e}"))?;
    let hash = argon2().hash_password(password.as_bytes(), &salt).map_err(|e| anyhow!("password hash: {e}"))?;
    Ok(hash.to_string())
}

pub async fn hash_password(password: String) -> Result<String> {
    let _turn = HASHING.acquire().await?;
    tokio::task::spawn_blocking(move || hash_now(&password)).await?
}

/// `hash` is `None` for a wrong login, which never matches.
pub async fn verify_password(password: String, hash: Option<String>) -> Result<bool> {
    let _turn = HASHING.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let known = hash.is_some();
        let hash = hash.unwrap_or_else(|| NOBODY.clone());
        let parsed = PasswordHash::new(&hash).map_err(|e| anyhow!("stored password hash: {e}"))?;
        Ok(argon2().verify_password(password.as_bytes(), &parsed).is_ok() && known)
    })
    .await?
}

/// A login as stored: lower case, with characters that are safe anywhere.
pub fn normal_login(login: &str) -> Option<String> {
    let login = login.trim().to_lowercase();
    let safe = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "._@+-".contains(c);
    (!login.is_empty() && login.len() <= 64 && login.chars().all(safe)).then_some(login)
}

pub fn good_password(password: &str) -> bool {
    password.chars().count() >= 10 && password.len() <= 256
}

pub fn device_name(name: &str) -> String {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(64).collect();
    if name.is_empty() { "Unnamed device".into() } else { name }
}

const SECOND: i64 = 1000;
/// Wrong tries that cost nothing.
const FREE: u32 = 3;
const FREE_FOR_ALL: u32 = 20;
const LONGEST: i64 = 15 * 60 * SECOND;
/// Shorter, because anyone can cause it and it holds the owner up too.
const LONGEST_FOR_ALL: i64 = 60 * SECOND;
/// Wrong tries are forgotten after this long.
const FORGOTTEN: i64 = 24 * 60 * 60 * SECOND;
/// Addresses remembered before old ones are cleared out. The wait for everyone
/// allows some 1,500 wrong tries a day, so the list can't grow far beyond it.
const MANY: usize = 1000;

/// Makes guessing passwords and codes slow: each wrong try from an address
/// doubles the wait for its next one, and many wrong tries from different
/// addresses make everyone wait. Devices that are signed in are not affected.
///
/// A try counts as wrong before it is checked, so sending many at once doesn't
/// help; [`Self::succeeded`] takes it back.
#[derive(Default)]
pub struct Attempts(Mutex<(Tries, HashMap<String, Tries>)>);

#[derive(Default, Clone, Copy)]
struct Tries {
    count: u32,
    last: i64,
    wait_until: i64,
}

impl Tries {
    fn add(&mut self, now: i64, free: u32, longest: i64) {
        if now - self.last > FORGOTTEN {
            self.count = 0;
        }
        self.count = self.count.saturating_add(1);
        self.last = now;
        if self.count > free {
            let doubled = SECOND.checked_shl((self.count - free - 1).min(20)).unwrap_or(longest);
            self.wait_until = now + doubled.min(longest);
        }
    }
}

impl Attempts {
    /// Start a try. The error is how many ms to wait first.
    pub fn start(&self, ip: IpAddr, now: i64) -> Result<(), u64> {
        let mut tries = self.0.lock().unwrap();
        let (all, by_address) = &mut *tries;
        let key = address_key(ip);
        let known = by_address.get(&key).copied().unwrap_or_default();
        let wait = known.wait_until.max(all.wait_until) - now;
        if wait > 0 {
            return Err(wait as u64);
        }
        if by_address.len() >= MANY {
            by_address.retain(|_, tries| now - tries.last <= FORGOTTEN);
        }
        by_address.entry(key).or_default().add(now, FREE, LONGEST);
        all.add(now, FREE_FOR_ALL, LONGEST_FOR_ALL);
        Ok(())
    }

    pub fn succeeded(&self, ip: IpAddr) {
        let mut tries = self.0.lock().unwrap();
        tries.1.remove(&address_key(ip));
        tries.0 = Tries::default();
    }
}

/// One IPv6 customer usually has a whole /64, so that counts as one address.
fn address_key(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(ip) => format!("address {ip}"),
        IpAddr::V6(ip) => format!("address {:x?}", &ip.segments()[..4]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn passwords_verify() {
        let hash = hash_password("correct horse".into()).await.unwrap();
        assert!(hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(verify_password("correct horse".into(), Some(hash.clone())).await.unwrap());
        assert!(!verify_password("wrong".into(), Some(hash)).await.unwrap());
        assert!(!verify_password("nobody".into(), None).await.unwrap());
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn each_wrong_try_doubles_the_wait() {
        let attempts = Attempts::default();
        let ann = ip("192.168.1.2");
        for _ in 0..FREE {
            attempts.start(ann, 0).unwrap();
        }
        attempts.start(ann, 0).unwrap();
        assert_eq!(attempts.start(ann, 1), Err(999));
        attempts.start(ann, 1000).unwrap();
        assert_eq!(attempts.start(ann, 1000), Err(2000));
        // Others are not held up, and a right try clears the count.
        attempts.start(ip("192.168.1.3"), 1000).unwrap();
        attempts.start(ann, 3000).unwrap();
        attempts.succeeded(ann);
        attempts.start(ann, 3000).unwrap();

        let mut now = 0;
        for _ in 0..40 {
            if let Err(wait) = attempts.start(ann, now) {
                now += wait as i64;
                attempts.start(ann, now).unwrap();
            }
        }
        assert_eq!(attempts.0.lock().unwrap().1[&address_key(ann)].wait_until - now, LONGEST);
    }

    #[test]
    fn many_addresses_together_are_slowed_too() {
        let attempts = Attempts::default();
        for i in 0..=FREE_FOR_ALL {
            attempts.start(ip(&format!("10.0.0.{i}")), 0).unwrap();
        }
        assert_eq!(attempts.start(ip("10.0.1.1"), 0), Err(1000));
        // One /64 is one address.
        assert_eq!(address_key(ip("2001:db8::1")), address_key(ip("2001:db8::2")));
        assert_ne!(address_key(ip("2001:db8::1")), address_key(ip("2001:db8:0:1::1")));
        assert_eq!(address_key(ip("::ffff:192.0.2.1")), address_key(ip("192.0.2.1")));
    }

    #[test]
    fn attempts_use_bounded_memory() {
        let attempts = Attempts::default();
        let mut now = 0;
        for i in 0..5000_u32 {
            let ip = IpAddr::from(i.to_be_bytes());
            if let Err(wait) = attempts.start(ip, now) {
                now += wait as i64;
                attempts.start(ip, now).unwrap();
            }
        }
        assert!(attempts.0.lock().unwrap().1.len() < 2 * MANY);
    }

    #[test]
    fn logins_are_normalized() {
        assert_eq!(normal_login(" Ann@Example.com ").unwrap(), "ann@example.com");
        for bad in ["", "a b", "<b>", "deleted:1", "ánn", &"a".repeat(65)] {
            assert!(normal_login(bad).is_none(), "{bad}");
        }
    }
}
