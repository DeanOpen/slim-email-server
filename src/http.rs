//! What devices can ask the server. `comail-protocol` defines the requests.

use crate::auth::{self, Attempts};
use crate::blobs;
use crate::config::Config;
use crate::control::{CodeKind, Control, NewDevice, Refused, Session};
use crate::crypto::{self, Root};
use crate::engine::{self, Forbidden, MoveStep, SyncFrom};
use crate::mailbox::{self, Mailbox, Outcome, SignInState};
use crate::net::{self, Peer};
use crate::notifications::{self, Relay, Scope, Streams, Subscribe, Subscribed, Subscription, Transport};
use crate::opens::Opens;
use crate::server::{Outside, Settled};
use crate::{keys, now_ms, oauth, tls};
use anyhow::Result;
use axum::Router;
use axum::body::Body;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, FromRequestParts, Json, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use comail_protocol::blob::BlobId;
use comail_protocol::connect::{
    ClaimRequest, ConnectLink, Device, DeviceLogin, Fingerprint, LinkKind, LoginRequest, PairingReply, PasswordChange,
    RecoveryKey, RecoveryKeyReply, SetupReply, SetupRequest,
};
use comail_protocol::error::{ApiError, ErrorCode};
use comail_protocol::info::ServerInfo;
use comail_protocol::moving::{MoveBegin, MoveBundle, MoveCommit, MoveSecrets, MoveStatus};
use comail_protocol::opens::{OpensCheck, OpensResult};
use comail_protocol::ops::{MAX_OPS, OpsReply, OpsRequest};
use comail_protocol::prove::{Proof, ProofRequest, signed_bytes};
use comail_protocol::secret::Secret;
use comail_protocol::signin::{REDIRECT_HEADER, Redirect, SignInPending, SignInStarted};
use comail_protocol::sync::SyncPage;
use comail_protocol::{PROTOCOL, PROTOCOL_HEADER, SERVER_HEADER};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, watch};

/// Room for a long message with pictures pasted into it.
const MOST_BYTES: usize = 8 * 1024 * 1024;
/// All drafts of a computer, without their files.
const MOST_BUNDLE_BYTES: usize = 32 * 1024 * 1024;
const PING: Duration = Duration::from_secs(30);
const MOST_SOCKETS: usize = 64;

pub struct App {
    data_dir: PathBuf,
    root: Root,
    pub control: Arc<Control>,
    /// Turns for files in memory.
    files: Arc<Semaphore>,
    pub mailbox: Arc<Mailbox>,
    pub links: Links,
    opens: Option<Arc<Opens>>,
    pub server_id: String,
    pub signing_key: Ed25519KeyPair,
    client_ip_header: Option<String>,
    attempts: Attempts,
    /// Held during setup, so two at once can't both write a recovery key.
    setting_up: tokio::sync::Mutex<()>,
    sockets: Arc<Semaphore>,
    /// Ids of devices signed out, to close their event connections.
    signed_out: broadcast::Sender<String>,
    pub streams: Streams,
    pub relay: Relay,
    pub sleeps: bool,
    pub stop: watch::Sender<bool>,
    settled: Option<Settled>,
}

/// Where devices find the server.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Place {
    pub public_url: Option<String>,
    pub port: u16,
    pub internet: bool,
    /// Devices meet our own certificate there. Otherwise something in front
    /// answers with one from an authority, or ours is from one.
    pub own_certificate: bool,
}

impl Place {
    pub fn new(config: &Config, port: u16) -> Place {
        // An address with a port is forwarded to us; one without is the usual
        // place of a proxy or tunnel.
        let forwarded =
            |url: &String| url::Url::parse(url).is_ok_and(|url| url.port().is_some()) && config.local_http_port.is_none();
        Place {
            public_url: config.public_url.clone(),
            port,
            internet: config.allow_internet,
            own_certificate: config.certificate.is_none() && config.public_url.as_ref().is_none_or(forwarded),
        }
    }
}

/// Makes links that open in the app.
pub struct Links {
    pub place: Place,
    pub fingerprint: Option<Fingerprint>,
    server_id: String,
}

impl Links {
    pub fn new(place: Place, fingerprint: Option<Fingerprint>, server_id: String) -> Links {
        Links { server_id, fingerprint: fingerprint.filter(|_| place.own_certificate), place }
    }

    /// Looked up each time: the machine may have moved to another network.
    pub fn url(&self) -> Result<String> {
        self.place.public_url.clone().map_or_else(|| net::home_url(self.place.port, self.place.internet), Ok)
    }

    /// A link that sets the server up, or adds a device once it has an owner,
    /// and when it stops working.
    pub fn create(&self, control: &Control, device_id: Option<&str>) -> Result<(String, i64)> {
        let url = self.url()?;
        let (kind, code) =
            if control.has_owner()? { (LinkKind::Pair, CodeKind::Pair) } else { (LinkKind::Setup, CodeKind::Setup) };
        let (code, expires_at) = control.create_code(code, device_id, now_ms())?;
        let link = ConnectLink {
            kind,
            url,
            server_id: Some(self.server_id.clone()),
            code: Secret::new(code),
            fingerprint: self.fingerprint.clone(),
        };
        Ok((link.to_link(), expires_at))
    }
}

