//! The only module that touches comail-core and comail-api: the mail engine
//! with its folder, database, passwords and sign-ins.

use crate::config::SearchModel;
use crate::control::Control;
use crate::notifications::News;
use crate::oauth::{Broker, Expected};
use crate::server::Outside;
use anyhow::Context;
use comail_api::Policy;
use comail_api::server::SyncServer;
use comail_core::accounts::credentials::{CredentialStore, Credentials};
use comail_core::config::Paths;
use comail_core::db::{DbKey, DbOptions};
use comail_core::error::{CoreError, Result as CoreResult};
use comail_core::events::CoreEvent;
use comail_core::moving::server::MoveError;
use comail_core::oauth::loopback::{AuthCode, PendingRedirect, RedirectListener};
use comail_core::oauth::providers::OAuthClient;
use comail_core::replication::feed::PageRequest;
use comail_core::{Core, CoreOptions, SyncRole};
pub use comail_core::{SendFence, files::MissingFile};
use comail_protocol::blob::{BlobFile, BlobId};
use comail_protocol::error::ApiError;
use comail_protocol::moving::{MoveBegin, MoveBundle, MoveCommit, MoveSecrets, MoveStatus};
use comail_protocol::ops::{OpsReply, OpsRequest};
use comail_protocol::sync::SyncPage;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;

/// Why a command may not run here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forbidden {
    Unknown,
    /// It works with the files of the device it runs on.
    DeviceOnly,
    /// It names files on this server's disk, or attachments that aren't blobs.
    Files,
}

/// Use this model, or none when it wouldn't fit into the memory: a server that
/// is stopped for taking too much doesn't fetch or send mail.
async fn search_by_meaning(core: &Core, model: SearchModel) -> anyhow::Result<()> {
    let (name, needs) = match model {
        SearchModel::English => ("bge-small-en-v1.5", ENGLISH_NEEDS),
        SearchModel::Multilingual => ("paraphrase-multilingual-MiniLM-L12-v2", MULTILINGUAL_NEEDS),
    };
    let messages = u64::try_from(core.embedding_status().await?.total)?;
    let needs = needs + messages * MESSAGE_NEEDS;
    let fits = memory_limit().is_none_or(|limit| needs <= limit);
    if fits {
        tracing::info!("search by meaning is on ({name})");
    } else {
        tracing::warn!("search by meaning is off: it needs about {} MB of memory here", needs / MB);
    }
    let mut settings = core.get_settings().await?;
    let backend = if fits { "local" } else { "off" };
    let other_model = settings.embedding_model != name;
    if other_model || settings.embedding_backend != backend {
        settings.embedding_model = name.into();
        settings.embedding_backend = backend.into();
        core.set_settings(settings).await?;
    }
    if other_model {
        // What the other model made of the mail is of no use to this one.
        core.semantic_reindex().await?;
    }
    Ok(())
}

const MB: u64 = 1024 * 1024;
/// The whole server with the model at work, measured, and some room.
const ENGLISH_NEEDS: u64 = 650 * MB;
const MULTILINGUAL_NEEDS: u64 = 1600 * MB;
/// 384 numbers for each part of a message, and most messages have one or two.
const MESSAGE_NEEDS: u64 = 3 * 1024;

/// The container's limit or the machine's memory, whichever is less.
fn memory_limit() -> Option<u64> {
    let container = std::fs::read_to_string("/sys/fs/cgroup/memory.max").ok().and_then(|text| text.trim().parse().ok());
    let machine = std::fs::read_to_string("/proc/meminfo").ok().and_then(|text| {
        let line = text.lines().find_map(|line| line.strip_prefix("MemTotal:"))?;
        line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok().map(|kib| kib * 1024)
    });
    container.into_iter().chain(machine).min()
}

/// Decides before a command reaches the engine.
pub fn check(command: &str, args: &Value) -> Result<(), Forbidden> {
    match comail_api::policy(command) {
        None => Err(Forbidden::Unknown),
        Some(Policy::DeviceOnly) => Err(Forbidden::DeviceOnly),
        Some(Policy::LocalRead | Policy::OfflineOp | Policy::Online) if names_files(args) => Err(Forbidden::Files),
        Some(Policy::LocalRead | Policy::OfflineOp | Policy::Online) => Ok(()),
    }
}

