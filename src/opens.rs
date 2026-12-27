//! The opens address: a tiny image that sent messages can carry, served to
//! anyone on the internet, and nothing else.
//!
//! It has a listener of its own on this machine's loopback address. A tunnel or
//! web server with a certificate from an authority stands in front of it, so
//! opening it to the world opens nothing of the main port. Every request for an
//! image gets the same answer, before anything looks at its token.

use crate::crypto;
use crate::net::Peer;
use crate::tls;
use anyhow::Result;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use comail_protocol::opens::{IMAGE, OpensCheck, OpensResult, image_url, is_token};
use http_body_util::{BodyExt, Empty, Limited};
use hyper_util::rt::TokioIo;
use rustls::RootCertStore;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use url::Url;

/// Opens written down in a minute, from one address and in all. Mail services
/// fetch images for many people from few addresses. Beyond this the image is
/// still served, and the open is lost.
const MOST_PER_ADDRESS: u32 = 120;
const MOST_IN_ALL: u32 = 3000;
const MINUTE: Duration = Duration::from_secs(60);
/// Opens that wait to be written down.
const MOST_WAITING: usize = 1024;
/// For each step of the check.
const PATIENCE: Duration = Duration::from_secs(10);

/// A token and when its image was asked for (ms since 1970).
pub type Open = (String, i64);

pub struct Opens {
    address: Url,
    /// The images are served by [`router`], not by something in front of it.
    here: bool,
    waiting: mpsc::Sender<Open>,
    recent: Mutex<Recent>,
    /// The token of a running check, and whom to tell when it is asked for.
    expected: Mutex<Option<(String, oneshot::Sender<()>)>>,
    checking: tokio::sync::Mutex<()>,
    roots: Arc<RootCertStore>,
}

impl Opens {
    /// Also returns where the opens come out.
    pub fn new(address: Url, here: bool, roots: RootCertStore) -> (Arc<Opens>, mpsc::Receiver<Open>) {
        let (waiting, opens) = mpsc::channel(MOST_WAITING);
        let opens_address = Opens {
            address,
            here,
            waiting,
            recent: Mutex::new(Recent::new()),
            expected: Mutex::default(),
            checking: Default::default(),
            roots: Arc::new(roots),
        };
        (Arc::new(opens_address), opens)
    }

    /// Take note of a request. It costs the same whether the token exists,
    /// because nothing here knows that.
    fn note(&self, token: &str, ip: IpAddr) {
        if !is_token(token) {
            return;
        }
        let mut expected = self.expected.lock().unwrap();
        if let Some((_, tell)) = expected.take_if(|(check, _)| check == token) {
            let _ = tell.send(());
            return;
        }
        drop(expected);
        if self.recent.lock().unwrap().allows(ip, Instant::now()) {
            // Full: losing an open is better than waiting.
            let _ = self.waiting.try_send((token.to_string(), crate::now_ms()));
        }
    }

    /// Ask our own public address for an image, as a mail app would. `None`
    /// while another check runs.
    pub async fn check(&self) -> Option<OpensCheck> {
        let _alone = self.checking.try_lock().ok()?;
        let token = crypto::random_id();
        let (tell, told) = oneshot::channel();
        *self.expected.lock().unwrap() = Some((token.clone(), tell));
        let mut result = fetch(&self.address, &token, self.roots.clone()).await;
        // The right image, but did it come from here?
        if result == OpensResult::Works && self.here && !matches!(tokio::time::timeout(PATIENCE, told).await, Ok(Ok(()))) {
            result = OpensResult::OtherAnswer;
        }
        *self.expected.lock().unwrap() = None;
        Some(OpensCheck { address: Some(base(&self.address).to_string()), result })
    }
}

fn base(address: &Url) -> &str {
    address.as_str().trim_end_matches('/')
}

/// Everything the listener answers.
pub fn router(opens: Arc<Opens>) -> Router {
    Router::new().fallback(answer).with_state(opens)
}