impl App {
    pub fn new(
        config: &Config,
        root: Root,
        control: Arc<Control>,
        links: Links,
        opens: Option<Arc<Opens>>,
        outside: Outside,
    ) -> Result<Arc<App>> {
        let key = mailbox::key(&root);
        Ok(Arc::new(App {
            data_dir: config.data_dir.clone(),
            root,
            mailbox: Arc::new(Mailbox::new(&config.data_dir, control.clone(), key, outside.clone(), config.opens_url.clone())),
            opens,
            files: Arc::new(Semaphore::new(blobs::MOST_AT_ONCE)),
            links,
            server_id: control.server_id()?,
            signing_key: control.signing_key()?,
            control,
            client_ip_header: config.client_ip_header.clone(),
            attempts: Attempts::default(),
            setting_up: Default::default(),
            sockets: Arc::new(Semaphore::new(MOST_SOCKETS)),
            signed_out: broadcast::channel(64).0,
            streams: Streams::default(),
            relay: Relay::new(tls::authorities(), config.allow_local_relay),
            sleeps: outside.sleeps,
            stop: watch::channel(false).0,
            settled: outside.settled,
        }))
    }

    fn client_ip(&self, parts: &Parts) -> IpAddr {
        let forwarded = self.client_ip_header.as_ref().and_then(|name| {
            // The last address is the one our own proxy added; a client can
            // write anything before it.
            let value = parts.headers.get_all(name).iter().next_back()?.to_str().ok()?;
            value.rsplit(',').next()?.trim().parse().ok()
        });
        let peer = parts.extensions.get::<Peer>().map(|peer| peer.0);
        forwarded.or(peer).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
    }

    async fn mailbox(&self) -> Result<&Arc<Mailbox>, Refusal> {
        self.mailbox.start().await?;
        Ok(&self.mailbox)
    }

    pub fn sign_out_all(&self) -> Result<()> {
        self.close(self.control.revoke_all()?);
        Ok(())
    }

    fn close(&self, devices: impl IntoIterator<Item = String>) {
        for device in devices {
            let _ = self.signed_out.send(device);
        }
    }
}

pub fn router(app: Arc<App>) -> Router {
    let lasting = Router::new()
        .route("/v1/setup", post(set_up))
        .route("/v1/login", post(log_in))
        .route("/v1/logout", post(log_out))
        .route("/v1/password", post(change_password))
        .route("/v1/recovery-key/confirm", post(confirm_recovery_key))
        .route("/v1/devices/{id}", delete(revoke))
        .route("/v1/notifications/subscription", put(subscribe).get(subscription).delete(unsubscribe))
        .route("/v1/pairing", post(create_pairing))
        .route("/v1/pairing/claim", post(claim_pairing))
        .route("/v1/move", post(begin_move))
        .route("/v1/move/{id}/bundle", put(move_bundle).layer(DefaultBodyLimit::max(MOST_BUNDLE_BYTES)))
        .route("/v1/move/{id}/secrets", put(move_secrets))
        .route("/v1/move/{id}/commit", post(commit_move))
        .route("/v1/move/{id}/cancel", post(cancel_move))
        .route("/v1/move/{id}/abandon", post(abandon_move))
        .route_layer(axum::middleware::from_fn_with_state(app.clone(), settle));
    lasting
        .route("/v1/info", get(info))
        .route("/v1/prove", post(prove))
        .route("/v1/sync", get(sync))
        .route("/v1/ops", post(ops))
        .route("/v1/move/{id}", get(move_status))
        .route("/v1/recovery-key", get(recovery_key))
        .route("/v1/devices", get(devices))
        .route("/v1/rpc/{command}", post(rpc))
        .route("/v1/sign-ins/redirect", post(sign_in_redirect))
        .route("/v1/sign-ins/{id}", get(sign_in))
        .route("/v1/blobs/{id}", get(download).put(upload))
        .route("/v1/attachments/{id}", get(attachment))
        .route("/v1/events", get(events))
        .route("/v1/notifications", get(notifications))
        .route("/v1/notifications/test", post(test_notification))
        .route("/v1/opens/check", post(check_opens))
        .fallback(|| async { Refusal::from(ErrorCode::NotFound) })
        .layer(axum::middleware::from_fn_with_state(app.clone(), guard))
        .layer(DefaultBodyLimit::max(MOST_BYTES))
        .with_state(app)
}

/// For changes that must not be undone by losing the disk.
async fn settle(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    if let Some(settled) = &app.settled
        && response.status().is_success()
        && let Err(error) = settled().await
    {
        return Refusal::from(error).into_response();
    }
    response
}

