//! Receives files a device uploads, such as attachments of a draft. The mail
//! engine keeps them, encrypted, under the SHA-256 of their content.

use crate::crypto;
use axum::body::Body;
use comail_protocol::blob::BlobId;
use http_body_util::BodyExt;
use std::time::Duration;

/// Above what mail servers commonly accept.
pub const MOST_BYTES: u64 = 50 * 1024 * 1024;
/// Files that may be in memory at once, on their way in or out: the engine
/// encrypts each as a whole.
pub const MOST_AT_ONCE: usize = 2;
/// An upload that sends nothing for this long is dropped.
const STALLED: Duration = Duration::from_secs(60);

/// The whole body, or `None` when it isn't what `id` and `length` announce or
/// stopped coming.
pub async fn receive(mut body: Body, id: &BlobId, length: u64) -> Option<Vec<u8>> {
    // Grows as data arrives, so a false announcement takes no memory.
    let mut content = Vec::new();
    while let Some(frame) = tokio::time::timeout(STALLED, body.frame()).await.ok()? {
        let Ok(data) = frame.ok()?.into_data() else { continue };
        if (content.len() + data.len()) as u64 > length {
            return None;
        }
        content.extend_from_slice(&data);
    }
    (content.len() as u64 == length && BlobId::from_digest(&crypto::sha256(&content)) == *id).then_some(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_announced_content_is_taken() {
        let id = BlobId::from_digest(&crypto::sha256(b"hello"));
        let receive = async |body: &'static str, length| super::receive(Body::from(body), &id, length).await;
        assert_eq!(receive("hello", 5).await.unwrap(), b"hello");
        for (body, length) in [("hello", 4), ("hello", 6), ("jello", 5), ("", 0)] {
            assert!(receive(body, length).await.is_none(), "{body} {length}");
        }
    }
}
