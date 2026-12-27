//! Sends notifications through a relay, for devices that only Apple or Google
//! can wake. It learns when something is sent, never what. The format is in
//! docs/notifications.md, "Relay on the wire".

use super::{FromServer, Mail, News};
use crate::control::Control;
use crate::{crypto, net, now_ms, tls};
use anyhow::{Context, Result, anyhow, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::future::join_all;
use http_body_util::{BodyExt, Full, Limited};
use hyper::StatusCode;
use hyper::header;
use hyper_util::rt::TokioIo;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::agreement::{self, ECDH_P256};
use ring::hkdf;
use ring::rand::SystemRandom;
use ring::signature::Ed25519KeyPair;
use rustls::RootCertStore;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{Instant, timeout};
use url::Url;

/// For each step of a request.
const PATIENCE: Duration = Duration::from_secs(10);
const FIRST_WAIT: Duration = Duration::from_secs(10);
const LONGEST_WAIT: Duration = Duration::from_secs(15 * 60);
/// Every text is filled up to this, so its length says nothing.
const TEXT_LENGTH: usize = 2048;
/// An uncompressed P-256 point.
const POINT: usize = 65;
/// Longer than any address our relay makes.
const LONGEST_ADDRESS: usize = 1500;

/// A device that is reached through a relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relayed {
    pub id: String,
    pub relay: String,
    pub address: String,
    pub public_key: String,
}

/// Who sends.
pub struct Sender<'a> {
    pub server_id: &'a str,
    pub key: &'a Ed25519KeyPair,
}

pub struct Relay {
    roots: Arc<RootCertStore>,
    /// Relays in the home network are allowed too.
    local: bool,
    /// Subscriptions whose relay takes nothing.
    failing: Mutex<HashMap<String, Failing>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failing {
    /// In ms since 1970.
    pub since: i64,
    /// The relay doesn't want this server. Nothing more is sent until the
    /// device subscribes again.
    pub banned: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Taken,
    /// The relay will never take this one.
    Refused,
    /// The device's address is dead.
    Gone,
    /// The relay doesn't want this server.
    Banned,
    Later(Option<Duration>),
}

impl Relay {
    pub fn new(roots: RootCertStore, local: bool) -> Relay {
        Relay { roots: Arc::new(roots), local, failing: Mutex::default() }
    }

    /// Whether a device may name this relay, address and key.
    pub async fn accepts(&self, relay: &str, address: &str, public_key: &str) -> bool {
        let safe = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
        let Ok(url) = relay_url(relay) else { return false };
        if address.is_empty() || address.len() > LONGEST_ADDRESS || !address.bytes().all(safe) || point(public_key).is_err() {
            return false;
        }
        // One that can't be looked up now may be there later.
        !matches!(self.addresses(&url).await, Ok(found) if found.is_empty())
    }

    /// Whether this subscription's relay takes nothing.
    pub fn failing(&self, id: &str) -> Option<Failing> {
        self.failing.lock().unwrap().get(id).copied()
    }

    /// The device has subscribed anew, or the relay takes something again.
    pub fn forget(&self, id: &str) {
        self.failing.lock().unwrap().remove(id);
    }

    /// Where the relay is, without what may not be asked: a device must not be
    /// able to make the server knock on doors in the home network.
    async fn addresses(&self, relay: &Url) -> Result<Vec<SocketAddr>> {
        let host = relay.host_str().context("no host")?.trim_matches(['[', ']']);
        let port = relay.port_or_known_default().context("no port")?;
        let found = timeout(PATIENCE, tokio::net::lookup_host((host, port))).await??;
        Ok(found.filter(|address| self.local || is_public(address)).collect())
    }