/// Checks the protocol version, and adds headers that keep a browser from
/// doing anything with an answer.
async fn guard(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let expected = request.headers().get(SERVER_HEADER);
    let version = request.headers().get(PROTOCOL_HEADER);
    let mut response = if expected.is_some_and(|id| id.as_bytes() != app.server_id.as_bytes()) {
        // Before the token is looked at: it is for another server.
        Refusal::from(ErrorCode::OtherServer).into_response()
    } else if version.is_some_and(|version| version.as_bytes() != PROTOCOL.to_string().as_bytes()) {
        Refusal::from(ErrorCode::ProtocolUnsupported).into_response()
    } else {
        next.run(request).await
    };
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; frame-ancestors 'none'"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (HeaderName::from_static("cross-origin-resource-policy"), "same-origin"),
    ] {
        response.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    response
}

/// A refused request, sent as [`comail_protocol::error::ApiError`].
#[derive(Debug)]
pub struct Refusal {
    code: ErrorCode,
    message: Cow<'static, str>,
    retry_after_ms: Option<u64>,
}

impl From<ErrorCode> for Refusal {
    fn from(code: ErrorCode) -> Self {
        let message = match code {
            ErrorCode::Unauthorized => "Sign in to continue.",
            ErrorCode::WrongLogin => "Wrong login or password.",
            ErrorCode::WrongCode => "This code is wrong, used or expired.",
            ErrorCode::Invalid => "The request is not valid.",
            ErrorCode::AlreadySetUp => "This server has an owner already.",
            ErrorCode::BadLogin => "A login has up to 64 letters, digits and the signs . _ @ + -",
            ErrorCode::BadPassword => "Use a password of 10 to 256 characters.",
            ErrorCode::DeviceLimit => "Too many devices are signed in. Sign one out first.",
            ErrorCode::TooManyAttempts => "Too many wrong tries. Wait before the next one.",
            ErrorCode::NotFound => "Not found.",
            ErrorCode::OtherServer => "This is another server.",
            ErrorCode::Reset => "The copy on this device has to start over.",
            ErrorCode::TooLarge => "This is too large to send.",
            ErrorCode::BlobMismatch => "The file didn't arrive whole. Send it again.",
            ErrorCode::ProtocolUnsupported => "This server doesn't speak this app's version.",
            ErrorCode::Busy => "Too much is running at once. Try again soon.",
            ErrorCode::WrongState => "This step doesn't fit the state of the move.",
            ErrorCode::StorageFull => "The space for mail on this server is full.",
            _ => "The server had a problem.",
        };
        Refusal { code, message: message.into(), retry_after_ms: None }
    }
}

impl From<(ErrorCode, &'static str)> for Refusal {
    fn from((code, message): (ErrorCode, &'static str)) -> Self {
        Refusal { code, message: message.into(), retry_after_ms: None }
    }
}

impl From<ApiError> for Refusal {
    fn from(error: ApiError) -> Self {
        Refusal { code: error.code, message: error.message.into(), retry_after_ms: error.retry_after_ms }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let mut error = ApiError::new(self.code, self.message.into_owned());
        error.retry_after_ms = self.retry_after_ms;
        (StatusCode::from_u16(self.code.status()).expect("a valid status"), Json(error)).into_response()
    }
}

impl From<anyhow::Error> for Refusal {
    fn from(error: anyhow::Error) -> Self {
        // Details could name files or people, so only the log gets them.
        tracing::error!("request failed: {error:#}");
        ErrorCode::Internal.into()
    }
}

impl From<JsonRejection> for Refusal {
    fn from(error: JsonRejection) -> Self {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE { ErrorCode::TooLarge.into() } else { ErrorCode::Invalid.into() }
    }
}

impl From<Refused> for Refusal {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Code => ErrorCode::WrongCode,
            Refused::AlreadySetUp => ErrorCode::AlreadySetUp,
            Refused::DeviceLimit => ErrorCode::DeviceLimit,
        }
        .into()
    }
}

/// A request from a signed-in device.
struct Auth(Session);

impl FromRequestParts<Arc<App>> for Auth {
    type Rejection = Refusal;

    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Refusal> {
        let token = parts.headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok());
        let token = token.and_then(|value| value.strip_prefix("Bearer ")).ok_or(ErrorCode::Unauthorized)?;
        Ok(Auth(app.control.session(token, now_ms())?.ok_or(ErrorCode::Unauthorized)?))
    }
}

/// A request that may be guessing a secret. It counts as a wrong try unless
/// the handler says otherwise.
struct Guess(IpAddr);

impl FromRequestParts<Arc<App>> for Guess {
    type Rejection = Refusal;

    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Refusal> {
        let ip = app.client_ip(parts);
        match app.attempts.start(ip, now_ms()) {
            Ok(()) => Ok(Guess(ip)),
            Err(wait) => Err(Refusal { retry_after_ms: Some(wait), ..ErrorCode::TooManyAttempts.into() }),
        }
    }
}

type Posted<T> = Result<Json<T>, JsonRejection>;
type Reply<T> = Result<T, Refusal>;

async fn info(State(app): State<Arc<App>>) -> Reply<Json<ServerInfo>> {
    Ok(Json(ServerInfo {
        server_id: app.server_id.clone(),
        protocol_min: PROTOCOL,
        protocol_max: PROTOCOL,
        version: env!("CARGO_PKG_VERSION").into(),
        needs_setup: !app.control.has_owner()?,
        now: now_ms(),
    }))
}

