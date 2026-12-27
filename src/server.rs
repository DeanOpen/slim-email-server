//! Starting and stopping the server, also from inside another program.

use crate::config::Config;
use crate::control::{self, Control};
use crate::crypto::Root;
use crate::http::{App, Links, Place, router};
use crate::notifications::Sender;
use crate::opens::{self, Opens};
use crate::tls::{self, Identity};
use crate::{container, engine, keys, mailbox, net};
use anyhow::{Context, Result};
use futures_util::future::BoxFuture;
use std::fs::File;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// The data folder, opened. Also used by the admin commands, beside a server
/// that is running.
pub struct Data {
    pub root: Root,
    pub control: Arc<Control>,
}

impl Data {
    pub fn open(config: &Config) -> Result<Data> {
        create_private(&config.data_dir)?;
        let root = keys::open_or_create(&config.data_dir, &config.key)?;
        let control = Control::open(&config.data_dir.join(control::FILE), &root.derive("control.db", b""))?;
        Ok(Data { root, control: Arc::new(control) })
    }

    /// Links to the server that uses this data, as it last started.
    pub fn links(&self, config: &Config) -> Result<Links> {
        let place = self.control.place()?.unwrap_or_else(|| Place::new(config, config.port));
        let identity = Identity::open(&self.control, config.certificate.as_ref())?;
        Ok(Links::new(place, identity.fingerprint, self.control.server_id()?))
    }
}