/// Looked for in every command and at any depth, so a command that starts to
/// take files is refused too.
fn names_files(args: &Value) -> bool {
    match args {
        Value::Object(fields) => fields.iter().any(|(name, value)| match name.as_str() {
            "filePath" | "file_path" => true,
            "attachments" => !value.is_null() && serde_json::from_value::<Vec<BlobFile>>(value.clone()).is_err(),
            _ => names_files(value),
        }),
        Value::Array(items) => items.iter().any(names_files),
        _ => false,
    }
}

/// Every `attachments` list in `value`.
fn attachments<'a>(value: &'a mut Value, found: &mut Vec<&'a mut Value>) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                if name == "attachments" && value.is_array() {
                    found.extend(value.as_array_mut().into_iter().flatten());
                } else {
                    attachments(value, found);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| attachments(item, found)),
        _ => {}
    }
}

/// Point attachments at the files the engine keeps for their blobs. False
/// when one is missing.
async fn blobs_to_files(args: &mut Value, core: &Core) -> anyhow::Result<bool> {
    let mut items = Vec::new();
    attachments(args, &mut items);
    for item in items {
        let file: BlobFile = serde_json::from_value(item.clone())?;
        if !core.has_blob(&file.blob).await {
            return Ok(false);
        }
        *item = json!({ "filePath": core.blob_path(&file.blob), "filename": file.filename });
    }
    Ok(true)
}

/// Turn the files a reply names into blobs, so no path leaves the server.
async fn files_to_blobs(reply: String, core: &Core) -> anyhow::Result<String> {
    if !reply.contains("\"filePath\"") {
        return Ok(reply);
    }
    let mut value: Value = serde_json::from_str(&reply)?;
    let mut items = Vec::new();
    attachments(&mut value, &mut items);
    for item in items {
        let Some(path) = item.get("filePath").and_then(Value::as_str) else { continue };
        let blob = core.keep_as_blob(path).await.context("an attachment of the draft is missing")?;
        *item = json!({ "blob": blob, "filename": item["filename"] });
    }
    Ok(value.to_string())
}

/// The engine's database in its folder.
pub fn database(folder: &Path) -> PathBuf {
    Paths::at(folder.to_path_buf()).db_file()
}

tokio::task_local! {
    /// Where the device that runs a command catches a provider's redirect.
    static REDIRECT: Option<String>;
}

/// The query of `GET /v1/sync`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct SyncFrom {
    pub epoch: Option<String>,
    pub cursor: Option<i64>,
    pub limit: Option<u32>,
    pub bodies: Option<i64>,
}

pub struct Engine {
    core: Core,
    sync: SyncServer,
}

/// A step of moving a computer's data here. The engine keeps what arrives
/// aside until the commit.
pub enum MoveStep {
    Begin(MoveBegin),
    Bundle(String, Box<MoveBundle>),
    Secrets(String, MoveSecrets),
    Status(String),
    Commit(String, MoveCommit),
    Cancel(String),
    Abandon(String),
}

/// How a command ended.
pub enum Done {
    /// The reply, as JSON text.
    Reply(String),
    /// The engine's error, as JSON text.
    Failed(String),
    MissingBlob,
}

impl Engine {
    /// `key` encrypts everything the engine stores. A folder made without one
    /// doesn't open.
    pub async fn start(
        folder: PathBuf,
        key: [u8; 32],
        control: Arc<Control>,
        broker: Arc<Broker>,
        outside: &Outside,
        opens_base: Option<url::Url>,
        smart_search: Option<SearchModel>,
    ) -> anyhow::Result<Engine> {
        std::fs::create_dir_all(&folder).with_context(|| format!("can't create {}", folder.display()))?;
        // An old copy may list mail that was sent since; the engine then holds
        // all of it for review.
        let restored = control.is_restored()?;
        let core = Core::start_with(
            Paths::at(folder),
            CoreOptions {
                credentials: Credentials::new(Secrets(control.clone())),
                oauth: OAuthClient::new(Arc::new(Redirects(broker))),
                db: DbOptions { page_cache_kib: 4096, key: Some(DbKey::new(key)), ..DbOptions::default() },
                local_embeddings: smart_search.is_some(),
                mcp_server: false,
                restored,
                new_epoch: outside.new_epoch,
                send_fence: outside.send_fence.clone(),
                missing_file: outside.missing_file.clone(),
                role: SyncRole::Server,
                opens_base,
                announce: !outside.sleeps,
            },
        )
        .await?;
        if restored {
            control.clear_restored()?;
        }
        if let Some(model) = smart_search {
            // Mail matters more than finding it by meaning.
            if let Err(error) = search_by_meaning(&core, model).await {
                tracing::error!("can't set up search by meaning: {error:#}");
            }
        }
        // No interface will say it is ready; without this, syncing waits.
        core.notify_ui_ready();
        Ok(Engine { sync: SyncServer::new(core.clone(), outside.backed_up), core })
    }

