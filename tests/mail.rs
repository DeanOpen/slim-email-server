//! Real mail through the server, in and out. Needs Docker, Python, OpenSSL and
//! curl:
//!
//!     cargo test --test mail -- --ignored
#![cfg(unix)]

mod common;

use comail_core::accounts::credentials::{CredentialStore, Credentials};
use comail_core::config::Paths;
use comail_core::{Core, CoreOptions, moving};
use comail_protocol::connect::{ConnectLink, RecoveryKey};
use comail_protocol::moving::MoveSecrets;
use comail_protocol::secret::Secret;
use common::{Client, PASSWORD, Stream, files, heard, listen, subscribe};
use futures_util::SinkExt;
use serde_json::{Value, json};
use slim_email_server::config::{Config, KeySource};
use slim_email_server::{Handle, backup, now_ms};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// A mailbox in a container of our own, and a mail server that keeps what it
/// is given.
struct MailServers {
    container: String,
    imap_port: u16,
    smtp_port: u16,
    smtp: Child,
    delivered: PathBuf,
}

fn output(command: &mut Command) -> String {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

impl MailServers {
    fn start(dir: &Path) -> MailServers {
        let (certificate, key) = (dir.join("smtp.crt"), dir.join("smtp.key"));
        let mut openssl = Command::new("openssl");
        openssl.args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=localhost", "-keyout"]);
        openssl.arg(&key).args(["-addext", "subjectAltName=DNS:localhost,DNS:host.docker.internal"]);
        output(openssl.arg("-out").arg(&certificate));
        // The container's mail server has a user of its own.
        output(Command::new("chmod").arg("644").arg(&key));
        let delivered = dir.join("delivered");
        // The engine's own, with a free port instead of its fixed one.
        let smtp_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let sink = concat!(env!("CARGO_MANIFEST_DIR"), "/vendor/comail/src-tauri/crates/comail-core/tests/support/smtp_sink.py");
        let script = std::fs::read_to_string(sink).unwrap();
        assert!(script.contains("PORT = 10588"));
        let sink = dir.join("smtp_sink.py");
        std::fs::write(&sink, script.replace("PORT = 10588", &format!("PORT = {smtp_port}"))).unwrap();
        let mut python = Command::new("python3");
        let smtp = python.arg(sink).arg(&delivered).arg(&certificate).arg(&key).stdout(Stdio::null()).spawn().unwrap();

        let mut docker = Command::new("docker");
        docker.args(["run", "-d", "--rm", "--label", "slim-email-server-test", "-e", "USER_PASSWORD={plain}pass"]);
        for (file, name) in [(&certificate, "crt"), (&key, "key")] {
            docker.args(["-v", &format!("{}:/etc/dovecot/ssl/tls.{name}:ro", file.canonicalize().unwrap().display())]);
        }
        let container = output(docker.args(["-p", "127.0.0.1::31993", "dovecot/dovecot:latest"]));
        let port = output(Command::new("docker").args(["port", &container, "31993"]));
        let imap_port = port.lines().next().unwrap().rsplit(':').next().unwrap().parse().unwrap();
        MailServers { container, imap_port, smtp_port, smtp, delivered }
    }

    /// The first message has hello.txt with its content.
    fn assert_file_came_along(&self) {
        let (_, content) = files(&self.delivered).into_iter().find(|(path, _)| path.ends_with("1.eml")).unwrap();
        let text = String::from_utf8_lossy(&content).replace("\r\n", "\n");
        let (_, file) = text.split_once("filename=\"hello.txt\"").expect("a file is attached");
        assert!(file.split_once("\n\n").unwrap().1.starts_with("hello\n"), "{text}");
    }

    /// Put a message into the mailbox.
    fn receive(&self, dir: &Path, subject: &str, body: &str) {
        let date = chrono::Utc::now().to_rfc2822();
        let message = format!(
            "Message-ID: <{}@example.com>\r\nFrom: Bob <bob@example.com>\r\nTo: Ann <testuser@example.com>\r\n\
             Subject: {subject}\r\nDate: {date}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n",
            now_ms()
        );
        let file = dir.join("message.eml");
        std::fs::write(&file, message).unwrap();
        // Unread, as mail comes. curl would mark it as read.
        let script = "import imaplib, ssl, sys\n\
                      box = imaplib.IMAP4_SSL('127.0.0.1', int(sys.argv[1]), ssl_context=ssl._create_unverified_context())\n\
                      box.login('testuser', 'pass')\n\
                      assert box.append('INBOX', None, None, open(sys.argv[2], 'rb').read())[0] == 'OK'\n\
                      box.logout()";
        for attempt in 0.. {
            let mut python = Command::new("python3");
            let done = python.args(["-I", "-c", script, &self.imap_port.to_string()]).arg(&file).output().unwrap();
            if done.status.success() {
                return;
            }
            assert!(attempt < 40, "{}", String::from_utf8_lossy(&done.stderr));
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// All that was sent, without the line breaks and signs of its encoding.
    fn delivered(&self) -> Vec<String> {
        let mails = files(&self.delivered).into_iter().filter(|(path, _)| path.extension().is_some_and(|kind| kind == "eml"));
        mails
            .map(|(_, mail)| String::from_utf8_lossy(&mail).replace("=\r\n", "").replace("=\n", "").replace("=3D", "="))
            .collect()
    }

    /// The subjects of all that was sent.
    fn sent(&self) -> Vec<String> {
        let all = files(&self.delivered);
        let mails = all.into_iter().filter(|(path, _)| path.extension().is_some_and(|kind| kind == "eml"));
        let mut subjects: Vec<_> = mails
            .map(|(_, mail)| {
                let mail = String::from_utf8_lossy(&mail).into_owned();
                mail.lines().find_map(|line| line.strip_prefix("Subject: ")).unwrap().trim().to_string()
            })
            .collect();
        subjects.sort();
        subjects
    }
}

impl Drop for MailServers {
    fn drop(&mut self) {
        let _ = self.smtp.kill();
        let _ = self.smtp.wait();
        let _ = Command::new("docker").args(["rm", "-f", "-v", &self.container]).output();
    }
}

fn config(dir: &Path) -> Config {
    let mut config = Config::new(dir.join("data"), KeySource::File(dir.join("keys/server.key")));
    config.port = 0;
    config.opens_url = Some("https://o.example.com".parse().unwrap());
    config.opens_port = Some(0);
    config
}

async fn ok(client: &Client, command: &str, args: Value) -> Value {
    let answer = client.rpc(command, args).await;
    assert_eq!(answer.status, 200, "{command}: {}", answer.json());
    answer.json()
}

/// Wait until the inbox shows `subject`; returns its thread.
async fn thread(client: &Client, subject: &str) -> i64 {
    for _ in 0..120 {
        let inbox = ok(client, "list_threads", json!({ "view": "inbox" })).await;
        let threads = inbox["threads"].as_array().or(inbox.as_array()).cloned().unwrap_or_default();
        if let Some(found) = threads.iter().find(|thread| thread.to_string().contains(subject)) {
            return found["id"].as_i64().or(found["threadId"].as_i64()).expect("an id");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{subject} didn't arrive");
}

async fn schedule(client: &Client, account: i64, subject: &str, send_at: i64, attachment: Option<Value>) {
    let draft = json!({ "args": {
        "accountId": account, "to": [{ "name": null, "email": "bob@example.com" }], "cc": [], "bcc": [],
        "subject": subject, "bodyText": "Zanzibar body", "mode": "new", "attachments": attachment.into_iter().collect::<Vec<_>>()
    } });
    let saved = ok(client, "save_draft", draft).await;
    let draft = saved.as_i64().or(saved["draftId"].as_i64()).unwrap_or_else(|| panic!("{saved}"));
    ok(client, "queue_send", json!({ "args": { "draftId": draft, "sendAt": send_at } })).await;
}

/// What the sent message `subject` says about being opened.
async fn opens(client: &Client, subject: &str) -> Value {
    let sent = ok(client, "list_threads", json!({ "view": "sent" })).await;
    let threads = sent["threads"].as_array().or(sent.as_array()).cloned().unwrap_or_default();
    let thread = threads.iter().find(|thread| thread.to_string().contains(subject)).expect("it is among the sent mail");
    let id = thread["id"].as_i64().or(thread["threadId"].as_i64()).unwrap();
    let thread = ok(client, "get_thread", json!({ "threadId": id })).await;
    let messages = thread["messages"].as_array().unwrap();
    messages.iter().find(|message| message["subject"] == subject).unwrap()["opens"].clone()
}

async fn sleep_until(time: i64) {
    tokio::time::sleep(Duration::from_millis((time - now_ms()).max(0) as u64)).await;
}

fn link(server: &Handle) -> ConnectLink {
    ConnectLink::parse(&server.link().unwrap().0).unwrap()
}

fn assert_nothing_readable(folder: &Path) {
    let stored = files(folder);
    assert!(stored.len() > 3);
    for (path, content) in stored {
        for text in ["Zanzibar", "Kilimanjaro", "testuser@example.com"] {
            assert!(!content.windows(text.len()).any(|part| part == text.as_bytes()), "{text} in {}", path.display());
        }
    }
}

#[test]
#[ignore = "needs Docker, Python, OpenSSL and curl"]
fn mail_goes_out_once_and_survives_moving_reinstalling_and_restoring() {
    // The test servers' certificates are made up. Set before any thread starts.
    unsafe { std::env::set_var("COMAIL_TLS_INSECURE", "1") };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(scenario());
    runtime.block_on(move_scenario());
}

#[test]
#[ignore = "needs Docker, Python, OpenSSL and curl"]
fn each_phone_hears_of_new_mail_once() {
    // The test servers' certificates are made up. Set before any thread starts.
    unsafe { std::env::set_var("COMAIL_TLS_INSECURE", "1") };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(notification_scenario());
}

fn account(mail: &MailServers) -> Value {
    json!({
        "email": "testuser@example.com", "displayName": "Ann", "username": "testuser", "password": "pass",
        "imapHost": "127.0.0.1", "imapPort": mail.imap_port, "smtpHost": "127.0.0.1", "smtpPort": mail.smtp_port
    })
}

async fn scenario() {
    let _ = tracing_subscriber::fmt().with_test_writer().with_env_filter("error,slim_email_server=info").try_init();
    let dir = tempfile::tempdir().unwrap();
    let mail = MailServers::start(dir.path());
    mail.receive(dir.path(), "Kilimanjaro plans", "Shall we climb it?");

    let config = config(dir.path());
    let server = slim_email_server::start(&config).await.unwrap();
    let first = link(&server);
    let (laptop, recovery_key) = Client::new(&first, server.port).set_up(&first).await;
    ok(&laptop, "add_account_password", json!({ "args": account(&mail) })).await;
    let account = ok(&laptop, "list_accounts", json!({})).await[0]["id"].as_i64().unwrap();
    let id = thread(&laptop, "Kilimanjaro plans").await;

    // A scheduled message with a file goes out with no device connected.
    let blob = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    assert_eq!(laptop.send("PUT", &format!("/v1/blobs/{blob}"), &[], b"hello").await.status, 204);
    let send_at = now_ms() + 15_000;
    schedule(&laptop, account, "Zanzibar one", send_at, Some(json!({ "blob": blob, "filename": "hello.txt" }))).await;
    let again = ConnectLink::parse(&server.link_revoking_others().unwrap().0).unwrap();
    assert_eq!(laptop.get("/v1/devices").await.status, 401);
    sleep_until(send_at - 2_000).await;
    assert!(mail.sent().is_empty(), "too early");
    sleep_until(send_at + 20_000).await;
    assert_eq!(mail.sent(), ["Zanzibar one"]);
    mail.assert_file_came_along();

    // The app was installed again: same mail, nothing sent twice.
    let claim = json!({ "code": again.code.expose(), "deviceName": "Laptop" });
    let guest = Client::new(&again, server.port);
    let laptop = guest.with_token(&guest.post("/v1/pairing/claim", claim).await.json());
    assert_eq!(thread(&laptop, "Kilimanjaro plans").await, id);

    // A backup made while a message waits, which goes out afterwards.
    let send_at = now_ms() + 30_000;
    schedule(&laptop, account, "Zanzibar two", send_at, None).await;
    server.stop().await;
    assert_nothing_readable(&config.data_dir);
    let file = dir.path().join("mail.backup");
    backup::create(&config, &file).unwrap();
    let server = slim_email_server::start(&config).await.unwrap();
    sleep_until(send_at + 20_000).await;
    assert_eq!(mail.sent(), ["Zanzibar one", "Zanzibar two"]);
    server.stop().await;

    // The machine is lost. Its backup and the recovery key are enough.
    let elsewhere = tempfile::tempdir().unwrap();
    let restored = self::config(elsewhere.path());
    backup::restore(&restored, &file, &RecoveryKey::parse(&recovery_key).unwrap()).unwrap();
    let server = slim_email_server::start(&restored).await.unwrap();
    let guest = Client { port: server.port, ..guest };
    let phone = guest.with_token(&guest.log_in(PASSWORD).await.json());
    let id = thread(&phone, "Kilimanjaro plans").await;
    assert!(ok(&phone, "get_thread", json!({ "threadId": id })).await.to_string().contains("climb"));
    // It still lists the second message, but doesn't send it again.
    tokio::time::sleep(Duration::from_secs(25)).await;
    assert_eq!(mail.sent().len(), 2);
    schedule(&phone, account, "Zanzibar three", now_ms() + 3_000, None).await;
    mail.receive(dir.path(), "News after the restore", "Hello again");
    thread(&phone, "News after the restore").await;
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(mail.sent(), ["Zanzibar one", "Zanzibar three", "Zanzibar two"]);

    // Holding mail back happens once, not at every start.
    schedule(&phone, account, "Zanzibar four", now_ms() + 12_000, None).await;
    server.stop().await;
    let server = slim_email_server::start(&restored).await.unwrap();
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(mail.sent().len(), 4);
    assert!(mail.delivered().iter().all(|mail| !mail.contains("/o/")), "nothing is tracked unless asked");

    // One that is tracked shows when its image was asked for.
    let phone = Client { port: server.port, ..phone };
    let draft = json!({ "args": {
        "accountId": account, "to": [{ "name": null, "email": "bob@example.com" }], "cc": [], "bcc": [],
        "subject": "Zanzibar five", "bodyText": "Zanzibar body", "bodyHtml": "<p>Zanzibar body</p>", "mode": "new",
        "attachments": [], "trackOpens": true
    } });
    let saved = ok(&phone, "save_draft", draft).await;
    let draft = saved.as_i64().or(saved["draftId"].as_i64()).unwrap();
    ok(&phone, "queue_send", json!({ "args": { "draftId": draft, "sendAt": now_ms() } })).await;
    tokio::time::sleep(Duration::from_secs(20)).await;
    let tracked: Vec<_> = mail.delivered().into_iter().filter(|mail| mail.contains("https://o.example.com/o/")).collect();
    assert_eq!((mail.sent().len(), tracked.len()), (5, 1));
    let (_, token) = tracked[0].split_once("https://o.example.com/o/").unwrap();
    let token = &token[..32];
    assert_eq!(opens(&phone, "Zanzibar five").await, json!({ "first": null, "last": null, "count": 0 }));
    let before = now_ms();
    for name in [token, "ffffffffffffffffffffffffffffffff"] {
        let url = format!("http://127.0.0.1:{}/o/{name}.gif", server.opens_port.unwrap());
        output(Command::new("curl").args(["-sSf", "-o", "/dev/null", "-A", "Zanzibar-app", &url]));
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let seen = opens(&phone, "Zanzibar five").await;
    assert_eq!(seen["count"], 1, "{seen}");
    assert!((before..=now_ms()).contains(&seen["first"].as_i64().unwrap()), "{seen}");
    server.stop().await;
    assert_nothing_readable(&restored.data_dir);
}

/// The computer's passwords, in memory.
#[derive(Default)]
struct Passwords(Mutex<HashMap<String, String>>);

impl CredentialStore for Passwords {
    fn store(&self, key: &str, secret: &str) -> comail_core::error::Result<()> {
        self.0.lock().unwrap().insert(key.into(), secret.into());
        Ok(())
    }
    fn load(&self, key: &str) -> comail_core::error::Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn delete(&self, key: &str) -> comail_core::error::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

/// A computer hands a scheduled message with a file over to the server. Both
/// go on running, no device is connected, and one message arrives.
async fn move_scenario() {
    let dir = tempfile::tempdir().unwrap();
    let mail = MailServers::start(dir.path());
    mail.receive(dir.path(), "Kilimanjaro plans", "Shall we climb it?");

    let options = CoreOptions {
        credentials: Credentials::new(Passwords::default()),
        local_embeddings: false,
        mcp_server: false,
        ..CoreOptions::default()
    };
    let computer = Core::start_with(Paths::at(dir.path().join("computer")), options).await.unwrap();
    computer.notify_ui_ready();
    let run = async |command: &str, args: Value| -> Value {
        let reply = comail_api::dispatch(&computer, command, &args, Box::new(|_| {})).await;
        serde_json::from_str(&reply.unwrap_or_else(|error| panic!("{command}: {error}"))).unwrap()
    };
    run("add_account_password", json!({ "args": account(&mail) })).await;
    let id = run("list_accounts", json!({})).await[0]["id"].as_i64().unwrap();
    let file = dir.path().join("hello.txt");
    std::fs::write(&file, "hello").unwrap();
    let draft = json!({ "args": {
        "accountId": id, "to": [{ "name": null, "email": "bob@example.com" }], "cc": [], "bcc": [],
        "subject": "Zanzibar moved", "bodyText": "Zanzibar body", "mode": "new",
        "attachments": [{ "filePath": file, "filename": "hello.txt" }]
    } });
    let saved = run("save_draft", draft).await;
    let draft = saved.as_i64().or(saved["draftId"].as_i64()).unwrap();
    let send_at = now_ms() + 45_000;
    run("queue_send", json!({ "args": { "draftId": draft, "sendAt": send_at } })).await;

    let config = config(dir.path());
    let server = slim_email_server::start(&config).await.unwrap();
    let first = link(&server);
    let guest = Client::new(&first, server.port);
    let (laptop, _) = guest.set_up(&first).await;
    let put = async |path: &str, body: Value| {
        let body = body.to_string();
        let answer = laptop.send("PUT", path, &[("Content-Type", "application/json")], body.as_bytes()).await;
        assert_eq!(answer.status, 200, "{path}: {}", answer.json());
        answer.json()
    };

    // An abandoned attempt leaves nothing behind.
    let begin = |id: &str| json!({ "id": id, "computerName": "Laptop" });
    assert_eq!(guest.post("/v1/move", begin("first")).await.status, 401);
    assert_eq!(laptop.post("/v1/move", begin("first")).await.json()["state"], "open");
    assert_eq!(laptop.post("/v1/move/first/cancel", Value::Null).await.json()["state"], "cancelled");

    computer.begin_move("second").await.unwrap();
    assert!(computer.settle_actions(Duration::from_secs(20)).await.unwrap());
    let collected = computer.collect_move().await.unwrap();
    assert_eq!(laptop.post("/v1/move", begin("second")).await.status, 200);
    let status = put("/v1/move/second/bundle", serde_json::to_value(&collected.bundle).unwrap()).await;
    assert_eq!(status["receipt"]["missingBlobs"].as_array().unwrap().len(), 1);
    for (blob, path) in &collected.files {
        let content = computer.db.files().read(path).await.unwrap();
        assert_eq!(laptop.send("PUT", &format!("/v1/blobs/{}", blob.as_str()), &[], &content).await.status, 204);
    }
    let values = computer.collect_move_secrets(&collected.bundle).await.unwrap();
    let nonce = Secret::new("ab".repeat(32));
    let (digest, proof) = (moving::digest(&collected.bundle).unwrap(), moving::secrets_proof(&nonce, &values).unwrap());
    let secrets = serde_json::to_value(MoveSecrets { nonce, values }).unwrap();
    let receipt = put("/v1/move/second/secrets", secrets).await["receipt"].clone();
    assert_eq!((&receipt["bundleDigest"], &receipt["secretsProof"]), (&json!(digest), &json!(proof)));
    // Nothing is active before the commit.
    assert_eq!(ok(&laptop, "list_accounts", json!({})).await, json!([]));

    let wrong = json!({ "bundleDigest": "x", "secretsProof": proof });
    assert_eq!(laptop.post("/v1/move/second/commit", wrong).await.code(), "wrong_state");
    computer.committing_move("second", &collected.bundle, &digest, &proof).await.unwrap();
    let commit = json!({ "bundleDigest": digest, "secretsProof": proof });
    for _ in 0..2 {
        // Sent again, as after a lost answer.
        assert_eq!(laptop.post("/v1/move/second/commit", commit.clone()).await.json()["state"], "committed");
    }
    assert_eq!(laptop.post("/v1/move/second/cancel", Value::Null).await.code(), "wrong_state");
    assert_eq!(laptop.get("/v1/move/second").await.json()["state"], "committed");
    computer.hold_moved().await.unwrap();

    server.link_revoking_others().unwrap();
    sleep_until(send_at - 3_000).await;
    assert!(mail.sent().is_empty(), "too early");
    sleep_until(send_at + 30_000).await;
    assert_eq!(mail.sent(), ["Zanzibar moved"]);
    mail.assert_file_came_along();
    computer.shutdown(Duration::from_secs(5)).await;
    server.stop().await;
    assert_nothing_readable(&config.data_dir);
}

/// Nothing is said for a while. A ping shows that the stream still works.
async fn assert_silent(stream: &mut Stream, seconds: u64) {
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    stream.send(Message::text(r#"{"type":"ping"}"#)).await.unwrap();
    assert_eq!(heard(stream).await.unwrap()["type"], "pong");
}

async fn news(stream: &mut Stream) -> Value {
    heard(stream).await.expect("the stream ended")
}

/// New mail reaches each device once, and what one reads is gone on the other.
/// Neither the first sync nor a restore says anything.
async fn notification_scenario() {
    let dir = tempfile::tempdir().unwrap();
    let mail = MailServers::start(dir.path());
    mail.receive(dir.path(), "Kilimanjaro plans", "Shall we climb it?");
    let config = config(dir.path());
    let server = slim_email_server::start(&config).await.unwrap();
    let first = link(&server);
    let guest = Client::new(&first, server.port);
    let (laptop, recovery_key) = guest.set_up(&first).await;
    let mut settings = ok(&laptop, "get_settings", json!({})).await;
    settings["notificationScope"] = json!("all");
    ok(&laptop, "set_settings", json!({ "settings": settings })).await;
    let phone = guest.with_token(&guest.log_in(PASSWORD).await.json());
    let server_id = first.server_id.clone().unwrap();
    let open = async |device: &Client| {
        let subscription = subscribe(device).await;
        let token = subscription["token"].as_str().unwrap().to_string();
        (listen(&guest, &token, None, &server_id).await.unwrap(), token)
    };
    let ((mut on_laptop, _), (mut on_phone, token)) = (open(&laptop).await, open(&phone).await);

    ok(&laptop, "add_account_password", json!({ "args": account(&mail) })).await;
    thread(&laptop, "Kilimanjaro plans").await;
    assert_silent(&mut on_laptop, 15).await;
    assert_silent(&mut on_phone, 0).await;

    mail.receive(dir.path(), "Zanzibar ferry", "It leaves at nine.");
    let (seen, same) = tokio::join!(news(&mut on_laptop), news(&mut on_phone));
    assert_eq!((&seen["type"], &seen["title"]), (&json!("show"), &json!("Bob")), "{seen}");
    assert!(seen["body"].as_str().unwrap().starts_with("Zanzibar ferry"), "{seen}");
    assert_eq!(seen["key"], same["key"]);
    let id = thread(&laptop, "Zanzibar ferry").await;
    assert_eq!(seen["thread"], id);
    // Once.
    assert_silent(&mut on_laptop, 15).await;

    ok(&laptop, "perform_action", json!({ "args": { "kind": "mark_read", "threadIds": [id] } })).await;
    let gone = news(&mut on_phone).await;
    assert_eq!((&gone["type"], &gone["keys"]), (&json!("clear"), &json!([seen["key"]])));
    let done = json!({ "type": "ack", "cursor": gone["cursor"] });
    on_phone.send(Message::text(done.to_string())).await.unwrap();
    assert_silent(&mut on_phone, 0).await;

    // The phone is away while mail comes, and the server restarts.
    drop(on_phone);
    mail.receive(dir.path(), "Zanzibar hotel", "A room with a view.");
    let waited = news(&mut on_laptop).await;
    assert_eq!(waited["type"], "clear", "the laptop's own reading: {waited}");
    let waited = news(&mut on_laptop).await;
    assert!(waited["body"].as_str().unwrap().starts_with("Zanzibar hotel"), "{waited}");
    server.stop().await;
    assert_nothing_readable(&config.data_dir);
    let file = dir.path().join("mail.backup");
    backup::create(&config, &file).unwrap();
    let server = slim_email_server::start(&config).await.unwrap();
    let guest = Client { port: server.port, ..guest };
    let mut on_phone = listen(&guest, &token, gone["cursor"].as_i64(), &server_id).await.unwrap();
    assert_eq!(news(&mut on_phone).await["key"], waited["key"]);
    server.stop().await;

    // Restored elsewhere: old mail is no news, new mail is.
    let elsewhere = tempfile::tempdir().unwrap();
    let restored = self::config(elsewhere.path());
    backup::restore(&restored, &file, &RecoveryKey::parse(&recovery_key).unwrap()).unwrap();
    let server = slim_email_server::start(&restored).await.unwrap();
    let guest = Client { port: server.port, ..guest };
    let mut on_phone = listen(&guest, &token, gone["cursor"].as_i64(), &server_id).await.unwrap();
    let phone = Client { port: server.port, ..phone };
    thread(&phone, "Zanzibar hotel").await;
    assert_silent(&mut on_phone, 30).await;
    mail.receive(dir.path(), "Zanzibar sunset", "Bring a camera.");
    let seen = news(&mut on_phone).await;
    assert!(seen["body"].as_str().unwrap().starts_with("Zanzibar sunset"), "{seen}");
    server.stop().await;

    // Mail that comes while the server is stopped is told afterwards: a few
    // one by one, many as one count.
    for name in ["Zanzibar first", "Zanzibar second"] {
        mail.receive(dir.path(), name, "While you slept.");
    }
    let server = slim_email_server::start(&restored).await.unwrap();
    let guest = Client { port: server.port, ..guest };
    let mut on_phone = listen(&guest, &token, seen["cursor"].as_i64(), &server_id).await.unwrap();
    let missed = [news(&mut on_phone).await, news(&mut on_phone).await];
    for name in ["Zanzibar first", "Zanzibar second"] {
        assert!(missed.iter().any(|seen| seen["body"].as_str().is_some_and(|body| body.starts_with(name))), "{missed:?}");
    }
    server.stop().await;
    for number in 1..=11 {
        mail.receive(dir.path(), &format!("Zanzibar number {number}"), "One of many.");
    }
    let server = slim_email_server::start(&restored).await.unwrap();
    let guest = Client { port: server.port, ..guest };
    let mut on_phone = listen(&guest, &token, missed[1]["cursor"].as_i64(), &server_id).await.unwrap();
    let many = news(&mut on_phone).await;
    assert_eq!((&many["type"], &many["count"]), (&json!("more"), &json!(11)), "{many}");
    assert_silent(&mut on_phone, 15).await;
    server.stop().await;
    assert_nothing_readable(&restored.data_dir);
}

/// The finished image, with as much memory as people give it:
///
///     docker build --target server -t slim-email-server:check .
///     IMAGE=slim-email-server:check cargo test --test mail -- --ignored --nocapture meaning
#[test]
#[ignore = "needs Docker, Python and the image"]
fn mail_is_found_by_meaning() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(meaning_scenario());
}

async fn meaning_scenario() {
    let image = std::env::var("IMAGE").expect("IMAGE names the image to try");
    let model = std::env::var("MODEL").unwrap_or_else(|_| "english".into());
    let memory = std::env::var("MEMORY").unwrap_or_else(|_| "1g".into());
    let dir = tempfile::tempdir().unwrap();
    let mail = MailServers::start(dir.path());
    // In other words than the search below, and for one model in another language.
    let bill =
        if model == "english" { "The invoice for fixing the car is attached" } else { "Gửi anh hóa đơn sửa xe ô tô" };
    mail.receive(dir.path(), "From the workshop", bill);
    mail.receive(dir.path(), "Dinner", "Shall we cook pasta on Friday evening?");
    mail.receive(dir.path(), "Choir", "Rehearsal moves to the small hall on Monday.");
    // Long ones take the most memory.
    let long = "The committee discussed the timetable of the new library and its opening hours. ".repeat(200);
    for number in 0..8 {
        mail.receive(dir.path(), &format!("Minutes {number}"), &long);
    }

    let mut docker = Command::new("docker");
    docker.args(["run", "-d", "--label", "slim-email-server-test", "--read-only", "--tmpfs", "/tmp:size=128m,mode=1777"]);
    docker.args(["--cap-drop", "ALL", "--memory", &memory, "-p", "127.0.0.1::8787", "-v", "/data", "-v", "/keys"]);
    docker.args(["-e", "SLIM_EMAIL_PUBLIC_URL=https://127.0.0.1:8787"]);
    docker.args(["-e", "RUST_LOG=warn,slim_email_server=info,comail_core::embed=info"]);
    let container = Container(output(docker.args(["-e", &format!("SLIM_EMAIL_SMART_SEARCH={model}"), &image])));
    let port = output(Command::new("docker").args(["port", &container.0, "8787"]));
    let port = port.lines().next().unwrap().rsplit(':').next().unwrap().parse().unwrap();
    for tries in 0.. {
        if container.run(&["slim-email-server", "healthcheck"]).status.success() {
            break;
        }
        assert!(tries < 60, "it didn't start");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let link = container.run(&["slim-email-server", "link", "--json"]).stdout;
    let link: Value = serde_json::from_slice(&link).unwrap();
    let link = ConnectLink::parse(link["link"].as_str().unwrap()).unwrap();
    let (laptop, _) = Client::new(&link, port).set_up(&link).await;
    let mut account = account(&mail);
    account["imapHost"] = "host.docker.internal".into();
    account["smtpHost"] = "host.docker.internal".into();
    account["trustedCertificate"] = std::fs::read_to_string(dir.path().join("smtp.crt")).unwrap().into();
    ok(&laptop, "add_account_password", json!({ "args": account })).await;
    thread(&laptop, "From the workshop").await;

    let question = "automobile repair costs";
    let mut found = String::new();
    for _ in 0..600 {
        found = ok(&laptop, "search", json!({ "args": { "query": question } })).await.to_string();
        if found.contains("From the workshop") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!("{}", container.logs());
    assert!(found.contains("From the workshop"), "{found}");
    // The words of a message still come first.
    let words = ok(&laptop, "search", json!({ "args": { "query": "pasta" } })).await.to_string();
    assert!(words.contains("Dinner"), "{words}");
    // Until the long ones are read too.
    tokio::time::sleep(Duration::from_secs(40)).await;
    let peak = container.run(&["cat", "/sys/fs/cgroup/memory.peak", "/sys/fs/cgroup/memory.stat"]).stdout;
    let peak = String::from_utf8_lossy(&peak).into_owned();
    println!("peak and use: {}", peak.lines().take(3).collect::<Vec<_>>().join(", "));
    let events = String::from_utf8_lossy(&container.run(&["cat", "/sys/fs/cgroup/memory.events"]).stdout).replace('\n', ", ");
    println!("{events}");
    assert!(events.contains("oom_kill 0"));
}

struct Container(String);

impl Container {
    fn run(&self, command: &[&str]) -> std::process::Output {
        Command::new("docker").arg("exec").arg(&self.0).args(command).output().unwrap()
    }

    fn logs(&self) -> String {
        let logs = Command::new("docker").args(["logs", &self.0]).output().unwrap();
        String::from_utf8_lossy(&logs.stdout).into_owned() + &String::from_utf8_lossy(&logs.stderr)
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", "-v", &self.0]).output();
    }
}