pub fn create_private(folder: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(folder).with_context(|| format!("can't create {}", folder.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(folder)?.permissions().mode();
        // Some network volumes don't have permissions; the content is
        // encrypted either way.
        if mode & 0o077 != 0
            && let Err(error) = std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
        {
            tracing::warn!("other users of this machine may list the data folder: {error}");
        }
    }
    Ok(())
}

/// Held by the one program that may use a data folder: two would send
/// scheduled mail twice.
pub struct Lock(#[allow(dead_code)] File);

pub const LOCK_FILE: &str = "server.lock";

impl Lock {
    /// `None` when another program holds it.
    pub fn take(config: &Config) -> Result<Option<Lock>> {
        let file = File::create(config.data_dir.join(LOCK_FILE))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Lock(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error).context("can't lock the data folder"),
        }
    }

    /// For a server that starts: others hold the lock for a moment to look.
    async fn wait(config: &Config) -> Result<Lock> {
        for _ in 0..20 {
            if let Some(lock) = Lock::take(config)? {
                return Ok(lock);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!("another server is using this data folder")
    }
}

/// What the program around the server can add. All of it is optional.
#[derive(Default, Clone)]
pub struct Outside {
    /// The data is an old copy: hold every unsent message for review, because
    /// it may have gone out since.
    pub restored: bool,
    /// Awaited before the server says that a login, device or password change
    /// is done. For a disk that can vanish: copy the data away, then return.
    pub settled: Option<Settled>,
    /// For a program that copies the data off this machine: up to which change
    /// ([`Handle::current_seq`]) that is done, 0 for none. Devices then keep
    /// their changes until [`Handle::set_backed_up`] says they are safe.
    pub backed_up: Option<i64>,
    /// The data may miss the last changes before the server stopped. Devices
    /// then hand theirs over again.
    pub new_epoch: bool,
    /// Asked before each message leaves, so the fact that it does can be saved
    /// off this machine first.
    pub send_fence: Option<Arc<dyn engine::SendFence>>,
    /// Brings back files that are kept off this machine.
    pub missing_file: Option<Arc<dyn engine::MissingFile>>,
    /// The host stops the server in between, so it can't hold streams open:
    /// devices can't subscribe to notifications.
    pub sleeps: bool,
}

pub type Settled = Arc<dyn Fn() -> BoxFuture<'static, Result<()>> + Send + Sync>;

/// A running server. It goes on until [`Handle::stop`]; dropping this doesn't
/// stop it.
pub struct Handle {
    app: Arc<App>,
    databases: Vec<(PathBuf, [u8; 32])>,
    tasks: Vec<JoinHandle<()>>,
    /// The https port it answers on.
    pub port: u16,
    /// The plain http port, on this machine only.
    pub local_http_port: Option<u16>,
    /// The port for opens, on this machine only.
    pub opens_port: Option<u16>,
    lock: Lock,
}

/// Start the server. Mail starts to sync in the background.
pub async fn start(config: &Config) -> Result<Handle> {
    start_with(config, Outside::default()).await
}

pub async fn start_with(config: &Config, outside: Outside) -> Result<Handle> {
    create_private(&config.data_dir)?;
    let lock = Lock::wait(config).await?;
    if let Some(warning) = container::check_folders(config)? {
        tracing::warn!("{warning}");
    }
    let data = Data::open(config)?;
    if outside.restored {
        data.control.mark_restored()?;
    }
    let databases = vec![
        (config.data_dir.join(control::FILE), data.root.derive("control.db", b"")),
        (engine::database(&mailbox::folder(&config.data_dir)), mailbox::key(&data.root)),
    ];
    let identity = Identity::open(&data.control, config.certificate.as_ref())?;
    let fingerprint = identity.fingerprint.clone();
    let acceptor = identity.acceptor()?;

    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, config.port))
        .await
        .with_context(|| format!("can't use port {}; another program may have it", config.port))?;
    let port = listener.local_addr()?.port();
    let local = match config.local_http_port {
        Some(port) => Some(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port))
                .await
                .with_context(|| format!("can't use port {port} for local http"))?,
        ),
        None => None,
    };
    let local_http_port = local.as_ref().map(|local| local.local_addr()).transpose()?.map(|address| address.port());

    let place = Place::new(config, port);
    data.control.set_place(&place)?;
    if place.public_url.is_some() && place.own_certificate && !place.internet {
        tracing::warn!("devices outside private networks are turned away; SLIM_EMAIL_ALLOW_INTERNET=1 lets them in");
    }
    let links = Links::new(place, fingerprint, data.control.server_id()?);
    let opens_listener = match config.opens_port {
        Some(port) => Some(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port))
                .await
                .with_context(|| format!("can't use port {port} for opens; another program may have it"))?,
        ),
        None => None,
    };
    let opens_port = opens_listener.as_ref().map(|opens| opens.local_addr()).transpose()?.map(|address| address.port());
    let opens = config.opens_url.clone().map(|address| Opens::new(address, opens_listener.is_some(), tls::authorities()));
    let (opens, waiting) = opens.unzip();
    let app = App::new(config, data.root, data.control, links, opens.clone(), outside)?;
    let mut tasks = Vec::new();
    if let (Some(listener), Some(opens), Some(waiting)) = (opens_listener, opens, waiting) {
        tasks.push(tokio::spawn(net::serve(listener, None, opens::router(opens.clone()), false, app.stop.subscribe())));
        let (app, stop) = (app.clone(), app.stop.subscribe());
        tasks.push(tokio::spawn(async move {
            opens::hand_over(opens, waiting, stop, |(token, at)| record_open(&app, token, at)).await;
        }));
    }
    tasks.push(tokio::spawn(net::serve(
        listener,
        Some(acceptor),
        router(app.clone()),
        config.allow_internet,
        app.stop.subscribe(),
    )));
    if let Some(local) = local {
        tasks.push(tokio::spawn(net::serve(local, None, router(app.clone()), false, app.stop.subscribe())));
    }
    if app.control.has_owner()? {
        // Without waiting for a device: scheduled mail must go out.
        let mailbox = app.mailbox.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(error) = mailbox.start().await {
                tracing::error!("can't start the mail engine: {error:#}");
            }
        }));
    }
    if !app.sleeps {
        tasks.push(tokio::spawn(collect_news(app.clone())));
        let app = app.clone();
        tasks.push(tokio::spawn(async move {
            let sender = Sender { server_id: &app.server_id, key: &app.signing_key };
            app.relay.follow(&app.control, &sender, app.streams.news(), app.stop.subscribe()).await;
        }));
    }
    tasks.push(tokio::spawn(clean_hourly(app.clone())));
    Ok(Handle { app, databases, tasks, port, local_http_port, opens_port, lock })
}

async fn record_open(app: &App, token: String, at: i64) -> Result<()> {
    if app.control.has_owner()? {
        app.mailbox.start().await?;
        app.mailbox.engine()?.record_open(&token, at).await?;
    }
    Ok(())
}

/// Bring what the engine announces to the devices' queues, until the server
/// stops.
async fn collect_news(app: Arc<App>) {
    let mut stop = app.stop.subscribe();
    let engine = tokio::select! {
        () = net::stopping(&mut stop) => return,
        engine = app.mailbox.started() => engine,
    };
    let Ok(engine) = engine else { return };
    let mut more = engine.news_signal();
    loop {
        more.borrow_and_update();
        let failed = match hand_over_news(&app, engine).await {
            Ok(()) => false,
            Err(error) => {
                tracing::error!("can't pass on notifications: {error:#}");
                true
            }
        };
        tokio::select! {
            () = net::stopping(&mut stop) => return,
            () = tokio::time::sleep(Duration::from_secs(10)), if failed => {}
            changed = more.changed() => if changed.is_err() { return },
        }
    }
}

