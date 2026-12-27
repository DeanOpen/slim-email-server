//! Runs the server in a Cloudflare container: bring the data back, serve, copy
//! what changes, and leave a complete copy at the end.

mod gateway;

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use gateway::Gateway;
use serde::Deserialize;
use serde_json::{Value, json};
use slim_email_replica::{Database, Head, Options, Replaced, Replica, write_keyring};
use slim_email_server::engine::{MissingFile, SendFence};
use slim_email_server::{Config, Handle, Outside, keys, now_ms, start_with};
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, mpsc, oneshot};

/// Important changes are copied at once, so these may be slow. They decide the
/// number of writes to the bucket.
const COPY_EVERY: Duration = Duration::from_secs(60);
/// After a change that devices keep until it is copied.
const COPY_CHANGES_EVERY: Duration = Duration::from_secs(20);
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// One look at all mail. The Durable Object waits three minutes.
const CHECK_PATIENCE: Duration = Duration::from_secs(150);
/// The mail server is connected and waits.
const FENCE_PATIENCE: Duration = Duration::from_secs(60);
/// The mail engine's folder.
const MAIL: &str = "mail";

fn main() -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "error,slim_email_server=info,slim_email_cloudflare=info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let gateway = Arc::new(Gateway::new(var("SLIM_EMAIL_GATEWAY").unwrap_or_else(|| "http://gateway.internal".into())));
    let result = runtime.block_on(async {
        let result = run(gateway.clone()).await;
        if let Err(error) = &result {
            gateway.problem(&format!("{error:#}")).await;
        }
        result
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn config() -> Result<Config> {
    Config::from_env(false, |name| {
        let ours = match name {
            "SLIM_EMAIL_DATA_DIR" => var(name).unwrap_or_else(|| "/data".into()),
            // Devices come through the Worker, so https ends there. Both ports
            // are any free ones; only the relay below uses one of them.
            "SLIM_EMAIL_PORT" | "SLIM_EMAIL_LOCAL_HTTP_PORT" => "0".into(),
            "SLIM_EMAIL_TEMPORARY_DISK" => "1".into(),
            "SLIM_EMAIL_CLIENT_IP_HEADER" => "x-slim-email-client-ip".into(),
            _ => return var(name),
        };
        Some(ours)
    })
}

/// Everything the copies need.
struct Copier {
    replica: Arc<Replica>,
    gateway: Arc<Gateway>,
    /// Known once the server runs.
    databases: OnceLock<Vec<Database>>,
    /// `None` when it is ending. Whoever asks while it starts waits.
    server: RwLock<Option<Handle>>,
}

impl Copier {
    async fn copy(&self, clean: bool) -> Result<Head> {
        let server = self.server.read().await;
        // Read first: the copy may hold more.
        let seq = match &*server {
            Some(server) => server.current_seq().await?,
            None => None,
        };
        let databases = self.databases.get().context("the server didn't start")?;
        match self.replica.copy(databases, clean, now_ms()).await {
            Ok(head) => {
                if let (Some(server), Some(seq)) = (&*server, seq) {
                    server.set_backed_up(seq);
                }
                Ok(head)
            }
            Err(error) => Err(stop_if_replaced(error)),
        }
    }

    /// Copy what changes, for as long as this runs.
    async fn keep_copying(&self) {
        let (mut last, mut copied) = (Instant::now(), None);
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            let seq = match &*self.server.read().await {
                Some(server) => server.current_seq().await.ok().flatten(),
                None => return,
            };
            let changed = seq != copied && last.elapsed() >= COPY_CHANGES_EVERY;
            if !changed && last.elapsed() < COPY_EVERY {
                continue;
            }
            last = Instant::now();
            // A copy of nothing new asks nobody, so this one also has to find out
            // whether another container took over.
            let result = match self.copy(false).await {
                Ok(_) => self.gateway.still_counts().await.map_err(stop_if_replaced),
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => copied = seq,
                Err(error) => tracing::error!("can't copy the data: {error:#}"),
            }
        }
    }
}

impl Copier {
    async fn fence(&self, ask: impl Future<Output = Result<()>>) -> comail_core::error::Result<()> {
        let asked = tokio::time::timeout(FENCE_PATIENCE, ask).await;
        let result = asked.unwrap_or_else(|_| Err(anyhow::anyhow!("the copy takes too long")));
        // It stays in the queue and is tried again.
        result.map_err(|error| comail_core::error::CoreError::Network(format!("not sent yet: {:#}", stop_if_replaced(error))))
    }
}

/// Another container has this mailbox now. Not a moment longer: this one could
/// still send.
fn stop_if_replaced(error: anyhow::Error) -> anyhow::Error {
    if error.is::<Replaced>() {
        tracing::error!("{error}");
        std::process::exit(3);
    }
    error
}

#[async_trait]
impl SendFence for Copier {
    /// The copy has to say that this message is on its way, and the ledger that
    /// this container still counts. Whatever happens after that, the next
    /// container holds the message for review instead of sending it again.
    async fn before_send(&self, action: i64) -> comail_core::error::Result<()> {
        self.fence(async {
            let head = self.copy(false).await?;
            self.gateway.send(action, head.generation).await
        })
        .await
    }

    /// The same for a calendar or a meeting service. Which change it is stands
    /// in the copy, and the next container asks the provider about it.
    async fn before_outside_change(&self) -> comail_core::error::Result<()> {
        self.fence(async {
            self.copy(false).await?;
            // Not known from the copy: when nothing changed, it asks nobody.
            self.gateway.still_counts().await
        })
        .await
    }
}

#[async_trait]
impl MissingFile for Copier {
    async fn fetch(&self, path: &Path) -> std::io::Result<bool> {
        self.replica.fetch(path).await.map_err(|error| std::io::Error::other(format!("{error:#}")))
    }

    fn removed(&self, path: &Path) {
        self.replica.removed(path);
    }
}

enum Request {
    Report,
    Check,
    Link { revoke_others: bool },
    Opens(Vec<Open>),
    Stop,
}

type Asked = (Request, oneshot::Sender<Result<Value>>);

async fn run(gateway: Arc<Gateway>) -> Result<()> {
    let config = config()?;
    let start = gateway.start().await?;
    if let Some(head) = &start.head {
        write_keyring(&config.data_dir, head)?;
    }
    let root = keys::open_or_create(&config.data_dir, &config.key)?;
    let options =
        Options { data_dir: config.data_dir.clone(), key: root.derive("cloudflare copy", b""), on_demand: Some(MAIL.into()) };
    let is_new = start.head.is_none();
    let began = std::time::Instant::now();
    let replica =
        Replica::restore(options, start.head, gateway.clone(), gateway.clone()).await.context("can't bring the data back")?;
    tracing::info!("the data is here after {} ms", began.elapsed().as_millis());
    let copier = Arc::new(Copier { replica, gateway: gateway.clone(), databases: OnceLock::new(), server: RwLock::new(None) });

    let settled = copier.clone();
    let outside = Outside {
        sleeps: true,
        restored: start.hold,
        // Changes after the last copy of a container that died are lost here;
        // devices still have theirs.
        new_epoch: !is_new && !start.clean,
        backed_up: Some(0),
        settled: Some(Arc::new(move || {
            let copier = settled.clone();
            Box::pin(async move { copier.copy(false).await.map(drop) })
        })),
        send_fence: Some(copier.clone()),
        missing_file: Some(copier.clone()),
    };
    // Held until the server is there: its engine may want to send at once.
    let mut slot = copier.server.write().await;
    let server = start_with(&config, outside).await?;
    let databases = server.databases().iter().map(|(path, key)| {
        let path = path.strip_prefix(&config.data_dir).context("a database outside the data folder")?;
        Ok(Database { path: path.into(), key: Some(*key) })
    });
    let _ = copier.databases.set(databases.collect::<Result<_>>()?);
    let port = server.local_http_port.context("no local port")?;
    *slot = Some(server);
    drop(slot);
    // The server's identity must be safe before anybody relies on it.
    copier.copy(false).await?;

    tokio::spawn(relay(listen("SLIM_EMAIL_RELAY_PORT", 8080).await?, port));
    let (asker, mut asked) = mpsc::channel::<Asked>(8);
    let control = Router::new()
        .route("/ready", post(|| async {}))
        .route("/report", post(|State(asker)| ask(asker, Request::Report)))
        .route("/check", post(|State(asker)| ask(asker, Request::Check)))
        .route("/stop", post(|State(asker)| ask(asker, Request::Stop)))
        .route("/link", post(link))
        .route("/opens", post(opens))
        .with_state(asker);
    let listener = listen("SLIM_EMAIL_CONTROL_PORT", 8081).await?;
    tokio::spawn(async move { axum::serve(listener, control).await });

    let regular = copier.clone();
    let regular = tokio::spawn(async move { regular.keep_copying().await });

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let last = loop {
        let (request, answer) = tokio::select! {
            _ = terminate.recv() => break None,
            Some(asked) = asked.recv() => asked,
        };
        if let Request::Stop = request {
            break Some(answer);
        }
        tokio::select! {
            _ = terminate.recv() => break None,
            result = handle(&copier, request) => drop(answer.send(result)),
        }
    };

    regular.abort();
    let server = copier.server.write().await.take().context("the server is gone")?;
    let report = report(&server).await;
    // A message that is just going out may still need a copy, so those go on.
    let whole = server.stop().await;
    if !whole {
        tracing::warn!("something was cut off");
    }
    let copied = copier.copy(whole).await;
    if let Some(answer) = last {
        let _ = answer.send(copied.and(report));
        // Time for the answer to leave.
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

async fn handle(copier: &Copier, request: Request) -> Result<Value> {
    let server = copier.server.read().await;
    let server = server.as_ref().context("the server is ending")?;
    match request {
        Request::Report | Request::Stop => report(server).await,
        Request::Check => {
            if !server.check_now(CHECK_PATIENCE).await? {
                tracing::warn!("not everything was done in time");
            }
            report(server).await
        }
        Request::Link { revoke_others } => {
            let link = make_link(server, revoke_others)?;
            // Its code must survive this container.
            copier.copy(false).await?;
            Ok(link)
        }
        Request::Opens(opens) => {
            for Open { token, at } in opens {
                server.record_open(&token, at).await?;
            }
            // The Worker forgets them now.
            copier.copy(false).await?;
            Ok(Value::Null)
        }
    }
}

async fn listen(name: &str, port: u16) -> Result<TcpListener> {
    let port = var(name).map(|port| port.parse()).transpose()?.unwrap_or(port);
    Ok(TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await?)
}

/// The server speaks plain http only to its own machine. Here that includes
/// the Worker: nobody else can reach a container.
async fn relay(listener: TcpListener, port: u16) {
    loop {
        let Ok((mut outer, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        tokio::spawn(async move {
            if let Ok(mut inner) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
                let _ = tokio::io::copy_bidirectional(&mut outer, &mut inner).await;
            }
        });
    }
}

type Failed = (axum::http::StatusCode, &'static str);

async fn ask(asker: mpsc::Sender<Asked>, request: Request) -> Result<Json<Value>, Failed> {
    let failed = (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "failed");
    let (answer, answered) = oneshot::channel();
    asker.send((request, answer)).await.map_err(|_| failed)?;
    match answered.await {
        Ok(Ok(value)) => Ok(Json(value)),
        Ok(Err(error)) => {
            tracing::error!("{error:#}");
            Err(failed)
        }
        Err(_) => Err(failed),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkOptions {
    #[serde(default)]
    revoke_others: bool,
}

async fn link(State(asker): State<mpsc::Sender<Asked>>, body: String) -> Result<Json<Value>, Failed> {
    let options: LinkOptions = serde_json::from_str(&body).map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "not valid"))?;
    ask(asker, Request::Link { revoke_others: options.revoke_others }).await
}

/// Somebody's mail app asked the Worker for a message's image.
#[derive(Deserialize)]
struct Open {
    token: String,
    /// Ms since 1970.
    at: i64,
}

async fn opens(State(asker): State<mpsc::Sender<Asked>>, body: String) -> Result<Json<Value>, Failed> {
    let opens = serde_json::from_str(&body).map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "not valid"))?;
    ask(asker, Request::Opens(opens)).await
}

async fn report(server: &Handle) -> Result<Value> {
    Ok(json!({ "owner": server.has_owner()?, "nextDue": server.next_due().await? }))
}

fn make_link(server: &Handle, revoke_others: bool) -> Result<Value> {
    let owner = server.has_owner()?;
    let (link, _) = if revoke_others { server.link_revoking_others()? } else { server.link()? };
    Ok(json!({ "link": link, "owner": owner }))
}
