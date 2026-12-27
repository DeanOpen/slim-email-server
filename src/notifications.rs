//! Notifications without anyone's push service: each device subscribes to its
//! own server and holds a stream open. See docs/notifications.md.

mod queue;
mod relay;
mod stream;

pub use queue::{Mail, News, Subscriber};
pub use relay::{Relay, Sender};
use serde::{Deserialize, Serialize};
pub use stream::Streams;

/// Seconds between pings a phone starts with. Behind a tunnel or proxy, which
/// often cuts what is silent for 100 seconds, fewer.
pub const PING_SECONDS: u32 = 240;
pub const PING_SECONDS_BEHIND_PROXY: u32 = 90;

/// Closing codes of the stream.
pub const REPLACED: u16 = 4000;
pub const ENDED: u16 = 4001;

/// How messages reach the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Transport {
    /// It holds a stream open.
    Socket,
    /// Through the relay, for devices only their maker can wake.
    Relay,
}

/// How much of a message may leave the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Show {
    Full,
    Sender,
    None,
}

/// Which new mail a device announces. Its own choice, whatever others do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Scope {
    /// What the settings shared by all devices say.
    #[default]
    Shared,
    Important,
    All,
    /// Chosen inbox tabs. When none of them is left, like [`Scope::Shared`].
    Tabs,
}

/// `PUT /v1/notifications/subscription`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscribe {
    pub transport: Transport,
    pub platform: String,
    /// With [`Transport::Relay`]: the P-256 key that messages are encrypted
    /// to, as base64url. The private key never leaves the device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    /// With [`Transport::Relay`]: its https address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// With [`Transport::Relay`]: what the relay answered at registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_address: Option<String>,
    pub show: Show,
    /// Ids of the accounts to announce. `None`: all, also later ones.
    #[serde(default)]
    pub accounts: Option<Vec<i64>>,
    #[serde(default)]
    pub scope: Scope,
    /// With [`Scope::Tabs`]: which, as in the setting `notificationTabs`.
    #[serde(default)]
    pub tabs: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscribed {
    pub id: String,
    /// Opens the stream and nothing else.
    pub token: String,
    /// Where the stream begins.
    pub cursor: i64,
    pub ping_seconds: u32,
    /// The choice in force: without tabs that don't exist any more.
    #[serde(default)]
    pub scope: Scope,
    #[serde(default)]
    pub tabs: Option<Vec<String>>,
}

/// How a device's subscription is: `GET /v1/notifications/subscription`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscription {
    pub id: String,
    pub transport: Transport,
    pub show: Show,
    pub accounts: Option<Vec<i64>>,
    #[serde(default)]
    pub scope: Scope,
    /// With [`Scope::Tabs`]: which, as in the setting `notificationTabs`.
    #[serde(default)]
    pub tabs: Option<Vec<String>>,
    /// Since when its relay has taken nothing (ms since 1970).
    pub failing_since: Option<i64>,
    /// `banned` when the relay doesn't want this server any more.
    pub failing_reason: Option<String>,
}

/// What the server says on the stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum FromServer {
    Show {
        cursor: i64,
        /// The same for the same message, so a repeat replaces it.
        key: String,
        account: i64,
        thread: i64,
        message: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        at: i64,
    },
    /// Read, archived or deleted elsewhere.
    Clear {
        cursor: i64,
        keys: Vec<String>,
    },
    /// So many older messages fell out of the queue.
    More {
        cursor: i64,
        count: u32,
    },
    Test {
        cursor: i64,
    },
    /// The answer to a ping. Exactly `{"type":"pong"}`.
    Pong,
    /// From a newer version.
    #[serde(other)]
    Unknown,
}

impl FromServer {
    pub fn cursor(&self) -> Option<i64> {
        match self {
            FromServer::Show { cursor, .. }
            | FromServer::Clear { cursor, .. }
            | FromServer::More { cursor, .. }
            | FromServer::Test { cursor } => Some(*cursor),
            FromServer::Pong | FromServer::Unknown => None,
        }
    }
}

/// What a device says on the stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum FromDevice {
    /// Dealt with, up to and including this one.
    Ack { cursor: i64 },
    /// Exactly `{"type":"ping"}`.
    Ping,
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// The guide's examples are what other programs are written from.
    #[test]
    fn the_guides_examples_are_what_the_server_says() {
        let guide = include_str!("../docs/notifications.md");
        let (mut server, mut device) = (0, 0);
        for line in guide.lines().filter(|line| line.starts_with("{ \"type\"")) {
            let example: Value = serde_json::from_str(line).unwrap();
            let again = match serde_json::from_str(line).unwrap() {
                FromServer::Unknown => {
                    device += 1;
                    let message: FromDevice = serde_json::from_str(line).unwrap();
                    assert_ne!(message, FromDevice::Unknown, "{line}");
                    serde_json::to_value(message)
                }
                message => {
                    server += 1;
                    serde_json::to_value(message)
                }
            };
            assert_eq!(again.unwrap(), example);
        }
        assert_eq!((server, device), (5, 2));
        assert_eq!(serde_json::to_string(&FromServer::Pong).unwrap(), r#"{"type":"pong"}"#);
        assert_eq!(serde_json::to_string(&FromDevice::Ping).unwrap(), r#"{"type":"ping"}"#);

        let subscribe = guide.lines().find(|line| line.starts_with("{ \"transport\"")).unwrap();
        let Subscribe { transport, show, accounts, .. } = serde_json::from_str(subscribe).unwrap();
        assert_eq!((transport, show, accounts), (Transport::Socket, Show::Full, None));
    }

    #[test]
    fn what_isnt_shown_isnt_there() {
        let show = |title: Option<&str>, body: Option<&str>| {
            let (title, body) = (title.map(Into::into), body.map(Into::into));
            serde_json::to_value(FromServer::Show {
                cursor: 1,
                key: "m2".into(),
                account: 1,
                thread: 3,
                message: 2,
                title,
                body,
                at: 4,
            })
        };
        let none = json!({ "type": "show", "cursor": 1, "key": "m2", "account": 1, "thread": 3, "message": 2, "at": 4 });
        assert_eq!(show(None, None).unwrap(), none);
        assert!(show(Some("Bob"), None).unwrap().get("body").is_none());
    }
}
