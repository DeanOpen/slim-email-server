//! Sign-ins at Google and others. The device catches the provider's redirect,
//! at an address only it can serve, and passes on the code; the secret that
//! makes the code useful (PKCE) never leaves the server. Each code is matched
//! to the sign-in that is waiting by its `state`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

/// The authorization code, or why there is none.
type Answer = Result<String, String>;

#[derive(Default)]
pub struct Broker(Mutex<HashMap<String, oneshot::Sender<Answer>>>);

impl Broker {
    /// Expect one redirect carrying `state`. `None` when it is in use.
    pub fn listen(self: &Arc<Self>, state: &str) -> Option<Expected> {
        use std::collections::hash_map::Entry;
        let (sender, answer) = oneshot::channel();
        match self.0.lock().unwrap().entry(state.to_string()) {
            Entry::Occupied(_) => return None,
            Entry::Vacant(slot) => slot.insert(sender),
        };
        Some(Expected { broker: self.clone(), state: state.to_string(), answer })
    }

    /// Hand over a redirect. Works once per state; false when none waits.
    pub fn deliver(&self, state: &str, answer: Answer) -> bool {
        let waiting = self.0.lock().unwrap().remove(state);
        waiting.is_some_and(|waiting| waiting.send(answer).is_ok())
    }
}

/// A redirect that hasn't arrived. Dropping it gives up.
pub struct Expected {
    broker: Arc<Broker>,
    state: String,
    answer: oneshot::Receiver<Answer>,
}

impl Expected {
    pub fn state(&self) -> &str {
        &self.state
    }

    pub async fn wait(&mut self, timeout: Duration) -> Answer {
        match tokio::time::timeout(timeout, &mut self.answer).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err("the sign-in was dropped".into()),
            Err(_) => Err("the sign-in took too long".into()),
        }
    }
}

impl Drop for Expected {
    fn drop(&mut self) {
        self.broker.0.lock().unwrap().remove(&self.state);
    }
}

/// Whether `address` is one only the device itself can receive: a port on the
/// device, or a link scheme of an app. Anything else could send the code to a
/// stranger.
pub fn is_device_address(address: &str) -> bool {
    let Ok(url) = url::Url::parse(address) else { return false };
    match url.scheme() {
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) && url.username().is_empty(),
        // An app's scheme is named after a domain it owns, or is our own.
        scheme => scheme.contains('.') || scheme == "slimemail",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn redirects_reach_only_the_matching_sign_in() {
        let broker = Arc::new(Broker::default());
        let mut a = broker.listen("a").unwrap();
        let mut b = broker.listen("b").unwrap();
        assert!(broker.listen("a").is_none());
        assert!(!broker.deliver("c", Ok("x".into())));
        assert!(broker.deliver("b", Ok("code-b".into())));
        assert!(!broker.deliver("b", Ok("again".into())));
        assert_eq!(b.wait(Duration::from_secs(1)).await.unwrap(), "code-b");
        assert!(a.wait(Duration::from_millis(1)).await.is_err());
        drop(a);
        assert!(!broker.deliver("a", Ok("late".into())));
    }

    #[test]
    fn codes_go_only_to_the_device() {
        for good in [
            "http://localhost:5000/",
            "http://127.0.0.1:5000/cb",
            "http://[::1]:5000",
            "com.example.app:/cb",
            "slimemail://signin",
        ] {
            assert!(is_device_address(good), "{good}");
        }
        for bad in [
            "https://evil.example/",
            "http://evil.example",
            "http://localhost.evil.example",
            "http://localhost@evil.example",
            "javascript:x",
            "",
        ] {
            assert!(!is_device_address(bad), "{bad}");
        }
    }
}
