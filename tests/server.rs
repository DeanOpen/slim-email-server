//! The server as a device sees it, over TLS and with the real mail engine.

mod common;

use comail_protocol::connect::{ConnectLink, Fingerprint, LinkKind, RecoveryKey};
use comail_protocol::prove::{Proof, signed_bytes};
use common::{Client, PASSWORD, Stream, files, heard, listen, subscribe};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use slim_email_server::config::{Config, KeySource};
use slim_email_server::{Handle, Outside, backup};
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

fn config(dir: &tempfile::TempDir) -> Config {
    let mut config = Config::new(dir.path().join("data"), KeySource::File(dir.path().join("keys/server.key")));
    config.port = 0;
    // The machine that runs the tests may be on no network.
    config.public_url = None;
    config
}

struct Running {
    dir: tempfile::TempDir,
    config: Config,
    server: Handle,
    link: ConnectLink,
    /// Without a token.
    guest: Client,
}

async fn start() -> Running {
    let _ = tracing_subscriber::fmt().with_test_writer().with_env_filter("error,slim_email_server=info").try_init();
    let dir = tempfile::tempdir().unwrap();
    let config = config(&dir);
    let server = slim_email_server::start(&config).await.unwrap();
    let link = ConnectLink::parse(&server.link().unwrap().0).unwrap();
    let guest = Client::new(&link, server.port);
    Running { dir, config, server, link, guest }
}

#[tokio::test]
async fn a_setup_link_makes_the_owner() {
    let Running { server, link, guest, dir: _dir, .. } = start().await;
    assert_eq!(link.kind, LinkKind::Setup);
    let info = guest.get("/v1/info").await.json();
    assert_eq!(info["needsSetup"], true);

    let set_up = |code: &str, password: &str| json!({ "code": code, "login": "ann", "password": password, "deviceName": "x" });
    assert_eq!(guest.post("/v1/setup", set_up("wrong", PASSWORD)).await.code(), "wrong_code");
    assert_eq!(guest.post("/v1/setup", set_up(link.code.expose(), "short")).await.code(), "bad_password");
    let (ann, recovery_key) = guest.set_up(&link).await;
    assert_eq!(guest.post("/v1/setup", set_up(link.code.expose(), PASSWORD)).await.code(), "already_set_up");

    // What a stranger learns: nothing about the owner.
    let answer = guest.get("/v1/info").await;
    let mut names: Vec<_> = answer.json().as_object().unwrap().keys().cloned().collect();
    names.sort();
    assert_eq!(names, ["needsSetup", "now", "protocolMax", "protocolMin", "serverId", "version"]);
    assert_eq!(
        (answer.json()["needsSetup"].clone(), answer.json()["serverId"].clone()),
        (json!(false), info["serverId"].clone())
    );
    for header in ["x-content-type-options: nosniff", "cache-control: no-store", "content-security-policy: default-src 'none'"] {
        assert!(answer.head.contains(header), "{header}");
    }

    // The recovery key can be read until the owner says it is kept.
    assert_eq!(guest.get("/v1/recovery-key").await.status, 401);
    assert_eq!(ann.get("/v1/recovery-key").await.json()["recoveryKey"], recovery_key.as_str());
    assert_eq!(ann.post("/v1/recovery-key/confirm", Value::Null).await.status, 204);
    assert_eq!(ann.get("/v1/recovery-key").await.code(), "not_found");
    server.stop().await;
}

#[tokio::test]
async fn devices_sign_in_and_are_revoked() {
    let Running { server, link, guest, dir: _dir, .. } = start().await;
    let (laptop, _) = guest.set_up(&link).await;
    let wrong = guest.log_in("wrong password").await;
    let stranger = guest.post("/v1/login", json!({ "login": "bob", "password": PASSWORD, "deviceName": "x" })).await;
    assert_eq!((wrong.status, wrong.code(), &wrong.body), (401, "wrong_login".into(), &stranger.body));

    let phone_login = guest.log_in(PASSWORD).await.json();
    let phone = guest.with_token(&phone_login);
    let answer = phone.rpc("list_accounts", json!({})).await;
    assert_eq!((answer.status, answer.json()), (200, json!([])));
    let devices = laptop.get("/v1/devices").await.json();
    let current: Vec<_> = devices.as_array().unwrap().iter().filter(|device| device["current"] == true).collect();
    assert_eq!((devices.as_array().unwrap().len(), current.len(), &current[0]["name"]), (2, 1, &json!("Laptop")));

    let path = format!("/v1/devices/{}", phone_login["deviceId"].as_str().unwrap());
    assert_eq!(laptop.send("DELETE", &path, &[], b"").await.status, 204);
    assert_eq!(phone.rpc("list_accounts", json!({})).await.code(), "unauthorized");
    assert_eq!(guest.rpc("list_accounts", json!({})).await.code(), "unauthorized");

    // A new password signs out the other devices, not this one.
    let other = guest.with_token(&guest.log_in(PASSWORD).await.json());
    let change = json!({ "current": PASSWORD, "new": "battery staple" });
    assert_eq!(laptop.post("/v1/password", change).await.status, 204);
    assert_eq!(other.get("/v1/devices").await.status, 401);
    assert_eq!(laptop.get("/v1/devices").await.status, 200);
    assert_eq!(guest.log_in(PASSWORD).await.status, 401);
    assert_eq!(laptop.post("/v1/logout", Value::Null).await.status, 204);
    assert_eq!(laptop.get("/v1/devices").await.status, 401);
    server.stop().await;
}