async fn hand_over_news(app: &App, engine: &engine::Engine) -> Result<()> {
    loop {
        let (numbers, news): (Vec<_>, Vec<_>) = engine.news().await?.into_iter().unzip();
        let Some(last) = numbers.last() else { return Ok(()) };
        // First here for certain, then gone there. After a crash in between it
        // comes twice: a message replaces itself, only a count is told again.
        app.control.announce(&news, &engine.inbox_tabs().await?, crate::now_ms())?;
        engine.announced(*last).await?;
        app.streams.wake();
    }
}

async fn clean_hourly(app: Arc<App>) {
    let mut stop = app.stop.subscribe();
    // The engine cleans up when it starts, so the first round can wait.
    let mut hourly = tokio::time::interval(Duration::from_secs(60 * 60));
    hourly.tick().await;
    loop {
        tokio::select! {
            () = net::stopping(&mut stop) => return,
            _ = hourly.tick() => {}
        }
        if let Err(error) = app.control.end_idle_subscriptions(crate::now_ms()) {
            tracing::error!("can't end unused subscriptions: {error:#}");
        }
        if let Err(error) = app.mailbox.clean().await {
            tracing::error!("can't remove unused uploads: {error:#}");
        }
    }
}

impl Handle {
    /// Where devices on the same network reach the server.
    pub fn url(&self) -> Result<String> {
        self.app.links.url()
    }

    /// A link for the app: to set the server up, or to add a device. Also
    /// returns when it stops working (ms since 1970).
    pub fn link(&self) -> Result<(String, i64)> {
        self.app.links.create(&self.app.control, None)
    }

    /// Like [`Handle::link`], after signing out every device.
    pub fn link_revoking_others(&self) -> Result<(String, i64)> {
        // First, so nobody is signed out when no link can be made.
        self.url()?;
        self.app.sign_out_all()?;
        self.link()
    }

    /// The encrypted databases (the second appears with the owner) with their SQLCipher keys, for copying them.
    /// Whoever has these can read everything.
    pub fn databases(&self) -> &[(PathBuf, [u8; 32])] {
        &self.databases
    }

    /// When something timed is due, such as scheduled mail (ms since 1970; it
    /// may have passed). For hosts that stop in between.
    pub async fn next_due(&self) -> Result<Option<i64>> {
        match self.app.mailbox.engine() {
            Ok(engine) => engine.next_due().await,
            Err(_) => Ok(None),
        }
    }

    /// For a program that serves the image of [`crate::opens`] itself: note that
    /// it was asked for, at `at` (ms since 1970). Unknown tokens do nothing, and
    /// neither does the same open a second time.
    pub async fn record_open(&self, token: &str, at: i64) -> Result<()> {
        record_open(&self.app, token.to_string(), at).await
    }

    /// Check all mail once and do what is due. True when nothing is left to do
    /// now.
    pub async fn check_now(&self, timeout: Duration) -> Result<bool> {
        if !self.app.control.has_owner()? {
            return Ok(true);
        }
        self.app.mailbox.start().await?;
        self.app.mailbox.engine()?.check_now(timeout).await
    }

    /// The number of the latest change. Read it before copying the data.
    /// `None` while the mail engine isn't running.
    pub async fn current_seq(&self) -> Result<Option<i64>> {
        match self.app.mailbox.engine() {
            Ok(engine) => Ok(Some(engine.current_seq().await?)),
            Err(_) => Ok(None),
        }
    }

    /// See [`Outside::backed_up`].
    pub fn set_backed_up(&self, seq: i64) {
        if let Ok(engine) = self.app.mailbox.engine() {
            engine.set_backed_up(seq);
        }
    }

    pub fn has_owner(&self) -> Result<bool> {
        self.app.control.has_owner()
    }

    /// Stop answering, then stop the mail engine. Takes up to 10 seconds. False
    /// when something was cut off.
    pub async fn stop(self) -> bool {
        self.app.stop.send_replace(true);
        for task in self.tasks {
            let _ = task.await;
        }
        let ended = self.app.mailbox.stop().await;
        // Only now may another server open the data.
        drop(self.app);
        drop(self.lock);
        ended
    }
}