async fn answer(State(opens): State<Arc<Opens>>, request: Request) -> Response {
    let token = request.uri().path().strip_prefix("/o/").and_then(|name| name.strip_suffix(".gif"));
    let token = token.filter(|token| !token.contains('/') && matches!(*request.method(), Method::GET | Method::HEAD));
    let Some(token) = token else { return StatusCode::NOT_FOUND.into_response() };
    opens.note(token, sender(&request));
    let headers = [
        (header::CONTENT_TYPE, "image/gif"),
        (
            header::CONTENT_LENGTH,
            const {
                assert!(IMAGE.len() == 43);
                "43"
            },
        ),
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    (headers, &IMAGE[..]).into_response()
}

/// Only used to count requests, and forgotten within a minute. The program in
/// front adds the address it saw at the end; anyone can write what is before.
fn sender(request: &Request) -> IpAddr {
    let forwarded = request.headers().get_all("x-forwarded-for").iter().next_back();
    let forwarded = forwarded.and_then(|value| value.to_str().ok()?.rsplit(',').next()?.trim().parse().ok());
    let peer = request.extensions().get::<Peer>().map(|peer| peer.0);
    forwarded.or(peer).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

/// How many opens each address had in the current minute.
struct Recent {
    since: Instant,
    all: u32,
    by_address: HashMap<IpAddr, u32>,
}

impl Recent {
    fn new() -> Recent {
        Recent { since: Instant::now(), all: 0, by_address: HashMap::new() }
    }

    fn allows(&mut self, ip: IpAddr, now: Instant) -> bool {
        if now.duration_since(self.since) >= MINUTE {
            *self = Recent { since: now, all: 0, by_address: HashMap::new() };
        }
        // The map can't outgrow this.
        if self.all >= MOST_IN_ALL {
            return false;
        }
        let ip = match ip.to_canonical() {
            // One customer has a whole network of these.
            IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from(u128::from(ip) & (u128::MAX << 64))),
            ip => ip,
        };
        let count = self.by_address.entry(ip).or_default();
        if *count >= MOST_PER_ADDRESS {
            return false;
        }
        *count += 1;
        self.all += 1;
        true
    }

    /// Don't keep addresses when nobody asks any more.
    fn forget(&mut self, now: Instant) {
        if now.duration_since(self.since) >= MINUTE {
            *self = Recent { since: now, all: 0, by_address: HashMap::new() };
        }
    }
}

/// Hand opens to `record` until the server stops.
pub async fn hand_over<F: Future<Output = Result<()>>>(
    opens: Arc<Opens>,
    mut waiting: mpsc::Receiver<Open>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    record: impl Fn(Open) -> F,
) {
    let record = async |open| {
        if let Err(error) = record(open).await {
            tracing::error!("can't write down that a message was opened: {error:#}");
        }
    };
    let mut minute = tokio::time::interval(MINUTE);
    loop {
        tokio::select! {
            () = crate::net::stopping(&mut stop) => break,
            _ = minute.tick() => opens.recent.lock().unwrap().forget(Instant::now()),
            Some(open) = waiting.recv() => record(open).await,
        }
    }
    let rest = async {
        while let Ok(open) = waiting.try_recv() {
            record(open).await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), rest).await;
}

/// Get one image from `address`, and only from there: no redirect is followed,
/// and nothing of the answer is passed on.
async fn fetch(address: &Url, token: &str, roots: Arc<RootCertStore>) -> OpensResult {
    let (Some(host), Some(port)) = (address.host_str(), address.port_or_known_default()) else {
        return OpensResult::NotReachable;
    };
    // An IPv6 address stands in brackets in a URL.
    let host = host.trim_matches(['[', ']']);
    let connect = tokio::time::timeout(PATIENCE, TcpStream::connect((host, port)));
    let Ok(Ok(stream)) = connect.await else { return OpensResult::NotReachable };

    let Ok(name) = rustls::pki_types::ServerName::try_from(host.to_string()) else { return OpensResult::NotReachable };
    let stream = match tokio::time::timeout(PATIENCE, tls::client(roots).connect(name, stream)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return tls_problem(&error),
        Err(_) => return OpensResult::NotReachable,
    };
    match tokio::time::timeout(PATIENCE, get(stream, address, token)).await {
        Ok(Ok(true)) => OpensResult::Works,
        _ => OpensResult::OtherAnswer,
    }
}

fn tls_problem(error: &std::io::Error) -> OpensResult {
    match error.get_ref().and_then(|error| error.downcast_ref::<rustls::Error>()) {
        // An alert mostly means: no certificate for this name.
        Some(rustls::Error::InvalidCertificate(_) | rustls::Error::AlertReceived(_)) => OpensResult::WrongCertificate,
        Some(_) => OpensResult::OtherAnswer,
        None => OpensResult::NotReachable,
    }
}

/// Whether the answer is the image.
async fn get(stream: tokio_rustls::client::TlsStream<TcpStream>, address: &Url, token: &str) -> Result<bool> {
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    let connection = tokio::spawn(connection);
    let url = Url::parse(&image_url(base(address), token))?;
    let host = &address[url::Position::BeforeHost..url::Position::AfterPort];
    let request = hyper::Request::get(url.path())
        .header(header::HOST, host)
        .header(header::USER_AGENT, "slim-email-server")
        .header(header::CONNECTION, "close")
        .body(Empty::<bytes::Bytes>::new())?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let body = Limited::new(response.into_body(), 1024).collect().await;
    connection.abort();
    let body = body.map_err(|_| anyhow::anyhow!("not the image"))?.to_bytes();
    Ok(status == StatusCode::OK && body[..] == IMAGE[..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::watch;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    /// A certificate for localhost that only `roots` trusts.
    fn certificate(name: &str) -> (tokio_rustls::TlsAcceptor, RootCertStore) {
        let made = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(made.cert.der().clone()).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![made.cert.der().clone()], key.into())
            .unwrap();
        (Arc::new(config).into(), roots)
    }

    struct Listening {
        opens: Arc<Opens>,
        waiting: mpsc::Receiver<Open>,
        port: u16,
        stop: watch::Sender<bool>,
    }

    /// The listener, with or without the certificate that would be in front.
    async fn listen(tls: Option<tokio_rustls::TlsAcceptor>, roots: RootCertStore) -> Listening {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (opens, waiting) = Opens::new(address(port), true, roots);
        let stop = watch::channel(false).0;
        tokio::spawn(net::serve(listener, tls, router(opens.clone()), false, stop.subscribe()));
        Listening { opens, waiting, port, stop }
    }

    fn address(port: u16) -> Url {
        format!("https://localhost:{port}/").parse().unwrap()
    }

    /// The whole answer, without its date.
    async fn ask(port: u16, request: &str) -> Vec<u8> {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(format!("{request} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        let date = answer.windows(6).position(|part| part.eq_ignore_ascii_case(b"\ndate:")).expect("a date") + 1;
        let end = date + answer[date..].iter().position(|byte| *byte == b'\n').unwrap();
        answer.drain(date..=end);
        answer
    }

    #[tokio::test]
    async fn only_the_image_is_there_and_every_token_gets_the_same() {
        let Listening { mut waiting, port, stop, .. } = listen(None, RootCertStore::empty()).await;
        let image = ask(port, &format!("GET /o/{TOKEN}.gif")).await;
        let text = String::from_utf8_lossy(&image).to_lowercase();
        assert!(text.starts_with("http/1.1 200 ok") && image.ends_with(IMAGE), "{text}");
        assert!(text.contains("cache-control: no-store") && text.contains("content-type: image/gif"));
        assert!(!text.contains("set-cookie") && !text.contains("\nserver:"), "{text}");
        for same in ["ffffffffffffffffffffffffffffffff", "x", "", "..", "%2e%2e%2fv1%2finfo", &TOKEN.to_uppercase()] {
            assert_eq!(ask(port, &format!("GET /o/{same}.gif")).await, image, "{same}");
        }
        let head = ask(port, &format!("HEAD /o/{TOKEN}.gif")).await;
        assert_eq!([&head[..], IMAGE].concat(), image);

        let nothing = ask(port, "GET /").await;
        assert!(nothing.starts_with(b"HTTP/1.1 404"));
        let image = format!("/o/{TOKEN}.gif");
        for other in [
            "GET /v1/info",
            "GET /v1/devices",
            "GET /o/",
            "GET /o/a/b.gif",
            &format!("GET /o/{TOKEN}"),
            &format!("GET /x{image}"),
            &format!("POST {image}"),
            &format!("DELETE {image}"),
            &format!("OPTIONS {image}"),
        ] {
            assert_eq!(ask(port, other).await, nothing, "{other}");
        }

        // Only what has a token's form is passed on, known or not.
        let mut tokens = Vec::new();
        while let Ok((token, _)) = waiting.try_recv() {
            tokens.push(token);
        }
        assert_eq!(tokens, [TOKEN, "ffffffffffffffffffffffffffffffff", TOKEN]);
        stop.send_replace(true);
    }

    #[test]
    fn one_address_cant_fill_the_minute() {
        let mut recent = Recent::new();
        let start = recent.since;
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        let allowed = (0..MOST_PER_ADDRESS + 5).filter(|_| recent.allows(ip("192.0.2.1"), start)).count();
        assert_eq!(allowed as u32, MOST_PER_ADDRESS);
        assert!(recent.allows(ip("192.0.2.2"), start));
        // One network of IPv6 addresses counts as one.
        let allowed = (0..MOST_PER_ADDRESS + 5).filter(|i| recent.allows(ip(&format!("2001:db8::{i:x}")), start)).count();
        assert_eq!(allowed as u32, MOST_PER_ADDRESS);
        assert!(recent.allows(ip("2001:db8:0:1::1"), start));

        for i in 0..MOST_IN_ALL * 2 {
            recent.allows(IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + i)), start);
        }
        assert_eq!(recent.all, MOST_IN_ALL);
        assert!(recent.by_address.len() <= MOST_IN_ALL as usize);
        assert!(!recent.allows(ip("198.51.100.1"), start));
        assert!(recent.allows(ip("192.0.2.1"), start + MINUTE));
        recent.forget(start + MINUTE * 2);
        assert!(recent.by_address.is_empty());
    }

    #[tokio::test]
    async fn the_address_that_counts_is_the_one_the_proxy_saw() {
        let request = |value: Option<&str>| {
            let mut request = axum::http::Request::get("/o/x.gif").extension(Peer(IpAddr::V4(Ipv4Addr::LOCALHOST)));
            if let Some(value) = value {
                request = request.header("x-forwarded-for", value);
            }
            sender(&request.body(axum::body::Body::empty()).unwrap()).to_string()
        };
        assert_eq!(request(Some("203.0.113.9, 192.0.2.7")), "192.0.2.7");
        assert_eq!(request(Some("nonsense")), "127.0.0.1");
        assert_eq!(request(None), "127.0.0.1");
    }

    async fn result(opens: &Opens) -> OpensResult {
        opens.check().await.unwrap().result
    }

    #[tokio::test]
    async fn the_check_says_what_mail_apps_would_meet() {
        let (tls, roots) = certificate("localhost");
        let mut works = listen(Some(tls.clone()), roots.clone()).await;
        let check = works.opens.check().await.unwrap();
        assert_eq!((check.address, check.result), (Some(format!("https://localhost:{}", works.port)), OpensResult::Works));
        assert!(works.waiting.try_recv().is_err(), "the check's own token isn't an open");
        assert!(works.opens.expected.lock().unwrap().is_none());

        // Nobody but the test trusts it, as with the main port's certificate.
        let unknown = Opens::new(address(works.port), true, crate::tls::authorities()).0;
        assert_eq!(result(&unknown).await, OpensResult::WrongCertificate);
        let (other_name, other_roots) = certificate("elsewhere.example");
        let elsewhere = listen(Some(other_name), other_roots).await;
        assert_eq!(result(&elsewhere.opens).await, OpensResult::WrongCertificate);

        // The right image, from another server than this one.
        let twin = Opens::new(address(works.port), true, roots.clone()).0;
        let started = Instant::now();
        assert_eq!(result(&twin).await, OpensResult::OtherAnswer);
        assert!(started.elapsed() < PATIENCE * 2);
        // That is how it has to be when the image is served in front of us.
        let in_front = Opens::new(address(works.port), false, roots.clone()).0;
        assert_eq!(result(&in_front).await, OpensResult::Works);

        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        let nobody = Opens::new(address(closed), true, roots.clone()).0;
        assert_eq!(result(&nobody).await, OpensResult::NotReachable);
        let plain = listen(None, roots.clone()).await;
        assert_eq!(result(&plain.opens).await, OpensResult::OtherAnswer);
        for stop in [works.stop, elsewhere.stop, plain.stop] {
            stop.send_replace(true);
        }
    }

    #[tokio::test]
    async fn the_check_follows_no_redirect() {
        let (tls, roots) = certificate("localhost");
        let target = listen(Some(tls.clone()), roots.clone()).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let to = format!("https://localhost:{}", target.port);
        let redirect = Router::new().fallback(async move |request: Request| {
            (StatusCode::FOUND, [(header::LOCATION, format!("{to}{}", request.uri().path()))])
        });
        let stop = watch::channel(false).0;
        tokio::spawn(net::serve(listener, Some(tls), redirect, false, stop.subscribe()));
        let mut asked = target;
        let opens = Opens::new(address(port), true, roots).0;
        assert_eq!(result(&opens).await, OpensResult::OtherAnswer);
        assert!(asked.waiting.try_recv().is_err(), "it went to another address");
        stop.send_replace(true);
        asked.stop.send_replace(true);
    }

    #[tokio::test]
    async fn waiting_opens_are_written_down_before_the_server_stops() {
        let (opens, waiting) = Opens::new(address(1), true, RootCertStore::empty());
        opens.note(TOKEN, IpAddr::V4(Ipv4Addr::LOCALHOST));
        let written = Arc::new(Mutex::new(Vec::new()));
        let stop = watch::channel(true).0;
        let record = |(token, _): Open| {
            written.lock().unwrap().push(token);
            async { Ok(()) }
        };
        hand_over(opens, waiting, stop.subscribe(), record).await;
        assert_eq!(*written.lock().unwrap(), [TOKEN]);
    }
}