/// Show that this is the server a device knows. Everything signed comes from
/// our own settings, so nobody can pass a challenge on and use the answer.
/// Costs less than the connection it comes over, so it isn't slowed down.
async fn prove(State(app): State<Arc<App>>, body: Posted<ProofRequest>) -> Reply<Json<Proof>> {
    let Json(body) = body?;
    if body.challenge.len() != 64 || !body.challenge.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ErrorCode::Invalid.into());
    }
    let (url, fingerprint) = (app.links.url()?, app.links.fingerprint.clone());
    let signed = signed_bytes(&body.challenge, &app.server_id, fingerprint.as_ref(), &url);
    let signature = crypto::hex(app.signing_key.sign(&signed).as_ref());
    Ok(Json(Proof { server_id: app.server_id.clone(), fingerprint, url, signature }))
}

/// See whether the opens address works. It takes no address: only the one in
/// the settings is ever asked.
async fn check_opens(State(app): State<Arc<App>>, _: Auth) -> Reply<Json<OpensCheck>> {
    Ok(Json(match &app.opens {
        None => OpensCheck { address: None, result: OpensResult::NoAddress },
        Some(opens) => opens.check().await.ok_or(ErrorCode::Busy)?,
    }))
}

async fn sync(State(app): State<Arc<App>>, _: Auth, from: Result<Query<SyncFrom>, QueryRejection>) -> Reply<Json<SyncPage>> {
    let Query(from) = from.map_err(|_| ErrorCode::Invalid)?;
    let page = app.mailbox().await?.engine()?.changes(from).await?;
    Ok(Json(page.ok_or(ErrorCode::Reset)?))
}

async fn ops(State(app): State<Arc<App>>, _: Auth, body: Posted<OpsRequest>) -> Reply<Json<OpsReply>> {
    let Json(body) = body?;
    if body.ops.len() > MAX_OPS {
        return Err(ErrorCode::TooLarge.into());
    }
    Ok(Json(app.mailbox().await?.apply(body).await?.ok_or(ErrorCode::Busy)?))
}

async fn move_step(app: &App, step: MoveStep) -> Reply<Json<MoveStatus>> {
    Ok(Json(app.mailbox().await?.move_step(step).await?.ok_or(ErrorCode::Busy)??))
}

async fn begin_move(State(app): State<Arc<App>>, _: Auth, body: Posted<MoveBegin>) -> Reply<Json<MoveStatus>> {
    move_step(&app, MoveStep::Begin(body?.0)).await
}

async fn move_bundle(
    State(app): State<Arc<App>>,
    _: Auth,
    Path(id): Path<String>,
    body: Posted<MoveBundle>,
) -> Reply<Json<MoveStatus>> {
    move_step(&app, MoveStep::Bundle(id, Box::new(body?.0))).await
}

async fn move_secrets(
    State(app): State<Arc<App>>,
    _: Auth,
    Path(id): Path<String>,
    body: Posted<MoveSecrets>,
) -> Reply<Json<MoveStatus>> {
    move_step(&app, MoveStep::Secrets(id, body?.0)).await
}

async fn move_status(State(app): State<Arc<App>>, _: Auth, Path(id): Path<String>) -> Reply<Json<MoveStatus>> {
    move_step(&app, MoveStep::Status(id)).await
}

async fn commit_move(
    State(app): State<Arc<App>>,
    _: Auth,
    Path(id): Path<String>,
    body: Posted<MoveCommit>,
) -> Reply<Json<MoveStatus>> {
    move_step(&app, MoveStep::Commit(id, body?.0)).await
}

async fn cancel_move(State(app): State<Arc<App>>, _: Auth, Path(id): Path<String>) -> Reply<Json<MoveStatus>> {
    move_step(&app, MoveStep::Cancel(id)).await
}

async fn abandon_move(State(app): State<Arc<App>>, _: Auth, Path(id): Path<String>) -> Reply<Json<MoveStatus>> {
    move_step(&app, MoveStep::Abandon(id)).await
}

fn device_login(app: &App, device: NewDevice) -> DeviceLogin {
    DeviceLogin {
        server_id: app.server_id.clone(),
        server_key: crypto::hex(app.signing_key.public_key().as_ref()),
        device_id: device.id,
        login: device.login,
        token: Secret::new(device.token),
    }
}

async fn set_up(State(app): State<Arc<App>>, Guess(ip): Guess, body: Posted<SetupRequest>) -> Reply<Json<SetupReply>> {
    let Json(body) = body?;
    let _turn = app.setting_up.lock().await;
    app.control.check_setup(body.code.expose(), now_ms())??;
    app.attempts.succeeded(ip);
    let login = auth::normal_login(&body.login).ok_or(ErrorCode::BadLogin)?;
    if !auth::good_password(body.password.expose()) {
        return Err(ErrorCode::BadPassword.into());
    }
    let password_hash = auth::hash_password(body.password.expose().into()).await?;
    let recovery_key = keys::new_recovery_key(&app.data_dir, &app.root)?;
    let name = auth::device_name(&body.device_name);
    let device = app.control.set_up(body.code.expose(), &login, &password_hash, &recovery_key.to_text(), &name, now_ms())??;
    Ok(Json(SetupReply { device: device_login(&app, device), recovery_key }))
}

