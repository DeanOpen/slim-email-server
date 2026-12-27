//! The Worker's side: the bucket and the ledger, over plain http that never
//! leaves the machine.

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use serde_json::json;
use slim_email_replica::{Head, Ledger, Replaced, Store};
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(60);
/// The largest piece is a raw message with its attachments.
const LARGEST: usize = 128 * 1024 * 1024;

pub struct Gateway {
    client: Client<HttpConnector, Full<Bytes>>,
    base: String,
}

/// What this container starts from. The Worker's `Start`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Start {
    pub head: Option<Head>,
    pub clean: bool,
    pub hold: bool,
}

impl Gateway {
    pub fn new(base: String) -> Gateway {
        Gateway { client: Client::builder(TokioExecutor::new()).build_http(), base }
    }

    async fn request(&self, method: Method, path: &str, body: impl Into<Bytes>) -> Result<(StatusCode, Bytes)> {
        let request = Request::builder().method(method).uri(format!("{}/{path}", self.base)).body(Full::from(body.into()))?;
        tokio::time::timeout(PATIENCE, async {
            let response = self.client.request(request).await?;
            let status = response.status();
            let body = Limited::new(response.into_body(), LARGEST).collect().await.map_err(|error| anyhow::anyhow!(error))?;
            Ok((status, body.to_bytes()))
        })
        .await
        .context("the Worker doesn't answer")?
    }

    async fn post(&self, path: &str, body: &impl Serialize) -> Result<Bytes> {
        match self.request(Method::POST, path, serde_json::to_vec(body)?).await? {
            (StatusCode::CONFLICT, _) => bail!(Replaced),
            (status, body) if status.is_success() => Ok(body),
            (status, _) => bail!("the Worker answered {status} to {path}"),
        }
    }

    pub async fn start(&self) -> Result<Start> {
        Ok(serde_json::from_slice(&self.post("start", &()).await?)?)
    }

    /// Ask right before a message goes out. An error means that it must not.
    pub async fn send(&self, action: i64, generation: u64) -> Result<()> {
        self.post("send", &json!({ "action": action, "generation": generation })).await.map(drop)
    }

    /// Fails when another container has taken over.
    pub async fn still_counts(&self) -> Result<()> {
        self.post("holds", &()).await.map(drop)
    }

    /// For the owner's page. No secrets, no mail.
    pub async fn problem(&self, text: &str) {
        let _ = self.request(Method::POST, "problem", text.as_bytes().to_vec()).await;
    }
}

#[async_trait]
impl Store for Gateway {
    async fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        match self.request(Method::GET, &format!("objects/{name}"), Vec::new()).await? {
            (StatusCode::OK, body) => Ok(Some(body.into())),
            (StatusCode::NOT_FOUND, _) => Ok(None),
            (status, _) => bail!("the bucket answered {status}"),
        }
    }

    async fn put(&self, name: &str, content: Bytes) -> Result<()> {
        let (status, _) = self.request(Method::PUT, &format!("objects/{name}"), content).await?;
        ensure!(status.is_success(), "the bucket answered {status}");
        Ok(())
    }

    async fn delete(&self, names: Vec<String>) -> Result<()> {
        self.post("delete", &names).await.map(drop)
    }
}

#[async_trait]
impl Ledger for Gateway {
    async fn commit(&self, head: &Head, clean: bool) -> Result<()> {
        self.post("commit", &json!({ "head": head, "clean": clean })).await.map(drop)
    }
}