#[tokio::test]
async fn guessing_is_slowed_down() {
    let Running { server, link, guest, dir: _dir, .. } = start().await;
    let (laptop, _) = guest.set_up(&link).await;
    for _ in 0..4 {
        assert_eq!(guest.log_in("wrong password").await.code(), "wrong_login");
    }
    // Even the right password has to wait, and so do codes.
    let answer = guest.log_in(PASSWORD).await;
    assert_eq!((answer.status, answer.code()), (429, "too_many_attempts".into()));
    let wait = answer.json()["retryAfterMs"].as_u64().unwrap();
    assert!((1..=1000).contains(&wait));
    assert_eq!(guest.post("/v1/pairing/claim", json!({ "code": "x", "deviceName": "x" })).await.status, 429);
    assert_eq!(laptop.get("/v1/devices").await.status, 200);
    tokio::time::sleep(Duration::from_millis(wait + 10)).await;
    assert_eq!(guest.log_in(PASSWORD).await.status, 200);
    server.stop().await;
}

#[tokio::test]
async fn a_pairing_link_signs_in_one_device() {
    let Running { server, link, guest, dir: _dir, .. } = start().await;
    let (laptop, _) = guest.set_up(&link).await;
    let pairing = laptop.post("/v1/pairing", Value::Null).await.json();
    let pair = ConnectLink::parse(pairing["link"].as_str().unwrap()).unwrap();
    assert_eq!((pair.kind, &pair.fingerprint), (LinkKind::Pair, &link.fingerprint));
    let claim = json!({ "code": pair.code.expose(), "deviceName": "Phone" });
    let answer = guest.post("/v1/pairing/claim", claim.clone()).await;
    assert_eq!(answer.json()["login"], "ann");
    assert_eq!(guest.with_token(&answer.json()).get("/v1/devices").await.status, 200);
    assert_eq!(guest.post("/v1/pairing/claim", claim).await.code(), "wrong_code");
    server.stop().await;
}