async fn log_in(State(app): State<Arc<App>>, Guess(ip): Guess, body: Posted<LoginRequest>) -> Reply<Json<DeviceLogin>> {
    let Json(body) = body?;
    if body.password.expose().len() > 256 {
        return Err(ErrorCode::WrongLogin.into());
    }
    let login = auth::normal_login(&body.login);
    let hash = app.control.owner()?.filter(|(owner, _)| Some(owner) == login.as_ref()).map(|(_, hash)| hash);
    let correct = auth::verify_password(body.password.expose().into(), hash.clone()).await?;
    let (true, Some(hash)) = (correct, hash) else { return Err(ErrorCode::WrongLogin.into()) };
    let name = auth::device_name(&body.device_name);
    let device = app.control.sign_in(&hash, &name, now_ms())?.ok_or(ErrorCode::WrongLogin)?;
    app.attempts.succeeded(ip);
    let device = device?;
    announce(&app, &device, &name);
    Ok(Json(device_login(&app, device)))
}

/// Tell the other devices, so one that nobody meant to add is noticed.
fn announce(app: &App, device: &NewDevice, name: &str) {
    app.mailbox.notify("device:added", json!({ "id": device.id, "name": name }));
}

async fn log_out(State(app): State<Arc<App>>, Auth(session): Auth) -> Reply<StatusCode> {
    app.control.revoke_device(&session.device_id)?;
    app.close([session.device_id]);
    Ok(StatusCode::NO_CONTENT)
}

async fn change_password(
    State(app): State<Arc<App>>,
    Auth(session): Auth,
    Guess(ip): Guess,
    body: Posted<PasswordChange>,
) -> Reply<StatusCode> {
    let Json(body) = body?;
    if !auth::good_password(body.new.expose()) {
        return Err(ErrorCode::BadPassword.into());
    }
    let hash = app.control.owner()?.map(|(_, hash)| hash);
    if body.current.expose().len() > 256 || !auth::verify_password(body.current.expose().into(), hash).await? {
        return Err(ErrorCode::WrongLogin.into());
    }
    app.attempts.succeeded(ip);
    let hash = auth::hash_password(body.new.expose().into()).await?;
    app.close(app.control.set_password(&hash, Some(&session.device_id))?);
    Ok(StatusCode::NO_CONTENT)
}

async fn recovery_key(State(app): State<Arc<App>>, _: Auth) -> Reply<Json<RecoveryKeyReply>> {
    let text = app.control.recovery_key()?.ok_or(ErrorCode::NotFound)?;
    let recovery_key = RecoveryKey::parse(&text).ok_or(ErrorCode::Internal)?;
    Ok(Json(RecoveryKeyReply { recovery_key }))
}

async fn confirm_recovery_key(State(app): State<Arc<App>>, _: Auth) -> Reply<StatusCode> {
    app.control.confirm_recovery_key()?;
    Ok(StatusCode::NO_CONTENT)
}

async fn devices(State(app): State<Arc<App>>, Auth(session): Auth) -> Reply<Json<Vec<Device>>> {
    let devices = app.control.devices()?.into_iter().map(|device| Device {
        current: device.id == session.device_id,
        id: device.id,
        name: device.name,
        created_at: device.created_at,
        last_seen: device.last_seen,
    });
    Ok(Json(devices.collect()))
}

async fn revoke(State(app): State<Arc<App>>, _: Auth, Path(id): Path<String>) -> Reply<StatusCode> {
    if !app.control.revoke_device(&id)? {
        return Err(ErrorCode::NotFound.into());
    }
    app.close([id]);
    Ok(StatusCode::NO_CONTENT)
}

async fn create_pairing(State(app): State<Arc<App>>, Auth(session): Auth) -> Reply<Json<PairingReply>> {
    let (link, expires_at) = app.links.create(&app.control, Some(&session.device_id))?;
    Ok(Json(PairingReply { link: Secret::new(link), expires_at }))
}

async fn claim_pairing(State(app): State<Arc<App>>, Guess(ip): Guess, body: Posted<ClaimRequest>) -> Reply<Json<DeviceLogin>> {
    let Json(body) = body?;
    let name = auth::device_name(&body.device_name);
    let device = app.control.pair(body.code.expose(), &name, now_ms())??;
    app.attempts.succeeded(ip);
    announce(&app, &device, &name);
    Ok(Json(device_login(&app, device)))
}

fn json_text(status: StatusCode, text: String) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], text).into_response()
}