    /// Send what waits for these devices until the server stops.
    pub async fn follow(
        &self,
        control: &Control,
        sender: &Sender<'_>,
        mut news: watch::Receiver<()>,
        mut stop: watch::Receiver<bool>,
    ) {
        // By the device's address, so a new one is tried at once.
        let mut waits: HashMap<String, (Instant, u32)> = HashMap::new();
        loop {
            news.borrow_and_update();
            let all = control.relayed().unwrap_or_else(|error| {
                tracing::error!("can't read who gets notifications: {error:#}");
                Vec::new()
            });
            waits.retain(|address, _| all.iter().any(|to| to.address == *address));
            let now = Instant::now();
            let banned = |to: &Relayed| self.failing(&to.id).is_some_and(|failing| failing.banned);
            let due = all.iter().filter(|to| !banned(to) && waits.get(&to.address).is_none_or(|(until, _)| *until <= now));
            // Side by side: one slow relay must not hold up another's.
            let round = join_all(due.map(|to| async move { (to, self.send_waiting(control, sender, to).await) }));
            let done = tokio::select! {
                () = net::stopping(&mut stop) => return,
                done = round => done,
            };
            for (to, result) in done {
                let wait = result.unwrap_or_else(|error| {
                    tracing::warn!("a relay didn't take a notification: {error:#}");
                    Some(None)
                });
                match wait {
                    None => drop(waits.remove(&to.address)),
                    Some(asked) => {
                        let (_, times) = waits.get(&to.address).copied().unwrap_or((now, 0));
                        let own = FIRST_WAIT.saturating_mul(1 << times.min(10)).min(LONGEST_WAIT);
                        let wait = asked.unwrap_or(own).clamp(Duration::from_secs(1), LONGEST_WAIT);
                        waits.insert(to.address.clone(), (Instant::now() + wait, times + 1));
                        self.failing
                            .lock()
                            .unwrap()
                            .entry(to.id.clone())
                            .or_insert_with(|| Failing { since: now_ms(), banned: false });
                    }
                }
            }
            self.failing.lock().unwrap().retain(|id, _| all.iter().any(|to| to.id == *id));
            let next = waits.values().map(|(until, _)| *until).min();
            tokio::select! {
                () = net::stopping(&mut stop) => return,
                () = async { tokio::time::sleep_until(next.unwrap()).await }, if next.is_some() => {}
                changed = news.changed() => if changed.is_err() { return },
            }
        }
    }

    /// `None` when nothing waits any more, otherwise how long to wait, if the
    /// relay said so.
    async fn send_waiting(&self, control: &Control, sender: &Sender<'_>, to: &Relayed) -> Result<Option<Option<Duration>>> {
        loop {
            // The relay takes only so many a minute, and nobody reads 50 at once.
            control.condense(&to.id, now_ms())?;
            let waiting = control.waiting(&to.id, 0, now_ms())?;
            if waiting.is_empty() {
                return Ok(None);
            }
            for message in waiting {
                match self.push(sender, to, &message).await? {
                    Outcome::Taken => self.forget(&to.id),
                    Outcome::Refused => tracing::error!("a relay refused a notification for good"),
                    Outcome::Gone => {
                        control.unreachable(&to.id, &to.address)?;
                        return Ok(None);
                    }
                    Outcome::Banned => {
                        tracing::warn!("a relay has banned this server; its devices can choose the direct way");
                        let mut failing = self.failing.lock().unwrap();
                        failing.entry(to.id.clone()).or_insert_with(|| Failing { since: now_ms(), banned: true }).banned = true;
                        return Ok(None);
                    }
                    Outcome::Later(wait) => return Ok(Some(wait)),
                }
                control.acknowledge(&to.id, message.cursor().unwrap_or(0), now_ms())?;
            }
        }
    }