    /// Changes for a device's copy. `None`: the copy has to start over.
    pub async fn changes(&self, from: SyncFrom) -> anyhow::Result<Option<SyncPage>> {
        let SyncFrom { epoch, cursor, limit, bodies } = from;
        Ok(self.sync.page(PageRequest { epoch, cursor, limit, body_days: bodies }).await?)
    }

    /// Apply what a device did while it was offline.
    pub async fn apply(&self, request: OpsRequest) -> anyhow::Result<OpsReply> {
        Ok(self.sync.apply(request).await?)
    }

    /// One at a time: see [`crate::mailbox::Mailbox::move_step`].
    pub async fn move_step(&self, step: MoveStep) -> anyhow::Result<Result<MoveStatus, ApiError>> {
        let answer = match step {
            MoveStep::Begin(begin) => self.core.move_begin(begin).await,
            MoveStep::Bundle(id, bundle) => self.core.move_bundle(&id, *bundle).await,
            MoveStep::Secrets(id, secrets) => self.core.move_secrets(&id, secrets).await,
            MoveStep::Status(id) => self.core.move_status(&id).await,
            MoveStep::Commit(id, commit) => self.core.move_commit(&id, commit).await,
            MoveStep::Cancel(id) => self.core.move_cancel(&id).await,
            MoveStep::Abandon(id) => self.core.move_abandon(&id).await,
        };
        match answer {
            Ok(status) => Ok(Ok(status)),
            Err(MoveError::Refused(error)) => Ok(Err(error)),
            Err(MoveError::Failed(error)) => Err(error.into()),
        }
    }

    /// Forget unfinished moves and unused uploads from before `time`.
    pub async fn clean(&self, time: i64) -> anyhow::Result<()> {
        self.core.expire_moves(time, None).await?;
        self.sync.prune_blobs(time).await?;
        Ok(())
    }

    pub async fn current_seq(&self) -> anyhow::Result<i64> {
        Ok(self.sync.current_seq().await?)
    }

    /// Someone's mail app asked for the image named `token`. Unknown ones do
    /// nothing.
    pub async fn record_open(&self, token: &str, at: i64) -> anyhow::Result<()> {
        Ok(self.core.record_open(token, at).await?)
    }

    /// The oldest news about mail, with their numbers. The same again until
    /// [`Self::announced`].
    pub async fn news(&self) -> anyhow::Result<Vec<(i64, News)>> {
        let news = self.core.announcements(100).await?;
        Ok(news.into_iter().map(|news| (news.seq, news.what.into())).collect())
    }

    /// The inbox tabs there are now.
    pub async fn inbox_tabs(&self) -> anyhow::Result<Vec<String>> {
        Ok(self.core.inbox_tabs().await?)
    }

    /// News up to number `seq` is kept elsewhere now.
    pub async fn announced(&self, seq: i64) -> anyhow::Result<()> {
        Ok(self.core.announced(seq).await?)
    }

    /// Changes when there is more news.
    pub fn news_signal(&self) -> watch::Receiver<()> {
        self.core.announcement_signal()
    }

    pub fn set_backed_up(&self, seq: i64) {
        self.sync.set_backed_up(seq);
    }

    /// Keep an uploaded file. False when `content` isn't what `id` names.
    pub async fn store_blob(&self, id: &BlobId, content: &[u8]) -> anyhow::Result<bool> {
        Ok(self.core.store_blob(id, content).await?)
    }

    pub async fn has_blob(&self, id: &BlobId) -> bool {
        self.core.has_blob(id).await
    }