#[tokio::test]
async fn the_certificate_stays_and_plain_http_is_refused() {
    let Running { server, link, guest, config, dir } = start().await;
    let other = Client { pin: Fingerprint::from_digest(&[0; 32]), ..guest.clone() };
    assert!(other.connect().await.is_err());
    // Plain http gets no http answer.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut plain = tokio::net::TcpStream::connect(("127.0.0.1", server.port)).await.unwrap();
    plain.write_all(b"GET /v1/info HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    let mut answer = Vec::new();
    let _ = plain.read_to_end(&mut answer).await;
    assert!(!answer.starts_with(b"HTTP"));
    assert!(slim_email_server::start(&config).await.is_err(), "two servers on one data folder");
    server.stop().await;

    let local = Config { local_http_port: Some(0), ..config };
    let server = slim_email_server::start(&local).await.unwrap();
    assert_eq!(ConnectLink::parse(&server.link().unwrap().0).unwrap().fingerprint, link.fingerprint);
    // Local http is there for this machine only.
    let port = server.local_http_port.unwrap();
    tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    if let Ok(ip) = slim_email_server::net::own_address() {
        assert!(tokio::net::TcpStream::connect((ip, port)).await.is_err());
    }
    server.stop().await;
    drop(dir);
}

#[tokio::test]
async fn commands_that_take_files_are_refused() {
    let Running { server, link, guest, dir, .. } = start().await;
    let (ann, _) = guest.set_up(&link).await;
    let secret = dir.path().join("keys/server.key");
    for (command, args) in [
        ("save_attachment", json!({ "attachmentId": 1, "dest": secret })),
        ("inspect_settings_file", json!({ "path": secret })),
        ("import_settings", json!({ "path": secret, "includeSecrets": true })),
        ("save_draft", json!({ "args": { "attachments": [{ "filePath": secret, "filename": "key" }] } })),
    ] {
        let answer = ann.rpc(command, args).await;
        assert_eq!((answer.status, answer.code()), (400, "invalid".into()), "{command}");
    }
    assert_eq!(ann.rpc("no_such_command", json!({})).await.code(), "not_found");
    // The engine's own errors come through as JSON.
    let answer = ann.rpc("get_draft", json!({ "draftId": "x" })).await;
    assert_eq!(answer.status, 422);
    assert!(answer.json()["message"].is_string());
    let newer = ann.send("GET", "/v1/devices", &[("slim-protocol", "99")], b"").await;
    assert_eq!((newer.status, newer.code()), (426, "protocol_unsupported".into()));
    server.stop().await;
}

/// Start adding a mailbox; returns the sign-in's id and its `state`.
async fn start_sign_in(client: &Client) -> (String, String) {
    let headers = [("Content-Type", "application/json"), ("slim-redirect-uri", "http://localhost:5555/")];
    let answer = client.send("POST", "/v1/rpc/start_oauth", &headers, br#"{"provider":"emayler"}"#).await;
    assert_eq!(answer.status, 202, "{}", answer.json());
    let sign_in = &answer.json()["signIn"];
    let url = url::Url::parse(sign_in["url"].as_str().unwrap()).unwrap();
    let query = |name: &str| url.query_pairs().find(|(key, _)| key == name).unwrap().1.to_string();
    assert_eq!(query("redirect_uri"), "http://localhost:5555/");
    (sign_in["id"].as_str().unwrap().to_string(), query("state"))
}

#[tokio::test]
async fn provider_sign_ins_are_matched_by_state() {
    let Running { server, link, guest, dir: _dir, .. } = start().await;
    let (ann, _) = guest.set_up(&link).await;
    // The code may only go to the device itself.
    let headers = [("Content-Type", "application/json"), ("slim-redirect-uri", "https://evil.example/")];
    assert_eq!(ann.send("POST", "/v1/rpc/start_oauth", &headers, br#"{"provider":"emayler"}"#).await.code(), "invalid");
    assert_eq!(ann.rpc("start_oauth", json!({ "provider": "emayler" })).await.status, 422);

    let (first, first_state) = start_sign_in(&ann).await;
    let (second, _) = start_sign_in(&ann).await;
    let redirect = |state: &str| json!({ "state": state, "error": "access_denied" });
    assert_eq!(guest.post("/v1/sign-ins/redirect", redirect(&first_state)).await.status, 401);
    assert_eq!(ann.post("/v1/sign-ins/redirect", redirect("other")).await.code(), "not_found");
    assert_eq!(ann.post("/v1/sign-ins/redirect", redirect(&first_state)).await.status, 204);
    assert_eq!(ann.post("/v1/sign-ins/redirect", redirect(&first_state)).await.code(), "not_found");
    let mut answer = ann.get(&format!("/v1/sign-ins/{first}")).await;
    for _ in 0..100 {
        if answer.status != 202 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        answer = ann.get(&format!("/v1/sign-ins/{first}")).await;
    }
    assert_eq!(answer.status, 422);
    assert!(answer.json()["message"].as_str().unwrap().contains("access_denied"));
    // Only that one ended.
    assert_eq!(ann.get(&format!("/v1/sign-ins/{second}")).await.status, 202);
    server.stop().await;
}

const HELLO: &str = "/v1/blobs/2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

#[tokio::test]
async fn blobs_go_up_and_come_back() {
    let Running { server, link, guest, dir, config } = start().await;
    let (ann, _) = guest.set_up(&link).await;
    assert_eq!(guest.send("PUT", HELLO, &[], b"hello").await.status, 401);
    assert_eq!(ann.send("HEAD", HELLO, &[], b"").await.status, 404);
    assert_eq!(ann.send("PUT", HELLO, &[], b"hello").await.status, 204);
    let answer = ann.get(HELLO).await;
    assert_eq!((answer.status, &answer.body[..]), (200, &b"hello"[..]));
    assert!(answer.head.contains("content-disposition: attachment"));
    let answer = ann.send("HEAD", HELLO, &[], b"").await;
    assert_eq!(answer.status, 200);
    assert!(answer.head.to_lowercase().contains("content-length: 5"), "{}", answer.head);
    assert_eq!(guest.get(HELLO).await.status, 401);

    let other = HELLO.replace("2cf", "3cf");
    assert_eq!(ann.send("PUT", &other, &[], b"hello").await.code(), "blob_mismatch");
    assert_eq!(ann.send("PUT", &other, &[("Content-Length", "53477376")], b"").await.code(), "too_large");
    assert_eq!(ann.send("PUT", "/v1/blobs/..%2F..%2Fcontrol.db", &[], b"hello").await.code(), "invalid");
    let data = slim_email_server::server::Data::open(&config).unwrap();
    data.control.set_storage_limit(Some(0)).unwrap();
    assert_eq!(ann.send("PUT", &other, &[], b"hello").await.code(), "storage_full");
    // One that is here takes no more room.
    assert_eq!(ann.send("PUT", HELLO, &[], b"hello").await.status, 204);
    drop(data);
    let copy = config.data_dir.clone();
    server.stop().await;
    let stored = files(&copy);
    assert!(stored.iter().any(|(path, _)| path.ends_with("comail.db")));
    for (path, content) in stored {
        assert!(!content.windows(5).any(|part| part == b"hello") && !content.starts_with(b"SQLite format"), "{}", path.display());
    }
    drop(dir);
}

#[tokio::test]
async fn events_reach_a_device_until_it_is_signed_out() {
    let Running { server, link, guest, dir: _dir, .. } = start().await;
    let (laptop, _) = guest.set_up(&link).await;
    let phone_login = guest.log_in(PASSWORD).await.json();
    let phone = guest.with_token(&phone_login);
    let connect = async |client: &Client| {
        let mut request = "wss://localhost/v1/events".into_client_request().unwrap();
        request.headers_mut().insert("authorization", format!("Bearer {}", client.token).parse().unwrap());
        tokio_tungstenite::client_async(request, client.connect().await.unwrap()).await
    };
    assert!(connect(&guest).await.is_err());
    let (mut socket, _) = connect(&phone).await.unwrap();
    let mut next = async || tokio::time::timeout(Duration::from_secs(10), socket.next()).await.expect("no message came")?.ok();
    // The first ping shows the connection is listening for events.
    assert!(next().await.unwrap().is_ping());

    guest.log_in(PASSWORD).await;
    loop {
        let Message::Text(text) = next().await.expect("still connected") else { continue };
        let event: Value = serde_json::from_str(&text).unwrap();
        if event["event"] == "device:added" {
            assert_eq!(event["payload"]["name"], "Phone");
            break;
        }
    }
    let path = format!("/v1/devices/{}", phone_login["deviceId"].as_str().unwrap());
    laptop.send("DELETE", &path, &[], b"").await;
    while let Some(message) = next().await {
        if message.is_close() {
            break;
        }
    }

    // A server that stops ends the connection too.
    let (mut socket, _) = connect(&laptop).await.unwrap();
    socket.next().await;
    let stopping = tokio::spawn(server.stop());
    while let Some(Ok(message)) = tokio::time::timeout(Duration::from_secs(10), socket.next()).await.unwrap() {
        if message.is_close() {
            break;
        }
    }
    tokio::time::timeout(Duration::from_secs(15), stopping).await.expect("it stops").unwrap();
}

#[tokio::test]
async fn only_the_recovery_key_opens_a_backup() {
    let Running { server, link, guest, dir, config } = start().await;
    let (ann, recovery_key) = guest.set_up(&link).await;
    let id = guest.get("/v1/info").await.json()["serverId"].clone();
    let file = dir.path().join("mail.backup");
    assert!(backup::create(&config, &file).is_err(), "the server runs");
    server.stop().await;
    assert!(backup::create(&config, &config.data_dir.join("inside")).is_err());
    backup::create(&config, &file).unwrap();
    assert!(backup::create(&config, &file).is_err(), "it would overwrite one");

    // Another machine, with neither the old data nor the old server key.
    let elsewhere = tempfile::tempdir().unwrap();
    let restored = self::config(&elsewhere);
    let key = RecoveryKey::parse(&recovery_key).unwrap();
    assert!(backup::restore(&restored, &file, &RecoveryKey::from_bytes([1; 32])).is_err());
    let whole = std::fs::read(&file).unwrap();
    for (name, content) in [("cut", &whole[..whole.len() - 20]), ("other", b"something else")] {
        let damaged = dir.path().join(name);
        std::fs::write(&damaged, content).unwrap();
        assert!(backup::restore(&restored, &damaged, &key).is_err(), "{name}");
    }
    backup::restore(&restored, &file, &key).unwrap();
    assert!(backup::restore(&restored, &file, &key).is_err(), "it would overwrite the data");

    let server = slim_email_server::start(&restored).await.unwrap();
    // The same server to its devices: certificate, id and logins.
    let ann = Client { port: server.port, ..ann };
    assert_eq!(ann.get("/v1/devices").await.status, 200);
    assert_eq!(ann.get("/v1/info").await.json()["serverId"], id);
    server.stop().await;
}

#[tokio::test]
async fn sign_ins_are_answered_once_they_are_safe() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let (copies, broken) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicBool::new(false)));
    let counted = (copies.clone(), broken.clone());
    let settled: slim_email_server::server::Settled = Arc::new(move || {
        counted.0.fetch_add(1, Ordering::SeqCst);
        let broken = counted.1.load(Ordering::SeqCst);
        Box::pin(async move { if broken { anyhow::bail!("no copy") } else { Ok(()) } })
    });
    let outside = Outside { settled: Some(settled), ..Outside::default() };
    let server = slim_email_server::start_with(&config(&dir), outside).await.unwrap();
    let link = ConnectLink::parse(&server.link().unwrap().0).unwrap();
    let guest = Client::new(&link, server.port);
    let (ann, _) = guest.set_up(&link).await;
    assert_eq!(copies.load(Ordering::SeqCst), 1);
    ann.get("/v1/devices").await;
    guest.log_in("wrong password").await;
    assert_eq!(copies.load(Ordering::SeqCst), 1);
    broken.store(true, Ordering::SeqCst);
    assert_eq!(guest.log_in(PASSWORD).await.status, 500);

    let link = ConnectLink::parse(&server.link_revoking_others().unwrap().0).unwrap();
    assert_eq!((link.kind, ann.get("/v1/devices").await.status), (LinkKind::Pair, 401));
    server.stop().await;
}

#[tokio::test]
async fn the_server_proves_itself_with_its_own_certificate_and_address() {
    use ring::signature::{ED25519, UnparsedPublicKey};
    let Running { server, link, guest, dir, config } = start().await;
    let id = link.server_id.clone().unwrap();
    let body = json!({ "code": link.code.expose(), "login": "ann", "password": PASSWORD, "deviceName": "x" });
    let login = guest.post("/v1/setup", body).await.json();
    assert_eq!(login["serverId"], id.as_str());
    let key = login["serverKey"].as_str().unwrap().to_string();

    let challenge = "ab".repeat(32);
    let check = async |guest: &Client| {
        let headers = [("Content-Type", "application/json"), ("X-Forwarded-Host", "evil.example")];
        let body = json!({ "challenge": challenge }).to_string();
        let proof: Proof =
            serde_json::from_slice(&guest.send("POST", "/v1/prove", &headers, body.as_bytes()).await.body).unwrap();
        assert_eq!((&proof.server_id, &proof.fingerprint), (&id, &link.fingerprint));
        assert!(!proof.url.contains("localhost") && !proof.url.contains("evil"), "not what the request says");
        let signed = signed_bytes(&challenge, &id, proof.fingerprint.as_ref(), &proof.url);
        let signature = slim_email_server::crypto::unhex(&proof.signature).unwrap();
        let key = slim_email_server::crypto::unhex(&key).unwrap();
        UnparsedPublicKey::new(&ED25519, key).verify(&signed, &signature).unwrap();
    };
    check(&guest).await;
    for bad in ["", "ab", &"zz".repeat(32), &"ab".repeat(33)] {
        assert_eq!(guest.post("/v1/prove", json!({ "challenge": bad })).await.code(), "invalid", "{bad}");
    }

    // Meant for another server: refused before the token is looked at.
    let other = guest.send("GET", "/v1/devices", &[("slim-server", "other")], b"").await;
    assert_eq!((other.status, other.code()), (421, "other_server".into()));
    assert_eq!(guest.send("GET", "/v1/info", &[("slim-server", &id)], b"").await.status, 200);

    server.stop().await;
    let server = slim_email_server::start(&config).await.unwrap();
    check(&Client { port: server.port, ..guest }).await;
    server.stop().await;
    drop(dir);
}

#[tokio::test]
async fn devices_copy_the_mailbox_and_hand_over_their_changes() {
    let Running { server, link, guest, dir: _dir, .. } = start().await;
    let (ann, _) = guest.set_up(&link).await;
    assert_eq!(guest.get("/v1/sync").await.status, 401);
    let page = ann.get("/v1/sync?limit=1000&bodies=30").await;
    assert_eq!(page.status, 200, "{}", page.json());
    let epoch = page.json()["epoch"].as_str().unwrap().to_string();
    assert_eq!(ann.get("/v1/sync?epoch=other&cursor=5").await.code(), "reset");
    assert_eq!(ann.get("/v1/sync?cursor=x").await.code(), "invalid");

    let op = json!({ "id": "op-1", "command": "create_snippet", "args": {}, "at": 1 });
    let send = async |ops: Value| ann.post("/v1/ops", json!({ "replica": "r1", "ops": ops })).await;
    let reply = send(json!([op])).await;
    assert_eq!((reply.status, reply.json()["epoch"].as_str().unwrap()), (200, epoch.as_str()));
    // A repeated op gets the same answer.
    assert_eq!(send(json!([op])).await.json()["results"], reply.json()["results"]);
    // Files on the server's disk stay out of reach here too.
    let steal = json!({ "args": { "accountId": 1, "attachments": [{ "filePath": "/etc/passwd", "filename": "x" }] } });
    let reply = send(json!([{ "id": "op-2", "command": "save_draft", "args": steal, "at": 1 }])).await.json();
    assert_eq!(reply["results"][0]["status"], "rejected", "{reply}");
    let many: Vec<_> = (0..101).map(|i| json!({ "id": format!("m{i}"), "command": "x", "args": {}, "at": 1 })).collect();
    assert_eq!(send(many.into()).await.code(), "too_large");
    assert!(server.current_seq().await.unwrap().is_some());
    server.stop().await;
}

#[tokio::test]
async fn a_move_counts_only_once_it_is_committed() {
    let Running { server, link, guest, config, dir: _dir } = start().await;
    let (ann, _) = guest.set_up(&link).await;
    let begin = |id: &str| json!({ "id": id, "computerName": "Laptop" });
    let put = async |client: &Client, path: &str, body: Value| {
        client.send("PUT", path, &[("Content-Type", "application/json")], body.to_string().as_bytes()).await
    };
    let secrets = json!({ "nonce": "ab".repeat(32), "values": { "0:ai_api_key": "Zanzibar-key" } });

    assert_eq!(guest.post("/v1/move", begin("a")).await.status, 401);
    assert_eq!(put(&guest, "/v1/move/a/secrets", secrets.clone()).await.status, 401);
    assert_eq!(guest.post("/v1/move/a/commit", json!({ "bundleDigest": "", "secretsProof": "" })).await.status, 401);
    assert_eq!(ann.get("/v1/move/unknown").await.code(), "not_found");

    // Beginning again changes nothing. Another move takes the place of an open one.
    for _ in 0..2 {
        assert_eq!(ann.post("/v1/move", begin("a")).await.json()["state"], "open");
    }
    assert_eq!(ann.post("/v1/move", begin("b")).await.json()["state"], "open");
    assert_eq!(ann.get("/v1/move/a").await.json()["state"], "cancelled");
    assert_eq!(put(&ann, "/v1/move/a/bundle", json!({ "accounts": [] })).await.code(), "wrong_state");

    // A file the server doesn't have holds up the commit.
    let draft = json!({ "id": 1, "args": {}, "attachments": [{ "blob": "0".repeat(64), "filename": "x" }] });
    let status = put(&ann, "/v1/move/b/bundle", json!({ "accounts": [], "drafts": [draft] })).await.json();
    assert_eq!(status["receipt"]["missingBlobs"], json!(["0".repeat(64)]), "{status}");
    let receipt = put(&ann, "/v1/move/b/secrets", secrets.clone()).await.json()["receipt"].clone();
    let commit = |receipt: &Value| json!({ "bundleDigest": receipt["bundleDigest"], "secretsProof": receipt["secretsProof"] });
    assert_eq!(ann.post("/v1/move/b/commit", commit(&receipt)).await.code(), "wrong_state");

    // A new bundle takes the place of the last one, and may come twice.
    for _ in 0..2 {
        assert_eq!(put(&ann, "/v1/move/b/bundle", json!({ "accounts": [] })).await.status, 200);
    }
    let receipt = put(&ann, "/v1/move/b/secrets", secrets.clone()).await.json()["receipt"].clone();
    let wrong = json!({ "bundleDigest": receipt["bundleDigest"], "secretsProof": "x" });
    assert_eq!(ann.post("/v1/move/b/commit", wrong).await.code(), "wrong_state");
    for _ in 0..2 {
        let answer = ann.post("/v1/move/b/commit", commit(&receipt)).await;
        assert_eq!(answer.json()["state"], "committed", "{}", answer.json());
    }
    assert_eq!(ann.post("/v1/move/b/cancel", Value::Null).await.code(), "wrong_state");
    // Giving up after a commit whose answer was lost.
    for _ in 0..2 {
        assert_eq!(ann.post("/v1/move/b/abandon", Value::Null).await.json()["state"], "cancelled");
    }
    assert_eq!(ann.post("/v1/move/b/commit", commit(&receipt)).await.code(), "wrong_state");
    // Abandoned before the server heard of it: it can't be begun later.
    assert_eq!(ann.post("/v1/move/c/abandon", Value::Null).await.json()["state"], "cancelled");
    assert_eq!(ann.post("/v1/move", begin("c")).await.json()["state"], "cancelled");

    server.stop().await;
    for (path, content) in files(&config.data_dir) {
        assert!(!content.windows(8).any(|part| part == b"Zanzibar"), "{}", path.display());
    }
}

#[tokio::test]
async fn starting_removes_uploads_nobody_used_for_a_day() {
    let Running { server, link, guest, config, dir: _dir } = start().await;
    let (ann, _) = guest.set_up(&link).await;
    assert_eq!(ann.send("PUT", HELLO, &[], b"hello").await.status, 204);
    let (file, key) = server.databases()[1].clone();
    server.stop().await;

    // A fresh one stays.
    let server = slim_email_server::start(&config).await.unwrap();
    let ann = Client { port: server.port, ..ann };
    assert_eq!(ann.get(HELLO).await.status, 200);
    server.stop().await;

    let key: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
    let database = rusqlite::Connection::open(file).unwrap();
    database.pragma_update(None, "key", format!("x'{key}'")).unwrap();
    let day = 24 * 60 * 60 * 1000;
    assert_eq!(database.execute("UPDATE sync_blobs SET kept_at = kept_at - ?1", [day]).unwrap(), 1);
    drop(database);

    let server = slim_email_server::start(&config).await.unwrap();
    let ann = Client { port: server.port, ..ann };
    assert_eq!(ann.get(HELLO).await.status, 404);
    server.stop().await;
}

#[tokio::test]
async fn opens_have_a_port_of_their_own_and_the_main_one_stays_closed() {
    let plain = start().await;
    let (ann, _) = plain.guest.set_up(&plain.link).await;
    assert_eq!(plain.server.opens_port, None, "off by default");
    assert_eq!(plain.guest.post("/v1/opens/check", Value::Null).await.status, 401);
    assert_eq!(ann.post("/v1/opens/check", Value::Null).await.json(), json!({ "address": null, "result": "no_address" }));
    plain.server.stop().await;

    // Nothing listens at this address, and the check asks no other.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let address = format!("https://127.0.0.1:{closed}");
    let config = Config { opens_url: Some(address.parse().unwrap()), opens_port: Some(0), ..plain.config };
    assert!(!config.allow_internet);
    let server = slim_email_server::start(&config).await.unwrap();
    let ann = Client { port: server.port, ..ann };
    let other = json!({ "address": "https://192.0.2.1", "url": "https://192.0.2.1" });
    assert_eq!(ann.post("/v1/opens/check", other).await.json(), json!({ "address": address, "result": "not_reachable" }));

    let port = server.opens_port.unwrap();
    if let Ok(ip) = slim_email_server::net::own_address() {
        assert!(tokio::net::TcpStream::connect((ip, port)).await.is_err(), "reachable from the network");
    }
    let ask = async |path: &str| {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n", ann.token);
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        String::from_utf8_lossy(&answer).into_owned()
    };
    let image = format!("/o/{}.gif", "0".repeat(32));
    assert!(ask(&image).await.starts_with("HTTP/1.1 200"));
    for path in ["/", "/v1/info", "/v1/devices", "/v1/sync"] {
        let answer = ask(path).await;
        assert!(answer.starts_with("HTTP/1.1 404") && answer.ends_with("\r\n\r\n"), "{path}: {answer}");
    }
    assert_eq!(ann.get(&image).await.code(), "not_found");
    // An unknown token, handed over by a program that serves the image itself.
    server.record_open(&"0".repeat(32), slim_email_server::now_ms()).await.unwrap();
    server.stop().await;
}

const TEST: &str = "/v1/notifications/test";

#[tokio::test]
async fn a_notification_token_opens_the_stream_and_nothing_else() {
    let Running { server, link, guest, dir: _dir, .. } = start().await;
    let (laptop, _) = guest.set_up(&link).await;
    let id = link.server_id.clone().unwrap();
    assert_eq!(laptop.post(TEST, Value::Null).await.code(), "not_found");
    let subscription = subscribe(&laptop).await;
    let token = subscription["token"].as_str().unwrap();

    let thief = Client { token: token.into(), ..guest.clone() };
    for (method, path) in [
        ("GET", "/v1/devices"),
        ("GET", "/v1/recovery-key"),
        ("GET", "/v1/events"),
        ("POST", "/v1/rpc/list_accounts"),
        ("POST", "/v1/logout"),
        ("POST", "/v1/pairing"),
        ("POST", TEST),
        ("DELETE", "/v1/notifications/subscription"),
    ] {
        let answer = thief.send(method, path, &[("content-type", "application/json")], b"{}").await;
        assert!(matches!(answer.status, 401 | 404 | 405), "{method} {path}: {}", answer.status);
        assert_ne!(answer.code(), "", "{method} {path} is a route");
    }
    // And no other token opens the stream.
    for wrong in [&laptop.token, "", "n_wrong"] {
        assert_eq!(listen(&guest, wrong, None, &id).await.err(), Some(401));
    }
    assert_eq!(listen(&guest, token, None, "another").await.err(), Some(421));
    assert!(listen(&guest, token, None, &id).await.is_ok());

    let again = async || {
        let body = br#"{"transport":"socket","platform":"android","show":"none"}"#;
        laptop.send("PUT", "/v1/notifications/subscription", &[("content-type", "application/json")], body).await
    };
    let mut last = again().await;
    for _ in 0..10 {
        last = again().await;
    }
    assert_eq!((last.status, last.code()), (429, "too_many_attempts".into()));
    server.stop().await;
}

#[tokio::test]
async fn notifications_wait_for_a_device_and_end_with_it() {
    let Running { server, link, guest, dir: _dir, .. } = start().await;
    let (laptop, _) = guest.set_up(&link).await;
    let id = link.server_id.clone().unwrap();
    let phone_login = guest.log_in(PASSWORD).await.json();
    let phone = guest.with_token(&phone_login);
    let subscription = subscribe(&phone).await;
    let (token, start) = (subscription["token"].as_str().unwrap(), subscription["cursor"].as_i64());

    // It is away.
    assert_eq!(phone.post(TEST, Value::Null).await.status, 204);
    let mut stream = listen(&guest, token, start, &id).await.unwrap();
    let first = heard(&mut stream).await.unwrap();
    assert_eq!(first["type"], "test");
    // It wasn't acknowledged, so it comes again. The new stream ends the old.
    let mut second = listen(&guest, token, start, &id).await.unwrap();
    assert_eq!(heard(&mut second).await.unwrap(), first);
    assert_eq!(heard(&mut stream).await, Err(4000));
    second.send(Message::text(r#"{"type":"ping"}"#)).await.unwrap();
    assert_eq!(heard(&mut second).await.unwrap(), json!({ "type": "pong" }));
    second.send(Message::text(json!({ "type": "ack", "cursor": first["cursor"] }).to_string())).await.unwrap();
    // One while it listens.
    assert_eq!(phone.post(TEST, Value::Null).await.status, 204);
    let next = heard(&mut second).await.unwrap();
    assert!(next["cursor"].as_i64() > first["cursor"].as_i64());
    let mut third = listen(&guest, token, None, &id).await.unwrap();
    assert_eq!(heard(&mut third).await.unwrap(), next, "the first was dealt with");

    // Another device's stream stays when this one is revoked.
    let other = subscribe(&laptop).await["token"].as_str().unwrap().to_string();
    let mut other = listen(&guest, &other, None, &id).await.unwrap();
    let path = format!("/v1/devices/{}", phone_login["deviceId"].as_str().unwrap());
    assert_eq!(laptop.send("DELETE", &path, &[], b"").await.status, 204);
    let revoked = std::time::Instant::now();
    assert_eq!(heard(&mut third).await, Err(4001));
    assert!(revoked.elapsed() < Duration::from_secs(2), "at once");
    assert_eq!(listen(&guest, token, None, &id).await.err(), Some(401));

    assert_eq!(laptop.post(TEST, Value::Null).await.status, 204);
    assert_eq!(heard(&mut other).await.unwrap()["type"], "test");
    assert_eq!(laptop.send("DELETE", "/v1/notifications/subscription", &[], b"").await.status, 204);
    assert_eq!(heard(&mut other).await, Err(4001));

    let token = subscribe(&laptop).await["token"].as_str().unwrap().to_string();
    let mut stream = listen(&guest, &token, None, &id).await.unwrap();
    let stopping = tokio::spawn(server.stop());
    assert_eq!(heard(&mut stream).await, Err(1001));
    drop(stream);
    stopping.await.unwrap();
}

#[tokio::test]
async fn a_server_that_sleeps_takes_no_subscriptions() {
    let dir = tempfile::tempdir().unwrap();
    let outside = Outside { sleeps: true, ..Outside::default() };
    let server = slim_email_server::start_with(&config(&dir), outside).await.unwrap();
    let link = ConnectLink::parse(&server.link().unwrap().0).unwrap();
    let (laptop, _) = Client::new(&link, server.port).set_up(&link).await;
    let body = br#"{"transport":"socket","platform":"android","show":"full"}"#;
    let headers = [("content-type", "application/json")];
    let answer = laptop.send("PUT", "/v1/notifications/subscription", &headers, body).await;
    assert_eq!((answer.status, answer.code()), (409, "wrong_state".into()));
    assert_eq!(laptop.post(TEST, Value::Null).await.code(), "not_found");
    server.stop().await;
}

#[tokio::test]
async fn a_device_can_change_to_a_relay_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(&dir);
    let server = slim_email_server::start(&config).await.unwrap();
    let link = ConnectLink::parse(&server.link().unwrap().0).unwrap();
    let (laptop, _) = Client::new(&link, server.port).set_up(&link).await;
    // Nothing answers there.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let example: Value = serde_json::from_str(include_str!("../relay/test/vector.json")).unwrap();
    let key = example["publicKey"].as_str().unwrap();
    let put = async |laptop: &Client, relay: &str, key: &str| {
        let body = json!({ "transport": "relay", "platform": "android", "relay": relay, "relayAddress": "abc", "publicKey": key, "show": "sender" });
        let headers = [("content-type", "application/json")];
        laptop.send("PUT", "/v1/notifications/subscription", &headers, body.to_string().as_bytes()).await
    };
    let state = async |laptop: &Client| laptop.get("/v1/notifications/subscription").await;
    let near = format!("https://127.0.0.1:{closed}");
    // Not in the home network, unless the owner allows it.
    for (relay, key) in [(&*near, key), ("http://relay.example", key), (&*near, "AAAA")] {
        assert_eq!(put(&laptop, relay, key).await.code(), "invalid", "{relay}");
    }
    assert_eq!(state(&laptop).await.code(), "not_found");
    server.stop().await;

    config.allow_local_relay = true;
    let server = slim_email_server::start(&config).await.unwrap();
    let (laptop, id) = (Client { port: server.port, ..laptop }, link.server_id.clone().unwrap());
    let subscription = subscribe(&laptop).await;
    let mut stream: Stream = listen(&laptop, subscription["token"].as_str().unwrap(), None, &id).await.unwrap();
    let changed = put(&laptop, &near, key).await;
    assert_eq!((changed.status, &changed.json()["id"]), (200, &subscription["id"]));
    assert_eq!(heard(&mut stream).await, Err(4000));
    let refused = listen(&laptop, changed.json()["token"].as_str().unwrap(), None, &id).await;
    assert_eq!(refused.err(), Some(401), "it goes one way only");
    let now = state(&laptop).await.json();
    assert_eq!((&now["transport"], &now["show"], &now["failingSince"]), (&json!("relay"), &json!("sender"), &Value::Null));
    assert_eq!(now["failingReason"], Value::Null);

    // The relay is away; the server goes on, says so, and keeps the message.
    assert_eq!(laptop.post(TEST, Value::Null).await.status, 204);
    for tries in 0.. {
        if state(&laptop).await.json()["failingSince"].is_i64() {
            break;
        }
        assert!(tries < 100, "it doesn't say that the relay is away");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let back = subscribe(&laptop).await;
    let mut stream = listen(&laptop, back["token"].as_str().unwrap(), back["cursor"].as_i64(), &id).await.unwrap();
    assert_eq!(heard(&mut stream).await.unwrap()["type"], "test");
    let now = state(&laptop).await.json();
    assert_eq!((&now["transport"], &now["scope"], &now["tabs"]), (&json!("socket"), &json!("shared"), &Value::Null));

    // Which mail this device announces.
    let choose = async |scope: Value, tabs: Value| {
        let body = json!({ "transport": "socket", "platform": "android", "show": "full", "scope": scope, "tabs": tabs });
        let headers = [("content-type", "application/json")];
        laptop.send("PUT", "/v1/notifications/subscription", &headers, body.to_string().as_bytes()).await
    };
    // Tabs that don't exist drop out. Without any left, the shared settings count.
    for (tabs, scope, left) in [
        (json!(["important", "split:99"]), json!("tabs"), json!(["important"])),
        (json!(["split:99"]), json!("shared"), Value::Null),
    ] {
        for now in [choose(json!("tabs"), tabs).await.json(), state(&laptop).await.json()] {
            assert_eq!((&now["scope"], &now["tabs"]), (&scope, &left));
        }
    }
    for (scope, tabs) in
        [(json!("some"), Value::Null), (json!("tabs"), Value::Null), (json!("tabs"), json!([])), (json!("all"), json!([""]))]
    {
        assert_eq!(choose(scope.clone(), tabs).await.code(), "invalid", "{scope}");
    }
    server.stop().await;
}