    async fn push(&self, sender: &Sender<'_>, to: &Relayed, message: &FromServer) -> Result<Outcome> {
        let url = relay_url(&to.relay)?;
        let ciphertext = seal(&point(&to.public_key)?, &text(sender.server_id, &to.id, message)?)?;
        let (kind, name) = match message {
            FromServer::Show { key, .. } => ("mail", key.clone()),
            FromServer::Clear { cursor, .. } => ("clear", format!("clear {cursor}")),
            FromServer::Test { .. } => ("test", "test".into()),
            _ => ("mail", "more".into()),
        };
        let body = json!({
            "address": to.address,
            "serverKey": crypto::hex(ring::signature::KeyPair::public_key(sender.key).as_ref()),
            "at": now_ms(),
            "id": crypto::hex(&crypto::sha256(format!("{}\n{name}", to.id).as_bytes())[..16]),
            "kind": kind,
            "ciphertext": URL_SAFE_NO_PAD.encode(ciphertext),
        });
        let body = body.to_string();
        let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
        // With the host, so a relay can't pass the request on to another.
        let signature = sender.key.sign(format!("slim-relay-push-1\n{host}\n{body}").as_bytes());
        let request = hyper::Request::post("/v1/push")
            .header(header::HOST, host)
            .header(header::USER_AGENT, "slim-email-server")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONNECTION, "close")
            .header("slim-signature", crypto::hex(signature.as_ref()))
            .body(Full::new(bytes::Bytes::from(body)))?;
        let (status, answer) = self.post(&url, request).await?;
        Ok(outcome(status, &answer))
    }

    async fn post(&self, relay: &Url, request: hyper::Request<Full<bytes::Bytes>>) -> Result<(StatusCode, Value)> {
        let mut stream = Err(anyhow!("its address isn't allowed"));
        for address in self.addresses(relay).await? {
            stream = match timeout(PATIENCE, TcpStream::connect(address)).await {
                Ok(connected) => connected.context("it can't be reached"),
                Err(_) => Err(anyhow!("it doesn't answer")),
            };
            if stream.is_ok() {
                break;
            }
        }
        let host = relay.host_str().context("no host")?.trim_matches(['[', ']']);
        let name = rustls::pki_types::ServerName::try_from(host.to_string())?;
        let stream = timeout(PATIENCE, tls::client(self.roots.clone()).connect(name, stream?)).await??;
        let (mut requests, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let connection = tokio::spawn(connection);
        let answer = timeout(PATIENCE, async {
            let answer = requests.send_request(request).await?;
            let status = answer.status();
            let body = Limited::new(answer.into_body(), 4096).collect().await.map_err(|_| anyhow!("its answer is too long"))?;
            anyhow::Ok((status, serde_json::from_slice(&body.to_bytes()).unwrap_or(Value::Null)))
        });
        let answer = answer.await;
        connection.abort();
        answer?
    }
}

/// Only an https address with nothing after the host.
fn relay_url(text: &str) -> Result<Url> {
    let url = Url::parse(text)?;
    ensure!(url.scheme() == "https" && url.host().is_some(), "not an https address");
    ensure!(url.path() == "/" && url.query().is_none() && url.fragment().is_none(), "more than a host");
    ensure!(url.username().is_empty() && url.password().is_none(), "with a user name");
    Ok(url)
}

fn is_public(address: &SocketAddr) -> bool {
    let ip = address.ip().to_canonical();
    let nowhere = ip.is_unspecified() || ip.is_multicast() || matches!(ip, std::net::IpAddr::V4(ip) if ip.is_broadcast());
    !nowhere && !net::is_near(ip)
}

/// Only the relay's own words end anything: an error page of its host, when a
/// daily limit is used up for example, means to try again later.
fn outcome(status: StatusCode, answer: &Value) -> Outcome {
    match (status.as_u16(), answer["code"].as_str().unwrap_or_default()) {
        // 409: our last try arrived, only its answer didn't.
        (204, _) | (409, "repeated") => Outcome::Taken,
        (403, "wrong_address") | (410, "gone") => Outcome::Gone,
        (403, "banned") => Outcome::Banned,
        (400, "invalid") | (413, "too_large") => Outcome::Refused,
        // A redirect is not followed.
        _ => Outcome::Later(answer["retryAfterMs"].as_u64().map(Duration::from_millis)),
    }
}

fn point(text: &str) -> Result<[u8; POINT]> {
    let point: [u8; POINT] = URL_SAFE_NO_PAD.decode(text)?.try_into().map_err(|_| anyhow!("not an uncompressed P-256 point"))?;
    ensure!(point[0] == 4, "not an uncompressed P-256 point");
    Ok(point)
}

/// What the device reads, always equally long.
fn text(server_id: &str, id: &str, message: &FromServer) -> Result<Vec<u8>> {
    let mut message = message.clone();
    loop {
        let mut text = json!({ "server": server_id, "subscription": id, "message": message }).to_string().into_bytes();
        if text.len() <= TEXT_LENGTH {
            text.resize(TEXT_LENGTH, b' ');
            return Ok(text);
        }
        match &mut message {
            // Emoji take four bytes each.
            FromServer::Show { body: Some(body), .. } if !body.is_empty() => {
                let shorter = body.chars().count() / 2;
                *body = body.chars().take(shorter).collect();
            }
            // Many that were read at once.
            FromServer::Clear { keys, .. } if keys.len() > 1 => keys.truncate(keys.len() / 2),
            _ => anyhow::bail!("a notification is too long"),
        }
    }
}

/// Encrypt for the holder of `public_key`, with a key used only once.
fn seal(public_key: &[u8; POINT], text: &[u8]) -> Result<Vec<u8>> {
    let failed = |_| anyhow!("can't encrypt for this device");
    let own = agreement::EphemeralPrivateKey::generate(&ECDH_P256, &SystemRandom::new()).map_err(failed)?;
    let mut sealed = own.compute_public_key().map_err(failed)?.as_ref().to_vec();
    let salt = [&sealed[..], public_key].concat();
    let peer = agreement::UnparsedPublicKey::new(&ECDH_P256, public_key);
    let key = agreement::agree_ephemeral(own, &peer, |secret| message_key(&salt, secret)).map_err(failed)?;
    let mut text = text.to_vec();
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key([0; NONCE_LEN]), Aad::empty(), &mut text).map_err(failed)?;
    sealed.append(&mut text);
    Ok(sealed)
}

