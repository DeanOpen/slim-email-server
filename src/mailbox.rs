//! Keeps the mail engine running and runs devices' commands on it.

use crate::config::{Config, SearchModel};
use crate::control::Control;
use crate::crypto::{self, Root};
use crate::engine::{Done, Engine, Events, MoveStep};
use crate::now_ms;
use crate::oauth::Broker;
use crate::server::Outside;
use anyhow::{Context, Result, ensure};
use comail_protocol::error::ApiError;
use comail_protocol::moving::MoveStatus;
use comail_protocol::ops::{OpsReply, OpsRequest};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OnceCell, Semaphore, broadcast, oneshot, watch};

/// Commands that may run at once.
const MOST_CALLS: usize = 32;
/// How long the result of a sign-in can be asked for.
const SIGN_IN_KEPT: i64 = 10 * 60 * 1000;
const UNUSED_KEPT: i64 = 24 * 60 * 60 * 1000;
const USED_KEPT: Duration = Duration::from_secs(5 * 60);

pub struct Mailbox {
    folder: PathBuf,
    control: Arc<Control>,
    key: [u8; 32],
    outside: Outside,
    smart_search: Option<SearchModel>,
    pub broker: Arc<Broker>,
    opens_base: Option<url::Url>,
    engine: OnceCell<Engine>,
    running: watch::Sender<bool>,
    stopped: AtomicBool,
    calls: Arc<Semaphore>,
    /// Held by a step of a move.
    moving: tokio::sync::Mutex<()>,
    /// Bytes on disk and when they were counted.
    used: Mutex<Option<(Instant, u64)>>,
    sign_ins: Mutex<HashMap<String, SignIn>>,
    notices: broadcast::Sender<(&'static str, Value)>,
}

struct SignIn {
    since: i64,
    result: Option<Result<String, String>>,
}

pub enum Outcome {
    Reply(String),
    /// The engine's error, as JSON.
    Failed(String),
    /// The user has to visit `url`; the command goes on, and its result can
    /// be asked for with `id`.
    SignIn {
        id: String,
        url: String,
    },
    MissingBlob,
    Busy,
}

pub enum SignInState {
    Waiting,
    Done(String),
    Failed(String),
}

pub fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("mail")
}

/// The key for everything in that folder.
pub fn key(root: &Root) -> [u8; 32] {
    root.derive("mail", b"")
}

impl Mailbox {
    pub fn new(config: &Config, control: Arc<Control>, key: [u8; 32], outside: Outside) -> Mailbox {
        Mailbox {
            opens_base: config.opens_url.clone(),
            smart_search: config.smart_search,
            folder: folder(&config.data_dir),
            control,
            key,
            outside,
            broker: Arc::default(),
            engine: OnceCell::new(),
            running: watch::channel(false).0,
            stopped: AtomicBool::new(false),
            calls: Arc::new(Semaphore::new(MOST_CALLS)),
            moving: Default::default(),
            used: Mutex::default(),
            sign_ins: Mutex::default(),
            notices: broadcast::channel(16).0,
        }
    }