async fn rpc(
    State(app): State<Arc<App>>,
    _: Auth,
    Path(command): Path<String>,
    headers: HeaderMap,
    body: Posted<Value>,
) -> Reply<Response> {
    let Json(args) = body?;
    engine::check(&command, &args).map_err(|forbidden| match forbidden {
        Forbidden::Unknown => Refusal::from((ErrorCode::NotFound, "This server doesn't know this command.")),
        Forbidden::DeviceOnly => (ErrorCode::Invalid, "This works only on the device itself.").into(),
        Forbidden::Files => (ErrorCode::Invalid, "Upload files first and name them by their blob.").into(),
    })?;
    let redirect = match headers.get(REDIRECT_HEADER) {
        Some(value) => {
            let address = value.to_str().ok().filter(|address| oauth::is_device_address(address));
            Some(address.ok_or((ErrorCode::Invalid, "A sign-in can only return to the device itself."))?.to_string())
        }
        None => None,
    };
    Ok(match app.mailbox().await?.run(command, args, redirect).await? {
        Outcome::Reply(reply) => json_text(StatusCode::OK, reply),
        Outcome::Failed(error) => json_text(StatusCode::UNPROCESSABLE_ENTITY, error),
        Outcome::SignIn { id, url } => {
            (StatusCode::ACCEPTED, Json(SignInPending { sign_in: SignInStarted { id, url } })).into_response()
        }
        Outcome::MissingBlob => return Err((ErrorCode::NotFound, "Upload the attachments again.").into()),
        Outcome::Busy => return Err(ErrorCode::Busy.into()),
    })
}

async fn sign_in(State(app): State<Arc<App>>, _: Auth, Path(id): Path<String>) -> Reply<Response> {
    Ok(match app.mailbox.sign_in(&id).ok_or(ErrorCode::NotFound)? {
        SignInState::Waiting => StatusCode::ACCEPTED.into_response(),
        SignInState::Done(reply) => json_text(StatusCode::OK, reply),
        SignInState::Failed(error) => json_text(StatusCode::UNPROCESSABLE_ENTITY, error),
    })
}