fn message_key(salt: &[u8], secret: &[u8]) -> LessSafeKey {
    let root = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(secret);
    let key = root.expand(&[b"slim-notification-1"], &AES_256_GCM).expect("the length fits");
    LessSafeKey::new(UnboundKey::from(key))
}

/// How the engine says it.
impl From<comail_core::Announced> for News {
    fn from(what: comail_core::Announced) -> News {
        use comail_core::Announced;
        macro_rules! mail {
            ($mail:expr) => {{
                let mail = $mail;
                Mail {
                    account: mail.account,
                    thread: mail.thread,
                    message: mail.message,
                    sender: mail.sender,
                    subject: mail.subject,
                    excerpt: mail.excerpt,
                    at: mail.at,
                    tab: mail.tab,
                    shared: mail.shared,
                }
            }};
        }
        match what {
            Announced::New(mail) => News::Message(mail!(mail)),
            Announced::Missed { mails } => News::Missed { mails: mails.into_iter().map(|mail| mail!(mail)).collect() },
            Announced::Moved { tab, shared, messages } => News::Moved { tab, shared, messages },
            Announced::Gone { messages } => News::Gone { messages },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Scope, Show, Subscribe, Transport};
    use super::*;
    use crate::control::CodeKind;
    use crate::control::tests::open;
    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use ring::signature::{ED25519, KeyPair, UnparsedPublicKey};
    use std::collections::VecDeque;

    /// What the phone does. Its key works once here, which is enough.
    fn unseal(own: agreement::EphemeralPrivateKey, public_key: &[u8], sealed: &[u8]) -> Value {
        let (point, rest) = sealed.split_at(POINT);
        let salt = [point, public_key].concat();
        let peer = agreement::UnparsedPublicKey::new(&ECDH_P256, point);
        let key = agreement::agree_ephemeral(own, &peer, |secret| message_key(&salt, secret)).unwrap();
        let mut rest = rest.to_vec();
        let text = key.open_in_place(Nonce::assume_unique_for_key([0; NONCE_LEN]), Aad::empty(), &mut rest).unwrap();
        assert_eq!(text.len(), TEXT_LENGTH);
        serde_json::from_slice(text).unwrap()
    }

    fn phone() -> (agreement::EphemeralPrivateKey, String) {
        let own = agreement::EphemeralPrivateKey::generate(&ECDH_P256, &SystemRandom::new()).unwrap();
        let public = URL_SAFE_NO_PAD.encode(own.compute_public_key().unwrap());
        (own, public)
    }

    fn mail(message: i64) -> News {
        let (sender, subject, excerpt) = ("Bob".into(), "Lunch".into(), "At noon?".into());
        News::Message(Mail {
            account: 1,
            thread: 7,
            message,
            sender,
            subject,
            excerpt,
            at: 5,
            tab: "important".into(),
            shared: true,
        })
    }

    /// The example that the apps are tested with too.
    #[test]
    fn the_worked_example_is_made_the_same_way() {
        let example: Value = serde_json::from_str(include_str!("../../relay/test/vector.json")).unwrap();
        let part = |name: &str| URL_SAFE_NO_PAD.decode(example[name].as_str().unwrap()).unwrap();
        // ring takes no given private key, so the secret itself is in there.
        let (sealed, secret) = (part("ciphertext"), crypto::unhex(example["secret"].as_str().unwrap()).unwrap());
        let (point, rest) = sealed.split_at(POINT);
        let key = message_key(&[point, &part("publicKey")].concat(), &secret);
        let mut rest = rest.to_vec();
        let text = key.open_in_place(Nonce::assume_unique_for_key([0; NONCE_LEN]), Aad::empty(), &mut rest).unwrap();
        assert_eq!(String::from_utf8(text.to_vec()).unwrap().trim_end(), example["text"].as_str().unwrap());
    }

    #[test]
    fn every_text_is_equally_long() {
        let show = |body: &str| FromServer::Show {
            cursor: 1,
            key: "m1".into(),
            account: 1,
            thread: 1,
            message: 1,
            title: Some("🙂".repeat(100)),
            body: Some(body.into()),
            at: 1,
        };
        for body in ["", "short", &"🙂".repeat(400)] {
            assert_eq!(text("server", "id", &show(body)).unwrap().len(), TEXT_LENGTH);
        }
        let clear = FromServer::Clear { cursor: 1, keys: (0..1000).map(|id| format!("m{id}")).collect() };
        assert_eq!(text("server", "id", &clear).unwrap().len(), TEXT_LENGTH);
    }

    #[tokio::test]
    async fn only_public_https_relays_are_accepted() {
        let (_, key) = phone();
        let (relay, home) = (Relay::new(RootCertStore::empty(), false), Relay::new(RootCertStore::empty(), true));
        // Addresses, so nothing is looked up.
        assert!(relay.accepts("https://203.0.113.7", "abc", &key).await);
        for bad in [
            "http://203.0.113.7",
            "https://203.0.113.7/x",
            "https://a:b@203.0.113.7",
            "https://192.168.1.1",
            "https://127.0.0.1",
            "https://0.0.0.0",
            "https://[::1]",
            "https://[::ffff:10.0.0.1]",
            "x",
        ] {
            assert!(!relay.accepts(bad, "abc", &key).await, "{bad}");
        }
        assert!(home.accepts("https://192.168.1.1:8443", "abc", &key).await);
        for (address, key) in [("", &*key), ("a b", &*key), (&"a".repeat(1501), &*key), ("abc", "AAAA"), ("abc", "")] {
            assert!(!relay.accepts("https://203.0.113.7", address, key).await, "{address} {key}");
        }
    }

    #[test]
    fn answers_mean_what_the_guide_says() {
        let of = |status: u16, code: &str| {
            outcome(StatusCode::from_u16(status).unwrap(), &json!({ "code": code, "retryAfterMs": 7000 }))
        };
        assert_eq!([of(204, ""), of(409, "repeated")], [Outcome::Taken, Outcome::Taken]);
        assert_eq!([of(403, "wrong_address"), of(410, "gone")], [Outcome::Gone, Outcome::Gone]);
        assert_eq!(of(403, "banned"), Outcome::Banned);
        assert_eq!([of(400, "invalid"), of(413, "too_large")], [Outcome::Refused, Outcome::Refused]);
        let later = Outcome::Later(Some(Duration::from_secs(7)));
        for (status, code) in
            [(302, ""), (401, "bad_time"), (404, "not_offered"), (429, "too_many_attempts"), (503, "unavailable")]
        {
            assert_eq!(of(status, code), later, "{status}");
        }
        // A page of the relay's host, not an answer of the relay.
        for status in [200, 400, 403, 409, 410, 413, 429, 502] {
            assert_eq!(outcome(StatusCode::from_u16(status).unwrap(), &Value::Null), Outcome::Later(None), "{status}");
        }
    }

    /// A relay on this machine that answers as told and keeps what it got.
    #[derive(Default)]
    struct Fake {
        answers: Mutex<VecDeque<u16>>,
        got: Mutex<Vec<(HeaderMap, String)>>,
    }

    async fn answer(State(fake): State<Arc<Fake>>, headers: HeaderMap, body: String) -> impl IntoResponse {
        fake.got.lock().unwrap().push((headers, body));
        let status = fake.answers.lock().unwrap().pop_front().unwrap_or(204);
        let code = match status {
            403 => "banned",
            410 => "gone",
            _ => "unavailable",
        };
        let body = if status == 204 { String::new() } else { json!({ "code": code, "retryAfterMs": 1000 }).to_string() };
        (StatusCode::from_u16(status).unwrap(), body)
    }

    #[tokio::test]
    async fn mail_goes_through_a_relay_signed_sealed_and_until_it_is_taken() {
        let (_dir, control) = open();
        let (code, _) = control.create_code(CodeKind::Setup, None, now_ms()).unwrap();
        let device = control.set_up(&code, "ann", "h", "recovery", "Phone", now_ms()).unwrap().unwrap().id;
        let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(made.cert.der().clone()).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![made.cert.der().clone()], key.into())
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("localhost:{}", listener.local_addr().unwrap().port());
        let (fake, stop) = (Arc::new(Fake::default()), watch::channel(false).0);
        let router = axum::Router::new().route("/v1/push", axum::routing::post(answer)).with_state(fake.clone());
        tokio::spawn(net::serve(listener, Some(Arc::new(config).into()), router, false, stop.subscribe()));

        let (own, public_key) = phone();
        let wanted = |address: &str| Subscribe {
            transport: Transport::Relay,
            platform: "ios".into(),
            public_key: Some(public_key.clone()),
            relay: Some(format!("https://{host}")),
            relay_address: Some(address.into()),
            show: Show::Full,
            accounts: None,
            scope: Scope::Shared,
            tabs: None,
        };
        let (id, ..) = control.subscribe(&device, &wanted("first"), now_ms()).unwrap();
        control.announce(&[mail(1), mail(2)], &[], now_ms()).unwrap();
        // The first try fails and is repeated; later the device is gone.
        fake.answers.lock().unwrap().extend([503, 204, 204, 410]);
        let signing = control.signing_key().unwrap();
        let sender = Sender { server_id: "s1", key: &signing };
        let (relay, news) = (Relay::new(roots.clone(), true), watch::channel(()).0);
        let until = async |count: usize| {
            for _ in 0..200 {
                if fake.got.lock().unwrap().len() >= count {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("only {} came", fake.got.lock().unwrap().len());
        };
        let watching = async {
            until(1).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(relay.failing(&id).is_some_and(|failing| !failing.banned));
            until(3).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(relay.failing(&id), None);
            assert!(control.waiting(&id, 0, now_ms()).unwrap().is_empty());
            control.announce(&[mail(3)], &[], now_ms()).unwrap();
            news.send_replace(());
            until(4).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(control.relayed().unwrap().is_empty(), "it is gone");

            // Banned: nothing more is sent, but the subscription stays.
            fake.answers.lock().unwrap().push_back(403);
            let (id, ..) = control.subscribe(&device, &wanted("second"), now_ms()).unwrap();
            control.announce(&[mail(4)], &[], now_ms()).unwrap();
            news.send_replace(());
            until(5).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(relay.failing(&id).unwrap().banned);
            control.announce(&[mail(5)], &[], now_ms()).unwrap();
            news.send_replace(());
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(fake.got.lock().unwrap().len(), 5);
            assert_eq!(control.relayed().unwrap().len(), 1);
            // The device subscribes again, and the ban is over.
            relay.forget(&id);
            news.send_replace(());
            until(7).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(relay.failing(&id), None);
            assert!(control.waiting(&id, 0, now_ms()).unwrap().is_empty());
        };
        tokio::select! {
            () = relay.follow(&control, &sender, news.subscribe(), stop.subscribe()) => panic!("it ended"),
            () = watching => {}
        }

        let got = std::mem::take(&mut *fake.got.lock().unwrap());
        let bodies: Vec<Value> = got.iter().map(|(_, body)| serde_json::from_str(body).unwrap()).collect();
        // The same message has the same id, another one another.
        assert_eq!((&bodies[0]["id"], &bodies[0]["kind"]), (&bodies[1]["id"], &json!("mail")));
        assert_ne!(bodies[1]["id"], bodies[2]["id"]);
        for (headers, body) in got.iter() {
            let signature = crypto::unhex(headers["slim-signature"].to_str().unwrap()).unwrap();
            let signed = format!("slim-relay-push-1\n{host}\n{body}");
            UnparsedPublicKey::new(&ED25519, signing.public_key()).verify(signed.as_bytes(), &signature).unwrap();
            for secret in ["Bob", "Lunch", "noon", "s1\"", &id] {
                assert!(!body.contains(secret), "{secret}");
            }
        }
        let sealed = URL_SAFE_NO_PAD.decode(bodies[1]["ciphertext"].as_str().unwrap()).unwrap();
        let opened = unseal(own, &URL_SAFE_NO_PAD.decode(&public_key).unwrap(), &sealed);
        assert_eq!((&opened["server"], &opened["subscription"]), (&json!("s1"), &json!(id)));
        assert_eq!(opened["message"]["body"], "Lunch\nAt noon?");

        // Only certificates from an authority count.
        let stranger = Relay::new(RootCertStore::empty(), true);
        let to = Relayed { id, relay: format!("https://{host}"), address: "a".into(), public_key };
        assert!(stranger.push(&sender, &to, &FromServer::Test { cursor: 1 }).await.is_err());
    }

    #[test]
    fn an_address_that_died_doesnt_end_a_newer_one() {
        let (_dir, control) = open();
        let (code, _) = control.create_code(CodeKind::Setup, None, 0).unwrap();
        let device = control.set_up(&code, "ann", "h", "recovery", "Phone", 0).unwrap().unwrap().id;
        let wanted = |transport, address: &str| Subscribe {
            transport,
            platform: "ios".into(),
            public_key: Some("k".into()),
            relay: Some("https://relay.example".into()),
            relay_address: Some(address.into()),
            show: Show::Full,
            accounts: None,
            scope: Scope::Shared,
            tabs: None,
        };
        let (id, token, _) = control.subscribe(&device, &wanted(Transport::Relay, "new"), 1).unwrap();
        control.unreachable(&id, "old").unwrap();
        assert_eq!(control.relayed().unwrap()[0].address, "new");
        assert!(control.subscriber(&token, 2).unwrap().is_none(), "it opens no stream");
        // Back to the stream: what waits stays.
        control.announce(&[mail(1)], &[], 3).unwrap();
        let (again, token, _) = control.subscribe(&device, &wanted(Transport::Socket, "new"), 4).unwrap();
        assert_eq!((again, control.relayed().unwrap().len()), (id.clone(), 0));
        assert!(control.subscriber(&token, 5).unwrap().is_some());
        assert_eq!(control.waiting(&id, 0, 5).unwrap().len(), 1);
        control.unreachable(&id, "x").unwrap();
        assert!(control.subscription(&device).unwrap().is_some());
    }
}
