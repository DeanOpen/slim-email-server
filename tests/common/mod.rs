//! A small client that, like the app, accepts only the certificate a link
//! names.
#![allow(dead_code)]

use comail_protocol::connect::{ConnectLink, Fingerprint};
use futures_util::StreamExt;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error, SignatureScheme};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

pub const PASSWORD: &str = "correct horse";

#[derive(Debug)]
struct Pinned(Fingerprint, Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer,
        _: &[CertificateDer],
        _: &ServerName,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let digest = ring::digest::digest(&ring::digest::SHA256, certificate);
        if Fingerprint::from_digest(digest.as_ref().try_into().unwrap()) == self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(Error::General("another certificate".into()))
        }
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("old TLS".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(message, certificate, signature, &self.1.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.1.signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Clone)]
pub struct Client {
    pub port: u16,
    pub pin: Fingerprint,
    pub token: String,
}

pub struct Answer {
    pub status: u16,
    pub head: String,
    pub body: Vec<u8>,
}

impl Answer {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    pub fn code(&self) -> String {
        self.json()["code"].as_str().unwrap_or_default().to_string()
    }
}

impl Client {
    /// Talks to this machine, whatever address the link names.
    pub fn new(link: &ConnectLink, port: u16) -> Client {
        Client { port, pin: link.fingerprint.clone().unwrap(), token: String::new() }
    }

    pub async fn connect(&self) -> std::io::Result<TlsStream<TcpStream>> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned(self.pin.clone(), provider)))
            .with_no_client_auth();
        let stream = TcpStream::connect(("127.0.0.1", self.port)).await?;
        tokio_rustls::TlsConnector::from(Arc::new(config)).connect("localhost".try_into().unwrap(), stream).await
    }

    pub async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Answer {
        let mut stream = self.connect().await.expect("connected");
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        if !headers.iter().any(|(name, _)| *name == "slim-protocol") {
            head += "slim-protocol: 1\r\n";
        }
        if !self.token.is_empty() {
            head += &format!("Authorization: Bearer {}\r\n", self.token);
        }
        for (name, value) in headers {
            head += &format!("{name}: {value}\r\n");
        }
        if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-length")) {
            head += &format!("Content-Length: {}\r\n", body.len());
        }
        stream.write_all((head + "\r\n").as_bytes()).await.unwrap();
        // The server may answer and close before it took everything.
        let _ = stream.write_all(body).await;
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        let end = answer.windows(4).position(|window| window == b"\r\n\r\n").expect("an answer");
        let head = String::from_utf8(answer[..end].to_vec()).unwrap();
        Answer { status: head.split(' ').nth(1).unwrap().parse().unwrap(), head, body: answer[end + 4..].to_vec() }
    }

    pub async fn get(&self, path: &str) -> Answer {
        self.send("GET", path, &[], b"").await
    }

    pub async fn post(&self, path: &str, body: Value) -> Answer {
        self.send("POST", path, &[("Content-Type", "application/json")], body.to_string().as_bytes()).await
    }

    pub async fn rpc(&self, command: &str, args: Value) -> Answer {
        self.post(&format!("/v1/rpc/{command}"), args).await
    }

    pub fn with_token(&self, reply: &Value) -> Client {
        Client { token: reply["token"].as_str().expect("a token").to_string(), ..self.clone() }
    }

    /// Become the owner. Also returns the recovery key.
    pub async fn set_up(&self, link: &ConnectLink) -> (Client, String) {
        let body = json!({ "code": link.code.expose(), "login": "Ann", "password": PASSWORD, "deviceName": "Laptop" });
        let answer = self.post("/v1/setup", body).await;
        assert_eq!(answer.status, 200, "{}", answer.json());
        let reply = answer.json();
        (self.with_token(&reply), reply["recoveryKey"].as_str().unwrap().to_string())
    }

    pub async fn log_in(&self, password: &str) -> Answer {
        self.post("/v1/login", json!({ "login": "ann", "password": password, "deviceName": "Phone" })).await
    }
}

/// Every file under `folder` with its content.
pub fn files(folder: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            let content = std::fs::read(&path).unwrap();
            found.push((path, content));
        }
    }
    found
}

pub type Stream = tokio_tungstenite::WebSocketStream<TlsStream<TcpStream>>;

/// Open the notification stream. The error is the status of the refusal.
pub async fn listen(guest: &Client, token: &str, after: Option<i64>, server_id: &str) -> Result<Stream, u16> {
    let after = after.map(|cursor| format!("?after={cursor}")).unwrap_or_default();
    let mut request = format!("wss://localhost/v1/notifications{after}").into_client_request().unwrap();
    for (name, value) in
        [("authorization", format!("Bearer {token}")), ("slim-server", server_id.into()), ("slim-protocol", "1".into())]
    {
        request.headers_mut().insert(name, value.parse().unwrap());
    }
    match tokio_tungstenite::client_async(request, guest.connect().await.unwrap()).await {
        Ok((stream, _)) => Ok(stream),
        Err(tokio_tungstenite::tungstenite::Error::Http(answer)) => Err(answer.status().as_u16()),
        Err(error) => panic!("{error}"),
    }
}

/// The next message, or the code the stream was closed with.
pub async fn heard(stream: &mut Stream) -> Result<Value, u16> {
    loop {
        match tokio::time::timeout(Duration::from_secs(90), stream.next()).await.expect("nothing came") {
            Some(Ok(Message::Text(text))) => return Ok(serde_json::from_str(&text).unwrap()),
            Some(Ok(Message::Close(frame))) => return Err(frame.map_or(0, |frame| frame.code.into())),
            Some(Ok(_)) => {}
            other => panic!("{other:?}"),
        }
    }
}

pub async fn subscribe(device: &Client) -> Value {
    let body = json!({ "transport": "socket", "platform": "android", "show": "full", "accounts": null });
    let headers = [("content-type", "application/json")];
    let answer = device.send("PUT", "/v1/notifications/subscription", &headers, body.to_string().as_bytes()).await;
    assert_eq!(answer.status, 200, "{}", answer.code());
    answer.json()
}
