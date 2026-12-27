//! Slim Email's server: keeps its owner's mailbox running, so mail syncs and
//! scheduled mail goes out while every device is off. One server, one owner.
//!
//! [`server::start`] runs it inside another program; `main.rs` is the program
//! of its own.

pub mod admin;
pub mod auth;
pub mod backup;
pub mod blobs;
pub mod config;
pub mod container;
pub mod control;
pub mod crypto;
pub mod engine;
pub mod host;
pub mod http;
pub mod keys;
pub mod mailbox;
pub mod net;
pub mod notifications;
pub mod oauth;
pub mod opens;
pub mod server;
pub mod tls;

pub use config::Config;
pub use server::{Handle, Outside, start, start_with};

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}