    /// Start the engine, unless it runs. Every other call needs this first.
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        if self.engine.initialized() {
            return Ok(());
        }
        let this = self.clone();
        // In a task of its own: if the request goes away half-way, a second
        // engine must not start beside this one and send mail twice.
        tokio::spawn(async move {
            let start = || async {
                ensure!(!this.stopped.load(Ordering::SeqCst), "the server is stopping");
                let engine = Engine::start(
                    this.folder.clone(),
                    this.key,
                    this.control.clone(),
                    this.broker.clone(),
                    &this.outside,
                    this.opens_base.clone(),
                    this.smart_search,
                )
                .await?;
                // Here too: a server that is only woken for a minute at a time
                // never reaches the hourly round.
                if let Err(error) = engine.clean(now_ms() - UNUSED_KEPT).await {
                    tracing::error!("can't remove unused uploads: {error:#}");
                }
                Ok(engine)
            };
            this.engine.get_or_try_init(start).await?;
            this.running.send_replace(true);
            Ok(())
        })
        .await?
    }

    /// Stop the engine for good and close its database. Commands that still run
    /// get a moment to end. False when something was cut off.
    pub async fn stop(&self) -> bool {
        self.stopped.store(true, Ordering::SeqCst);
        // Waits for a start under way; afterwards none can begin.
        let _ = self.engine.get_or_try_init(|| async { Err(()) }).await;
        let ended = match self.engine.get() {
            Some(engine) => engine.stop().await,
            None => true,
        };
        let calls = tokio::time::timeout(Duration::from_secs(2), self.calls.acquire_many(MOST_CALLS as u32)).await;
        if let Some(engine) = self.engine.get()
            && let Err(error) = engine.close().await
        {
            tracing::error!("can't close the mail database: {error:#}");
        }
        ended && calls.is_ok()
    }

    /// Wait until the engine runs. It starts with the owner.
    pub async fn started(&self) -> Result<&Engine> {
        self.running.subscribe().wait_for(|running| *running).await?;
        self.engine()
    }

    pub fn engine(&self) -> Result<&Engine> {
        self.engine.get().context("the mail engine isn't running")
    }

    pub fn events(&self) -> Result<Events> {
        Ok(self.engine()?.events())
    }

    /// Events from the server itself.
    pub fn notices(&self) -> broadcast::Receiver<(&'static str, Value)> {
        self.notices.subscribe()
    }

    pub fn notify(&self, event: &'static str, payload: Value) {
        // Nobody listening is fine.
        let _ = self.notices.send((event, payload));
    }

    /// Run a command that passed [`crate::engine::check`]. It keeps running
    /// when the caller goes away, so a lost connection can't leave a change
    /// half made.
    pub async fn run(self: &Arc<Self>, command: String, args: Value, redirect: Option<String>) -> Result<Outcome> {
        let Ok(turn) = self.calls.clone().try_acquire_owned() else { return Ok(Outcome::Busy) };
        let id = crypto::random_id();
        let (url_sender, url) = oneshot::channel();
        let (done_sender, mut done) = oneshot::channel();
        let (this, sign_in) = (self.clone(), id.clone());
        tokio::spawn(async move {
            let opener = (this.clone(), sign_in.clone());
            let open_url = Box::new(move |url: String| {
                let (mailbox, id) = opener;
                mailbox.expect_sign_in(id);
                let _ = url_sender.send(url);
            });
            let result = match this.engine() {
                Ok(engine) => engine.run(&command, args, redirect, open_url).await,
                Err(error) => Err(error),
            };
            this.finish_sign_in(&sign_in, &result);
            let _ = done_sender.send(result);
            drop(turn);
        });
        tokio::select! {
            biased;
            result = &mut done => Ok(match result.context("the command crashed")?? {
                Done::Reply(reply) => Outcome::Reply(reply),
                Done::Failed(error) => Outcome::Failed(error),
                Done::MissingBlob => Outcome::MissingBlob,
            }),
            Ok(url) = url => Ok(Outcome::SignIn { id, url }),
        }
    }

    /// Apply a device's changes. Goes on when the caller goes away. `None` when
    /// too much is running.
    pub async fn apply(self: &Arc<Self>, request: OpsRequest) -> Result<Option<OpsReply>> {
        let Ok(turn) = self.calls.clone().try_acquire_owned() else { return Ok(None) };
        let this = self.clone();
        let applying = tokio::spawn(async move {
            let reply = this.engine()?.apply(request).await;
            drop(turn);
            reply
        });
        applying.await?.map(Some)
    }

    /// Take a step of a move. Steps wait for each other, and go on when the
    /// caller goes away. `None` when too much is running.
    pub async fn move_step(self: &Arc<Self>, step: MoveStep) -> Result<Option<Result<MoveStatus, ApiError>>> {
        let Ok(turn) = self.calls.clone().try_acquire_owned() else { return Ok(None) };
        let this = self.clone();
        let step = tokio::spawn(async move {
            let _alone = this.moving.lock().await;
            let answer = this.engine()?.move_step(step).await;
            drop(turn);
            answer
        });
        step.await?.map(Some)
    }

    /// Forget what devices began or uploaded a day ago and never used. Does
    /// nothing while the engine isn't running.
    pub async fn clean(&self) -> Result<()> {
        let Ok(engine) = self.engine() else { return Ok(()) };
        let _alone = self.moving.lock().await;
        engine.clean(now_ms() - UNUSED_KEPT).await
    }

    /// Roughly how much disk the mail takes. Counting walks every file, so
    /// the answer is kept for some minutes.
    pub async fn used_bytes(&self) -> Result<u64> {
        if let Some((since, bytes)) = *self.used.lock().unwrap()
            && since.elapsed() < USED_KEPT
        {
            return Ok(bytes);
        }
        let folder = self.folder.clone();
        let bytes = tokio::task::spawn_blocking(move || folder_size(&folder)).await?;
        *self.used.lock().unwrap() = Some((Instant::now(), bytes));
        Ok(bytes)
    }

    fn expect_sign_in(&self, id: String) {
        let now = now_ms();
        let mut sign_ins = self.sign_ins.lock().unwrap();
        sign_ins.retain(|_, sign_in| now - sign_in.since < SIGN_IN_KEPT);
        sign_ins.insert(id, SignIn { since: now, result: None });
    }

    fn finish_sign_in(&self, id: &str, result: &Result<Done>) {
        if let Some(sign_in) = self.sign_ins.lock().unwrap().get_mut(id) {
            sign_in.result = Some(match result {
                Ok(Done::Reply(reply)) => Ok(reply.clone()),
                Ok(Done::Failed(error)) => Err(error.clone()),
                Ok(Done::MissingBlob) | Err(_) => {
                    Err(json!({ "code": "internal", "message": "The server had a problem." }).to_string())
                }
            });
            let ok = matches!(sign_in.result, Some(Ok(_)));
            self.notify("signin:finished", json!({ "id": id, "ok": ok }));
        }
    }

    pub fn sign_in(&self, id: &str) -> Option<SignInState> {
        let sign_ins = self.sign_ins.lock().unwrap();
        Some(match &sign_ins.get(id)?.result {
            None => SignInState::Waiting,
            Some(Ok(reply)) => SignInState::Done(reply.clone()),
            Some(Err(error)) => SignInState::Failed(error.clone()),
        })
    }
}

fn folder_size(folder: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(folder) else { return 0 };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            // `DirEntry::metadata` doesn't follow links.
            Ok(meta) if meta.is_dir() => folder_size(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}