    pub async fn blob_size(&self, id: &BlobId) -> Option<u64> {
        self.core.blob_size(id).await
    }

    pub async fn blob(&self, id: &BlobId) -> anyhow::Result<Vec<u8>> {
        Ok(self.core.blob_bytes(id).await?)
    }

    /// An attachment of a message, fetched from the mail server if needed.
    /// `None` when there is none with this id.
    pub async fn attachment(&self, id: i64) -> anyhow::Result<Option<Vec<u8>>> {
        match self.core.attachment_bytes(id).await {
            Ok(content) => Ok(Some(content)),
            Err(CoreError::NotFound(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Stop all work. A message being handed to a mail server gets some
    /// seconds; it is not sent twice when they don't suffice, and the answer is
    /// false.
    pub async fn stop(&self) -> bool {
        let ended = self.core.shutdown(Duration::from_secs(5)).await;
        if !ended {
            tracing::warn!("stopped while a message was being sent; it waits for review");
        }
        ended
    }

    /// Close the database, even if a command still holds it. After
    /// [`Engine::stop`].
    pub async fn close(&self) -> anyhow::Result<()> {
        Ok(self.core.db.close().await?)
    }

    pub async fn next_due(&self) -> anyhow::Result<Option<i64>> {
        Ok(self.core.next_due().await?)
    }

    pub async fn check_now(&self, timeout: Duration) -> anyhow::Result<bool> {
        Ok(self.core.check_now(timeout).await?)
    }

    /// Run a command that passed [`check`]. `open_url` gets the page to show
    /// when the user must sign in; the redirect goes to `redirect`.
    pub async fn run(
        &self,
        command: &str,
        mut args: Value,
        redirect: Option<String>,
        open_url: Box<dyn FnOnce(String) + Send>,
    ) -> anyhow::Result<Done> {
        if !blobs_to_files(&mut args, &self.core).await? {
            return Ok(Done::MissingBlob);
        }
        match REDIRECT.scope(redirect, comail_api::dispatch(&self.core, command, &args, open_url)).await {
            Ok(reply) => Ok(Done::Reply(files_to_blobs(reply, &self.core).await?)),
            Err(error) => Ok(Done::Failed(error)),
        }
    }

    pub fn events(&self) -> Events {
        Events { receiver: self.core.bus.subscribe(), updated: Vec::new(), all: false, flush_at: None }
    }
}

/// The engine's events as the interface knows them, with bursts of
/// `mail:updated` joined into one per 100 ms.
pub struct Events {
    receiver: broadcast::Receiver<CoreEvent>,
    updated: Vec<i64>,
    /// Which threads changed isn't known: send an empty list, "refresh all".
    all: bool,
    flush_at: Option<Instant>,
}

impl Events {
    /// The next event, or `None` when the engine is gone. Dropping the future
    /// loses nothing.
    pub async fn next(&mut self) -> Option<(&'static str, Value)> {
        loop {
            let received = match self.flush_at {
                Some(at) if at <= Instant::now() => return Some(self.flush()),
                Some(at) => match tokio::time::timeout_at(at, self.receiver.recv()).await {
                    Ok(received) => received,
                    Err(_) => return Some(self.flush()),
                },
                None => self.receiver.recv().await,
            };
            match received {
                Ok(CoreEvent::MailUpdated { thread_ids }) => {
                    self.all |= thread_ids.is_empty();
                    self.updated.extend(thread_ids);
                }
                Ok(event) => return Some(comail_api::events::to_json(&event)),
                Err(broadcast::error::RecvError::Lagged(_)) => self.all = true,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
            self.flush_at.get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
        }
    }

    fn flush(&mut self) -> (&'static str, Value) {
        self.flush_at = None;
        let mut ids = std::mem::take(&mut self.updated);
        if std::mem::take(&mut self.all) {
            ids.clear();
        }
        ids.sort_unstable();
        ids.dedup();
        ("mail:updated", json!({ "threadIds": ids }))
    }
}

/// Mail passwords and tokens, in the encrypted control.db.
struct Secrets(Arc<Control>);

fn secret_error(error: anyhow::Error) -> CoreError {
    CoreError::Keyring(format!("{error:#}"))
}

impl CredentialStore for Secrets {
    fn store(&self, key: &str, secret: &str) -> CoreResult<()> {
        self.0.put_credential(key, secret).map_err(secret_error)
    }

    fn load(&self, key: &str) -> CoreResult<Option<String>> {
        self.0.credential(key).map_err(secret_error)
    }

    fn delete(&self, key: &str) -> CoreResult<()> {
        self.0.delete_credential(key).map_err(secret_error)
    }
}

struct Redirects(Arc<Broker>);

#[async_trait::async_trait]
impl RedirectListener for Redirects {
    async fn listen(&self, state: &str) -> CoreResult<Box<dyn PendingRedirect>> {
        let address = REDIRECT.try_with(Clone::clone).ok().flatten();
        let address = address.ok_or_else(|| CoreError::Auth("this app can't take part in a sign-in".into()))?;
        let expected = self.0.listen(state).ok_or_else(|| CoreError::Auth("this sign-in is already waiting".into()))?;
        Ok(Box::new(Redirect { address, expected }))
    }
}

struct Redirect {
    address: String,
    expected: Expected,
}

#[async_trait::async_trait]
impl PendingRedirect for Redirect {
    fn redirect_uri(&self) -> String {
        self.address.clone()
    }

    async fn wait_for_code(mut self: Box<Self>, timeout: Duration) -> CoreResult<AuthCode> {
        let code = self.expected.wait(timeout).await.map_err(CoreError::Auth)?;
        Ok(AuthCode { code, state: Some(self.expected.state().to_string()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_commands_and_server_files_are_refused() {
        for (command, policy) in comail_api::COMMANDS {
            let expected = if *policy == Policy::DeviceOnly { Err(Forbidden::DeviceOnly) } else { Ok(()) };
            assert_eq!(check(command, &json!({})), expected, "{command}");
        }
        for command in comail_api::SERVER_COMMANDS {
            assert_eq!(check(command, &Value::Null), Err(Forbidden::DeviceOnly), "{command}");
        }
        for command in
            ["get_attachment", "save_attachment", "export_settings", "inspect_settings_file", "import_settings", "mcp_get_token"]
        {
            assert_eq!(check(command, &Value::Null), Err(Forbidden::DeviceOnly), "{command}");
        }
        assert_eq!(check("no_such_command", &Value::Null), Err(Forbidden::Unknown));

        let draft = |attachments: Value| json!({ "args": { "subject": "Hi", "attachments": attachments } });
        let blob = json!({ "blob": "0".repeat(64), "filename": "x" });
        for good in [json!([]), Value::Null, json!([blob])] {
            assert_eq!(check("save_draft", &draft(good.clone())), Ok(()), "{good}");
        }
        for bad in [
            json!([{ "filePath": "/etc/passwd", "filename": "x" }]),
            json!([blob, { "filePath": "/etc/passwd", "filename": "x" }]),
            json!([{ "blob": "../../etc/passwd", "filename": "x" }]),
            json!([null]),
            json!({}),
            json!("/etc/passwd"),
        ] {
            assert_eq!(check("save_draft", &draft(bad.clone())), Err(Forbidden::Files), "{bad}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bursts_of_updates_become_one_event() {
        let (sender, receiver) = broadcast::channel(4);
        let mut events = Events { receiver, updated: Vec::new(), all: false, flush_at: None };
        let updated = |ids: &[i64]| CoreEvent::MailUpdated { thread_ids: ids.to_vec() };
        for ids in [&[3, 1][..], &[1, 2]] {
            sender.send(updated(ids)).unwrap();
        }
        sender.send(CoreEvent::NetworkState { online: true }).unwrap();
        // Other events don't wait, and giving up on `next` loses nothing.
        assert_eq!(events.next().await.unwrap().0, "network:state");
        assert!(tokio::time::timeout(Duration::from_millis(10), events.next()).await.is_err());
        assert_eq!(events.next().await.unwrap(), ("mail:updated", json!({ "threadIds": [1, 2, 3] })));

        // Missed events: which threads changed isn't known.
        for id in 0..9 {
            sender.send(updated(&[id])).unwrap();
        }
        assert_eq!(events.next().await.unwrap(), ("mail:updated", json!({ "threadIds": [] })));
        drop(sender);
        assert!(events.next().await.is_none());
    }
}
