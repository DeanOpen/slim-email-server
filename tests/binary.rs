//! The program itself: how it starts, stops, and is managed from its shell.
#![cfg(unix)]

mod common;

use comail_protocol::connect::{ConnectLink, LinkKind};
use common::Client;
use serde_json::{Value, json};
use std::net::TcpListener;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Setup {
    dir: tempfile::TempDir,
    port: u16,
}

impl Setup {
    fn new() -> Setup {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("Library")).unwrap();
        Setup { dir, port }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slim-email-server"));
        command
            .args(args)
            .current_dir(self.dir.path())
            .env_clear()
            // Start at sign-in is set up in here, not for the person who runs the tests.
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("SLIM_EMAIL_DATA_DIR", self.dir.path().join("data"))
            .env("SLIM_EMAIL_KEY_FILE", self.dir.path().join("keys/server.key"))
            .env("SLIM_EMAIL_PORT", self.port.to_string());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }

    fn error(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(!output.status.success(), "{args:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(args)).unwrap()
    }

    fn link(&self, args: &[&str]) -> ConnectLink {
        ConnectLink::parse(self.json(args)["link"].as_str().unwrap()).unwrap()
    }

    fn serve(&self) -> Server {
        let log = std::fs::File::options().create(true).append(true).open(self.dir.path().join("log")).unwrap();
        let mut command = self.command(&[]);
        let server = Server(command.stdout(log.try_clone().unwrap()).stderr(log).stdin(Stdio::null()).spawn().unwrap());
        let end = Instant::now() + Duration::from_secs(20);
        while !self.run(&["healthcheck"]).status.success() {
            assert!(Instant::now() < end, "the server didn't start: {}", self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
        server
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }
}

struct Server(Child);

impl Server {
    /// Ask it to stop, as Docker does. True when it ended well and soon.
    fn stop(mut self) -> bool {
        assert!(Command::new("kill").arg(self.0.id().to_string()).status().unwrap().success());
        let end = Instant::now() + Duration::from_secs(9);
        while Instant::now() < end {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_manages_it_from_its_machine() {
    let setup = Setup::new();
    assert!(setup.error(&["healthcheck"]).contains("doesn't answer"));
    let server = setup.serve();
    assert!(setup.error(&[]).contains("another server"));

    let link = setup.link(&["link", "--json"]);
    assert_eq!(link.kind, LinkKind::Setup);
    assert!(link.url.ends_with(&format!(":{}", setup.port)));
    let guest = Client::new(&link, setup.port);
    let (ann, recovery_key) = guest.set_up(&link).await;
    // Without a terminal, as through `docker exec`.
    let shown = setup.ok(&["link"]);
    assert!(shown.contains("slimemail://pair?") && shown.contains('█'), "{shown}");

    let phone = setup.link(&["link", "--json"]);
    let claim = json!({ "code": phone.code.expose(), "deviceName": "Phone" });
    let claimed = guest.post("/v1/pairing/claim", claim).await.json();
    let id = claimed["deviceId"].as_str().unwrap();
    assert!(setup.ok(&["devices"]).contains(id));
    setup.ok(&["revoke", id]);
    assert_eq!(guest.with_token(&claimed).get("/v1/devices").await.status, 401);
    assert!(setup.error(&["revoke", id]).contains("no such device"));

    // The commands don't need the server's own settings.
    let mut bare = setup.command(&["link", "--json"]);
    let output = bare.env_remove("SLIM_EMAIL_PORT").output().unwrap();
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(reply["url"].as_str().unwrap().ends_with(&format!(":{}", setup.port)), "{reply}");
    let ten_minutes = slim_email_server::now_ms() + 10 * 60 * 1000;
    assert!((ten_minutes - 60_000..=ten_minutes).contains(&reply["expiresAt"].as_i64().unwrap()));
    assert_eq!(reply["fingerprint"], link.fingerprint.as_ref().unwrap().as_str());

    // A reinstalled app is a new device; the others stay.
    let connect = async |args: &[&str]| {
        let link = setup.link(args);
        let claim = json!({ "code": link.code.expose(), "deviceName": "New" });
        let answer = guest.post("/v1/pairing/claim", claim.clone()).await;
        assert_eq!(guest.post("/v1/pairing/claim", claim).await.code(), "wrong_code");
        guest.with_token(&answer.json())
    };
    let again = connect(&["link", "--json"]).await;
    assert_eq!((again.get("/v1/devices").await.status, ann.get("/v1/devices").await.status), (200, 200));
    let safe = connect(&["link", "--json", "--revoke-others"]).await;
    assert_eq!((again.get("/v1/devices").await.status, ann.get("/v1/devices").await.status), (401, 401));
    assert_eq!(safe.get("/v1/devices").await.json().as_array().unwrap().len(), 1);

    let reset = setup.ok(&["reset-password"]);
    let password = reset.lines().find_map(|line| line.strip_prefix("New password: ")).unwrap();
    assert_eq!(safe.get("/v1/devices").await.status, 401);
    assert_eq!(guest.log_in(password).await.status, 200);
    assert!(setup.ok(&["new-recovery-key"]).contains("New recovery key: "));
    setup.ok(&["storage-limit", "500"]);
    assert!(setup.error(&["storage-limit", "-1"]).contains("MB"));
    assert!(server.stop());

    // The log names no secret.
    let log = setup.log();
    assert!(log.contains("no owner yet"), "{log}");
    for secret in [link.code.expose(), phone.code.expose(), password, &ann.token, &recovery_key, common::PASSWORD, "slimemail://"]
    {
        assert!(!log.contains(secret));
    }

    std::fs::remove_file(setup.dir.path().join("keys/server.key")).unwrap();
    assert!(setup.error(&[]).contains("server key is missing"));
}

#[tokio::test(flavor = "multi_thread")]
async fn one_folder_and_a_secret_are_enough_and_the_address_may_change() {
    let mut setup = Setup::new();
    let with = |setup: &Setup, key: &str, outside: &str, args: &[&str]| {
        let mut command = setup.command(args);
        command.env_remove("SLIM_EMAIL_KEY_FILE").env("SLIM_EMAIL_KEY", key);
        command.env("RUNPOD_PUBLIC_IP", "192.0.2.7").env(format!("RUNPOD_TCP_PORT_{}", setup.port), outside);
        command
    };
    let key = "q83vEjRWeJCrze8SNFZ4kKvN7xI0VniQq83vEjRWeJA=";
    let link = |setup: &Setup| {
        let output = with(setup, key, "1", &["link", "--json"]).output().unwrap();
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        ConnectLink::parse(reply["link"].as_str().unwrap()).unwrap()
    };
    let start = |setup: &Setup, outside: &str| {
        let server = Server(with(setup, key, outside, &[]).stderr(Stdio::null()).spawn().unwrap());
        let end = Instant::now() + Duration::from_secs(20);
        while !setup.run(&["healthcheck"]).status.success() {
            assert!(Instant::now() < end, "the server didn't start");
            std::thread::sleep(Duration::from_millis(50));
        }
        server
    };

    let server = start(&setup, "13007");
    let first = link(&setup);
    assert_eq!(first.url, "https://192.0.2.7:13007");
    let (ann, _) = Client::new(&first, setup.port).set_up(&first).await;
    let id = ann.get("/v1/info").await.json()["serverId"].clone();
    assert!(server.stop());
    assert!(!setup.dir.path().join("keys").exists());
    let other = with(&setup, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", "1", &[]).output().unwrap();
    assert!(String::from_utf8_lossy(&other.stderr).contains("not the server key"));

    // The same server elsewhere: devices know it again and stay signed in.
    setup.port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let server = start(&setup, "24118");
    let moved = link(&setup);
    assert_eq!((moved.url.as_str(), &moved.fingerprint), ("https://192.0.2.7:24118", &first.fingerprint));
    let ann = Client { port: setup.port, ..ann };
    assert_eq!(ann.get("/v1/info").await.json()["serverId"], id);
    assert_eq!(ann.get("/v1/devices").await.json().as_array().unwrap().len(), 1);
    assert!(server.stop());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_desktop_app_runs_it_on_this_computer() {
    let setup = Setup::new();
    let status = setup.json(&["host", "status"]);
    let stopped = json!({ "supported": true, "state": "stopped", "error": null, "url": null, "startAtSignIn": false, "hasOwner": false, "installCommand": null });
    assert_eq!(status, stopped);

    // Its usual port is taken: it finds another and keeps it.
    let taken = TcpListener::bind(("0.0.0.0", setup.port)).unwrap();
    let started = setup.json(&["host", "start", "--at-sign-in"]);
    assert_eq!((&started["state"], &started["startAtSignIn"]), (&json!("running"), &json!(true)), "{started}");
    let link = setup.link(&["host", "link", "--json"]);
    assert_eq!(started["url"], link.url.as_str());
    let port = link.url.rsplit(':').next().unwrap().parse().unwrap();
    assert_ne!(port, setup.port);
    let (laptop, _) = Client::new(&link, port).set_up(&link).await;
    let mut stopped = stopped;
    stopped["hasOwner"] = true.into();

    // Starting again changes only what happens at sign-in.
    let again = setup.json(&["host", "start"]);
    assert_eq!((&again["state"], &again["url"], &again["startAtSignIn"]), (&json!("running"), &started["url"], &json!(false)));
    assert_eq!(setup.json(&["host", "stop"]), stopped);
    drop(taken);

    // A reinstalled app finds the server that is here, and gets back into it.
    assert_eq!(setup.json(&["host", "status"]), stopped);
    let started = setup.json(&["host", "start", "--at-sign-in"]);
    assert_eq!((&started["url"], &started["hasOwner"]), (&json!(link.url), &json!(true)));
    let back = setup.link(&["host", "link", "--json"]);
    assert_eq!((back.kind, &back.fingerprint), (LinkKind::Pair, &link.fingerprint));
    let claim = json!({ "code": back.code.expose(), "deviceName": "Again" });
    assert_eq!(Client::new(&back, port).post("/v1/pairing/claim", claim).await.json()["login"], "ann");
    assert_eq!(laptop.get("/v1/devices").await.json().as_array().unwrap().len(), 2);
    assert_eq!(setup.json(&["host", "stop"]), stopped);

    let _taken = TcpListener::bind(("0.0.0.0", port)).unwrap();
    let failed = setup.json(&["host", "start"]);
    assert_eq!(failed["state"], "failed");
    assert!(failed["error"]["message"].as_str().unwrap().contains(&port.to_string()));
}