async fn sign_in_redirect(State(app): State<Arc<App>>, _: Auth, body: Posted<Redirect>) -> Reply<StatusCode> {
    let Json(body) = body?;
    let answer = match (body.code, body.error) {
        (Some(code), None) => Ok(code.expose().to_string()),
        (None, Some(error)) => Err(format!("the provider refused the sign-in: {}", error.chars().take(100).collect::<String>())),
        _ => return Err(ErrorCode::Invalid.into()),
    };
    if !app.mailbox.broker.deliver(body.state.expose(), answer) {
        return Err(ErrorCode::NotFound.into());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn upload(
    State(app): State<Arc<App>>,
    _: Auth,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Reply<StatusCode> {
    let id = BlobId::parse(&id).ok_or(ErrorCode::Invalid)?;
    let length = headers.get(header::CONTENT_LENGTH).and_then(|value| value.to_str().ok()?.parse().ok());
    let length = length.ok_or((ErrorCode::Invalid, "The request must say its length."))?;
    if length > blobs::MOST_BYTES {
        return Err(ErrorCode::TooLarge.into());
    }
    let engine = app.mailbox().await?.engine()?;
    // A file that is here is taken again, so that it is kept for another day.
    if !engine.has_blob(&id).await
        && let Some(limit) = app.control.storage_limit()?
        && app.mailbox.used_bytes().await?.saturating_add(length) > limit
    {
        return Err(ErrorCode::StorageFull.into());
    }
    let _turn = app.files.try_acquire().map_err(|_| ErrorCode::Busy)?;
    let content = blobs::receive(body, &id, length).await.ok_or(ErrorCode::BlobMismatch)?;
    if !engine.store_blob(&id, &content).await? {
        return Err(ErrorCode::BlobMismatch.into());
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Answers HEAD too, which tells whether an upload is needed.
async fn download(State(app): State<Arc<App>>, _: Auth, Path(id): Path<String>, request: Request) -> Reply<Response> {
    let id = BlobId::parse(&id).ok_or(ErrorCode::NotFound)?;
    let engine = app.mailbox().await?.engine()?;
    let size = engine.blob_size(&id).await.ok_or(ErrorCode::NotFound)?;
    if request.method() == axum::http::Method::HEAD {
        return Ok([(header::CONTENT_LENGTH, size)].into_response());
    }
    let turn = app.files.clone().acquire_owned().await.map_err(anyhow::Error::from)?;
    Ok(file(engine.blob(&id).await?, turn))
}

async fn attachment(State(app): State<Arc<App>>, _: Auth, Path(id): Path<i64>) -> Reply<Response> {
    let engine = app.mailbox().await?.engine()?;
    let turn = app.files.clone().acquire_owned().await.map_err(anyhow::Error::from)?;
    Ok(file(engine.attachment(id).await?.ok_or(ErrorCode::NotFound)?, turn))
}

/// A file as an answer. `turn` is held until it is sent.
fn file(content: Vec<u8>, turn: OwnedSemaphorePermit) -> Response {
    let length = content.len();
    let content = bytes::Bytes::from(content);
    let pieces = futures_util::stream::unfold((content, turn), |(mut rest, turn)| async move {
        let piece = rest.split_to(rest.len().min(64 * 1024));
        (!piece.is_empty()).then_some((Ok::<_, std::convert::Infallible>(piece), (rest, turn)))
    });
    let headers = [
        // Never shown as a page: it could hold anything.
        (header::CONTENT_TYPE, "application/octet-stream".to_string()),
        (header::CONTENT_DISPOSITION, "attachment".to_string()),
        (header::CONTENT_LENGTH, length.to_string()),
    ];
    (headers, Body::from_stream(pieces)).into_response()
}

async fn events(State(app): State<Arc<App>>, Auth(session): Auth, upgrade: WebSocketUpgrade) -> Reply<Response> {
    app.mailbox().await?;
    let place = app.sockets.clone().try_acquire_owned().map_err(|_| ErrorCode::Busy)?;
    Ok(upgrade.max_message_size(4096).on_upgrade(move |socket| async move {
        if let Err(error) = forward_events(&app, &session.device_id, socket).await {
            tracing::error!("events stopped: {error:#}");
        }
        drop(place);
    }))
}

async fn subscribe(State(app): State<Arc<App>>, Auth(session): Auth, body: Posted<Subscribe>) -> Reply<Json<Subscribed>> {
    let Json(body) = body?;
    if !app.streams.allows(&session.device_id, "subscribe", 10) {
        return Err(too_many());
    }
    let word = |text: &str| (1..=20).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_alphanumeric());
    if !word(&body.platform) || body.accounts.as_ref().is_some_and(|accounts| accounts.len() > 100) {
        return Err(ErrorCode::Invalid.into());
    }
    let fits = |tabs: &Vec<String>| tabs.len() <= 100 && tabs.iter().all(|tab| (1..=100).contains(&tab.len()));
    let none = body.tabs.as_ref().is_none_or(Vec::is_empty);
    if !body.tabs.as_ref().is_none_or(fits) || (body.scope == Scope::Tabs && none) {
        return Err(ErrorCode::Invalid.into());
    }
    if app.sleeps {
        return Err((ErrorCode::WrongState, "This server can't send notifications yet.").into());
    }
    if body.transport == Transport::Relay {
        let (Some(relay), Some(address), Some(key)) = (&body.relay, &body.relay_address, &body.public_key) else {
            return Err(ErrorCode::Invalid.into());
        };
        if !app.relay.accepts(relay, address, key).await {
            return Err((ErrorCode::Invalid, "This server can't use that relay.").into());
        }
    }
    let (id, token, cursor) = app.control.subscribe(&session.device_id, &body, now_ms())?;
    app.relay.forget(&id);
    if body.transport == Transport::Relay {
        // From now on this way only. Also starts to send what waits.
        app.streams.end(&id, notifications::REPLACED);
        app.streams.wake();
    }
    // Something in front of us often cuts connections that are silent.
    let direct = app.links.place.own_certificate;
    let ping_seconds = if direct { notifications::PING_SECONDS } else { notifications::PING_SECONDS_BEHIND_PROXY };
    let (scope, tabs) = in_force(&app, body.scope, body.tabs).await;
    Ok(Json(Subscribed { id, token, cursor, ping_seconds, scope, tabs }))
}

fn too_many() -> Refusal {
    let message = "Too many at once. Try again in a minute.".into();
    Refusal { retry_after_ms: Some(60_000), message, ..ErrorCode::TooManyAttempts.into() }
}

async fn unsubscribe(State(app): State<Arc<App>>, Auth(session): Auth) -> Reply<StatusCode> {
    let id = app.control.unsubscribe(&session.device_id)?.ok_or(ErrorCode::NotFound)?;
    app.streams.end(&id, notifications::ENDED);
    Ok(StatusCode::NO_CONTENT)
}

/// A device's choice as it works now: deleted tabs drop out, and without any
/// left it follows the shared settings. What it asked for stays stored.
async fn in_force(app: &App, scope: Scope, tabs: Option<Vec<String>>) -> (Scope, Option<Vec<String>>) {
    let (Scope::Tabs, Some(mut tabs)) = (scope, tabs) else { return (scope, None) };
    // Right after a start the mailbox may still be opening.
    let existing = async {
        app.mailbox.start().await?;
        app.mailbox.engine()?.inbox_tabs().await
    };
    match existing.await {
        Ok(existing) => tabs.retain(|tab| existing.contains(tab)),
        Err(error) => tracing::error!("can't read the inbox tabs: {error:#}"),
    }
    if tabs.is_empty() { (Scope::Shared, None) } else { (Scope::Tabs, Some(tabs)) }
}

async fn subscription(State(app): State<Arc<App>>, Auth(session): Auth) -> Reply<Json<Subscription>> {
    let found = app.control.subscription(&session.device_id)?.ok_or(ErrorCode::NotFound)?;
    let failing = app.relay.failing(&found.id);
    let (scope, tabs) = in_force(&app, found.scope, found.tabs).await;
    Ok(Json(Subscription {
        failing_since: failing.map(|failing| failing.since),
        failing_reason: failing.filter(|failing| failing.banned).map(|_| "banned".into()),
        scope,
        tabs,
        ..found
    }))
}

async fn test_notification(State(app): State<Arc<App>>, Auth(session): Auth) -> Reply<StatusCode> {
    if !app.streams.allows(&session.device_id, "test", 5) {
        return Err(too_many());
    }
    if !app.control.announce_test(&session.device_id, now_ms())? {
        return Err(ErrorCode::NotFound.into());
    }
    app.streams.wake();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
struct After {
    after: Option<i64>,
}

/// The stream. It takes only a notification token, and nothing else does.
async fn notifications(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    after: Result<Query<After>, QueryRejection>,
    upgrade: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Reply<Response> {
    // Before the token is looked at, so a device signed out in between is
    // noticed.
    let signed_out = app.signed_out.subscribe();
    let token = headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "));
    let token = token.ok_or(ErrorCode::Unauthorized)?;
    let Query(After { after }) = after.map_err(|_| ErrorCode::Invalid)?;
    let upgrade = upgrade.map_err(|_| ErrorCode::Invalid)?;
    let subscriber = app.control.subscriber(token, now_ms())?.ok_or(ErrorCode::Unauthorized)?;
    if let Some(cursor) = after {
        app.control.acknowledge(&subscriber.id, cursor, now_ms())?;
    }
    Ok(upgrade.max_message_size(4096).on_upgrade(move |socket| async move {
        let stop = app.stop.subscribe();
        let cursor = after.unwrap_or(0);
        if let Err(error) = app.streams.run(&app.control, &subscriber, cursor, signed_out, stop, socket).await {
            tracing::error!("notifications stopped: {error:#}");
        }
    }))
}

/// Send events until the device disconnects, goes quiet or is signed out.
async fn forward_events(app: &App, device_id: &str, mut socket: WebSocket) -> Result<()> {
    let mut stop = app.stop.subscribe();
    let mut signed_out = app.signed_out.subscribe();
    let mut events = app.mailbox.events()?;
    let mut notices = app.mailbox.notices();
    let mut ping = tokio::time::interval(PING);
    let mut answered = true;
    loop {
        // Checked at the start too, after subscribing: the device may have
        // been signed out while it connected.
        let (event, payload) = tokio::select! {
            () = net::stopping(&mut stop) => break,
            _ = ping.tick() => {
                // Also notices devices signed out by the admin command.
                if !answered || !app.control.still_signed_in(device_id)? {
                    break;
                }
                answered = false;
                match socket.send(Message::Ping(Default::default())).await {
                    Ok(()) => continue,
                    Err(_) => break,
                }
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => {
                    answered = true;
                    continue;
                }
            },
            device = signed_out.recv() => match device {
                Ok(device) if device != device_id => continue,
                Err(broadcast::error::RecvError::Lagged(_)) if app.control.still_signed_in(device_id)? => continue,
                _ => break,
            },
            event = events.next() => match event {
                Some(event) => event,
                None => break,
            },
            notice = notices.recv() => match notice {
                Ok(notice) => notice,
                Err(_) => continue,
            },
        };
        let text = json!({ "event": event, "payload": payload }).to_string();
        // A device that stopped reading must not hold this open.
        match tokio::time::timeout(PING, socket.send(Message::Text(text.into()))).await {
            Ok(Ok(())) => {}
            _ => break,
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), socket.send(Message::Close(None))).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_proxys_own_address_header_is_believed() {
        let ip = |header: Option<&str>, value: &str| {
            let (dir, control) = crate::control::tests::open();
            let mut config = Config::new(dir.path().into(), crate::config::KeySource::Keychain);
            config.client_ip_header = header.map(Into::into);
            let app = App::new(
                &config,
                Root::new([1; 32]),
                Arc::new(control),
                Links::new(Place::new(&config, 1), None, "id".into()),
                None,
                Outside::default(),
            )
            .unwrap();
            let mut request = axum::http::Request::builder().header("x-forwarded-for", value).body(()).unwrap();
            request.extensions_mut().insert(Peer([10, 0, 0, 1].into()));
            app.client_ip(&request.into_parts().0).to_string()
        };
        assert_eq!(ip(Some("x-forwarded-for"), "192.0.2.9, 198.51.100.7"), "198.51.100.7");
        assert_eq!(ip(Some("x-forwarded-for"), "rubbish"), "10.0.0.1");
        assert_eq!(ip(None, "192.0.2.9"), "10.0.0.1");
    }

    #[test]
    fn links_carry_the_fingerprint_only_of_our_own_certificate() {
        let mut config = Config::new("x".into(), crate::config::KeySource::Keychain);
        let fingerprint = Fingerprint::from_digest(&[1; 32]);
        let carried =
            |config: &Config| Links::new(Place::new(config, 8787), Some(fingerprint.clone()), "id".into()).fingerprint.is_some();
        assert!(carried(&config));
        // Forwarded from another port, as container hosts do.
        config.public_url = Some("https://192.0.2.7:13007".into());
        assert!(carried(&config));
        config.local_http_port = Some(8788);
        assert!(!carried(&config));
        config.local_http_port = None;
        config.public_url = Some("https://mail.example.com".into());
        assert!(!carried(&config));
    }
}
