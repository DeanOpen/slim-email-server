//! The open streams, one per subscription.

use super::{ENDED, FromDevice, FromServer, REPLACED};
use crate::control::Control;
use crate::net;
use crate::now_ms;
use anyhow::Result;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::{broadcast, oneshot, watch};
use tokio::time::Instant;

/// A device that says nothing for this long is gone.
const SILENCE: Duration = Duration::from_secs(60 * 60);
/// How often a stream looks whether its subscription goes on. Only for devices
/// signed out by a command beside the server; all else ends it at once.
const LOOK: Duration = Duration::from_secs(30);
/// For a message to leave.
const PATIENCE: Duration = Duration::from_secs(30);
const GOING_AWAY: u16 = 1001;

const MINUTE: Duration = Duration::from_secs(60);

/// A stream's number, and what closes it.
type Open = (u64, oneshot::Sender<u16>);
/// Which device asked for what.
type Asked = (String, &'static str);

pub struct Streams {
    /// The number of an open stream, and how to end it with a closing code.
    open: Mutex<(u64, HashMap<String, Open>)>,
    /// Changes when something was announced.
    news: watch::Sender<()>,
    /// Requests of the current minute, by device and kind.
    recent: Mutex<(Instant, HashMap<Asked, u32>)>,
}

impl Default for Streams {
    fn default() -> Self {
        Streams { open: Mutex::default(), news: watch::channel(()).0, recent: Mutex::new((Instant::now(), HashMap::new())) }
    }
}

impl Streams {
    /// Something was put into a queue.
    pub fn wake(&self) {
        self.news.send_replace(());
    }

    pub fn news(&self) -> watch::Receiver<()> {
        self.news.subscribe()
    }

    /// Close a subscription's stream, with [`ENDED`] or [`REPLACED`].
    pub fn end(&self, id: &str, code: u16) {
        if let Some((_, end)) = self.open.lock().unwrap().1.remove(id) {
            let _ = end.send(code);
        }
    }

    /// Whether a device may do this once more in this minute.
    pub fn allows(&self, device_id: &str, what: &'static str, most: u32) -> bool {
        let mut recent = self.recent.lock().unwrap();
        if recent.0.elapsed() >= MINUTE {
            *recent = (Instant::now(), HashMap::new());
        }
        let count = recent.1.entry((device_id.to_string(), what)).or_default();
        *count += 1;
        *count <= most
    }

    fn enter(&self, id: &str) -> (u64, oneshot::Receiver<u16>) {
        let (end, ended) = oneshot::channel();
        let mut open = self.open.lock().unwrap();
        open.0 += 1;
        let number = open.0;
        if let Some((_, before)) = open.1.insert(id.to_string(), (number, end)) {
            let _ = before.send(REPLACED);
        }
        (number, ended)
    }

    fn leave(&self, id: &str, number: u64) {
        let mut open = self.open.lock().unwrap();
        if open.1.get(id).is_some_and(|(current, _)| *current == number) {
            open.1.remove(id);
        }
    }

    /// Send what waits after `cursor` and all that follows, until either side
    /// ends it. `signed_out` must have been subscribed to before the token was
    /// looked at.
    pub async fn run(
        &self,
        control: &Control,
        subscriber: &super::Subscriber,
        cursor: i64,
        mut signed_out: broadcast::Receiver<String>,
        mut stop: watch::Receiver<bool>,
        mut socket: WebSocket,
    ) -> Result<()> {
        let (number, ended) = self.enter(&subscriber.id);
        let mut news = self.news.subscribe();
        let code = tokio::select! {
            // First, so nothing is sent any more once it is over.
            biased;
            code = ended => Ok(Some(code.unwrap_or(ENDED))),
            () = signed_out_is(&mut signed_out, control, &subscriber.device_id) => Ok(Some(ENDED)),
            () = net::stopping(&mut stop) => Ok(Some(GOING_AWAY)),
            code = forward(control, &subscriber.id, cursor, &mut news, &mut socket) => code,
        };
        self.leave(&subscriber.id, number);
        if let Some(code) = code? {
            let close = Message::Close(Some(CloseFrame { code, reason: Default::default() }));
            let _ = tokio::time::timeout(Duration::from_secs(1), socket.send(close)).await;
        }
        Ok(())
    }
}

async fn signed_out_is(signed_out: &mut broadcast::Receiver<String>, control: &Control, device_id: &str) {
    loop {
        match signed_out.recv().await {
            Ok(device) if device != device_id => {}
            Err(broadcast::error::RecvError::Lagged(_)) if control.still_signed_in(device_id).unwrap_or(false) => {}
            _ => return,
        }
    }
}

/// Returns the code to close with, or `None` when the device is gone.
async fn forward(
    control: &Control,
    id: &str,
    mut cursor: i64,
    news: &mut watch::Receiver<()>,
    socket: &mut WebSocket,
) -> Result<Option<u16>> {
    let mut look = tokio::time::interval(LOOK);
    let mut heard = Instant::now();
    loop {
        news.borrow_and_update();
        for message in control.waiting(id, cursor, now_ms())? {
            if !send(socket, &message).await? {
                return Ok(None);
            }
            cursor = cursor.max(message.cursor().unwrap_or(cursor));
            // There may be more.
            news.mark_changed();
        }
        tokio::select! {
            _ = news.changed() => {}
            _ = look.tick() => {
                if !control.still_subscribed(id, now_ms())? {
                    return Ok(Some(ENDED));
                }
                if heard.elapsed() > SILENCE {
                    return Ok(None);
                }
            }
            message = socket.recv() => {
                let Some(Ok(message)) = message else { return Ok(None) };
                heard = Instant::now();
                let text = match &message {
                    Message::Text(text) => text.as_str(),
                    Message::Close(_) => return Ok(None),
                    _ => continue,
                };
                match serde_json::from_str(text) {
                    Ok(FromDevice::Ack { cursor }) => control.acknowledge(id, cursor, now_ms())?,
                    Ok(FromDevice::Ping) if !send(socket, &FromServer::Pong).await? => return Ok(None),
                    // From a newer app, or nonsense.
                    _ => {}
                }
            }
        }
    }
}

/// False when the device doesn't take it.
async fn send(socket: &mut WebSocket, message: &FromServer) -> Result<bool> {
    let text = serde_json::to_string(message)?;
    Ok(matches!(tokio::time::timeout(PATIENCE, socket.send(Message::Text(text.into()))).await, Ok(Ok(()))))
}
