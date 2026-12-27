use anyhow::{Context, Result, bail, ensure};
use comail_protocol::secret::Secret;
use std::path::PathBuf;

/// Where the key that opens the data is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// A file outside the data folder.
    File(PathBuf),
    /// The system's keychain, for a server on somebody's own computer.
    Keychain,
    /// Given with the settings, as a secret of the host. As text, like in a key
    /// file.
    Given(Secret),
}

/// The language model behind search by meaning. It runs in this server, so no
/// mail goes anywhere for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchModel {
    /// Small, and part of the image.
    English,
    /// Understands more than 50 languages. Downloaded once, about 480 MB. An
    /// experiment: the engine is too strict about what it calls a match.
    Multilingual,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub key: KeySource,
    /// The https port, on every network this machine is in. 0 takes a free one.
    pub port: u16,
    /// Also serve plain http on this port, to this machine only: for a tunnel
    /// or proxy that runs here.
    pub local_http_port: Option<u16>,
    /// The address links name, when it isn't this machine's own on the home
    /// network. No trailing slash.
    pub public_url: Option<String>,
    /// Certificate and key files from an authority, instead of our own.
    pub certificate: Option<(PathBuf, PathBuf)>,
    /// Answer devices outside the home network too.
    pub allow_internet: bool,
    /// The public https address of the image that shows whether a message was
    /// opened: see [`crate::opens`]. Without it no message is tracked.
    pub opens_url: Option<url::Url>,
    /// Plain http for that image, to this machine only: a tunnel or web server
    /// in front makes it https. `None`: something else serves the image and
    /// hands the opens to [`crate::Handle::record_open`].
    pub opens_port: Option<u16>,
    /// Notifications may go through a relay in the home network.
    pub allow_local_relay: bool,
    /// Header holding the client's address, set by a proxy.
    pub client_ip_header: Option<String>,
    /// The data folder may vanish with the container, because something else
    /// copies it away and back.
    pub temporary_disk: bool,
    /// Started for the person at this computer: see [`crate::host`].
    pub host: bool,
    /// Also find mail by what it means. `None`: by its words only.
    pub smart_search: Option<SearchModel>,
}

pub const PORT: u16 = 8787;
pub const OPENS_PORT: u16 = 8789;

impl Config {
    pub fn new(data_dir: PathBuf, key: KeySource) -> Config {
        Config {
            data_dir,
            key,
            port: PORT,
            local_http_port: None,
            public_url: None,
            certificate: None,
            allow_internet: false,
            opens_url: None,
            opens_port: None,
            allow_local_relay: false,
            client_ip_header: None,
            temporary_disk: false,
            host: false,
            smart_search: None,
        }
    }

    /// `host` changes the defaults to those for somebody's own computer.
    pub fn from_env(host: bool, var: impl Fn(&str) -> Option<String>) -> Result<Config> {
        let var = |name: &str| var(name).filter(|value| !value.is_empty());
        let port =
            |name: &str| var(name).map(|text| text.parse().with_context(|| format!("{name} must be a port number"))).transpose();
        let data_dir = match var("SLIM_EMAIL_DATA_DIR") {
            Some(dir) => dir.into(),
            None if host => dirs::data_dir().context("this system has no folder for program data")?.join("slim-email-server"),
            None => "data".into(),
        };
        let key = match (var("SLIM_EMAIL_KEY"), var("SLIM_EMAIL_KEY_FILE")) {
            (Some(key), _) => {
                crate::keys::check_given(&key)?;
                KeySource::Given(Secret::new(key))
            }
            (None, Some(file)) => KeySource::File(file.into()),
            (None, None) if host => KeySource::Keychain,
            (None, None) => KeySource::File("keys/server.key".into()),
        };
        let mut config = Config::new(data_dir, key);
        config.host = host;
        config.port = port("SLIM_EMAIL_PORT")?.unwrap_or(PORT);
        config.local_http_port = port("SLIM_EMAIL_LOCAL_HTTP_PORT")?;
        config.public_url = var("SLIM_EMAIL_PUBLIC_URL").map(|text| public_url("SLIM_EMAIL_PUBLIC_URL", &text)).transpose()?;
        if config.public_url.is_none()
            && let Some(ip) = var("RUNPOD_PUBLIC_IP")
            && let Some(outside) = port(&format!("RUNPOD_TCP_PORT_{}", config.port))?
        {
            // RunPod forwards a port that changes when the Pod resets, and
            // tells which one.
            config.public_url = Some(public_url("RUNPOD_PUBLIC_IP", &format!("https://{ip}:{outside}"))?);
        }
        config.certificate = match (var("SLIM_EMAIL_CERT_FILE"), var("SLIM_EMAIL_CERT_KEY_FILE")) {
            (Some(certificate), Some(key)) => Some((certificate.into(), key.into())),
            (None, None) => None,
            _ => bail!("set both SLIM_EMAIL_CERT_FILE and SLIM_EMAIL_CERT_KEY_FILE, or neither"),
        };
        ensure!(
            config.certificate.is_none() || config.public_url.is_some(),
            "a certificate needs SLIM_EMAIL_PUBLIC_URL, the name it is for"
        );
        let switch = |name: &str| match var(name).as_deref() {
            None | Some("0") => Ok(false),
            Some("1") => Ok(true),
            Some(_) => bail!("{name} must be 1 or 0"),
        };
        config.allow_internet = switch("SLIM_EMAIL_ALLOW_INTERNET")?;
        config.temporary_disk = switch("SLIM_EMAIL_TEMPORARY_DISK")?;
        config.opens_url = var("SLIM_EMAIL_OPENS_URL")
            .map(|text| public_url("SLIM_EMAIL_OPENS_URL", &text)?.parse().context("SLIM_EMAIL_OPENS_URL is not a web address"))
            .transpose()?;
        let opens_port = port("SLIM_EMAIL_OPENS_PORT")?;
        ensure!(config.opens_url.is_some() || opens_port.is_none(), "SLIM_EMAIL_OPENS_PORT needs SLIM_EMAIL_OPENS_URL");
        // 0: something in front of this program serves the image.
        config.opens_port = config.opens_url.as_ref().map(|_| opens_port.unwrap_or(OPENS_PORT)).filter(|port| *port != 0);
        let opens = config.opens_url.as_ref().map(|url| url.as_str().trim_end_matches('/'));
        ensure!(
            config.opens_port.is_none() || opens != config.public_url.as_deref(),
            "SLIM_EMAIL_OPENS_URL must be another address than SLIM_EMAIL_PUBLIC_URL: the server itself stays closed to the internet"
        );
        config.allow_local_relay = switch("SLIM_EMAIL_ALLOW_LOCAL_RELAY")?;
        config.client_ip_header = var("SLIM_EMAIL_CLIENT_IP_HEADER");
        config.smart_search = match var("SLIM_EMAIL_SMART_SEARCH").as_deref() {
            None | Some("0") => None,
            Some("english" | "1") => Some(SearchModel::English),
            Some("multilingual") => Some(SearchModel::Multilingual),
            Some(_) => bail!("SLIM_EMAIL_SMART_SEARCH must be english, multilingual or 0"),
        };
        Ok(config)
    }
}

fn public_url(name: &str, text: &str) -> Result<String> {
    let url = url::Url::parse(text).with_context(|| format!("{name} is not a web address"))?;
    ensure!(url.scheme() == "https" && url.host().is_some(), "{name} must start with https://");
    ensure!(url.path() == "/" && url.query().is_none() && url.fragment().is_none(), "{name} must have no path");
    ensure!(url.username().is_empty() && url.password().is_none(), "{name} must have no user name");
    Ok(url.as_str().trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(vars: &[(&str, &str)]) -> Result<Config> {
        Config::from_env(false, |name| vars.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string()))
    }

    #[test]
    fn nothing_needs_to_be_set() {
        let config = config(&[("SLIM_EMAIL_PUBLIC_URL", "")]).unwrap();
        assert_eq!((config.port, config.local_http_port, config.allow_internet), (PORT, None, false));
        assert_eq!(config.key, KeySource::File("keys/server.key".into()));
    }

    #[test]
    fn search_by_meaning_is_a_choice() {
        let search = |value| config(&[("SLIM_EMAIL_SMART_SEARCH", value)]).map(|config| config.smart_search);
        assert_eq!((search("").unwrap(), search("0").unwrap()), (None, None));
        assert_eq!(search("english").unwrap(), Some(SearchModel::English));
        assert_eq!(search("multilingual").unwrap(), Some(SearchModel::Multilingual));
        assert!(search("klingon").is_err());
    }

    #[test]
    fn a_host_can_give_the_key_and_address() {
        let key = "q83vEjRWeJCrze8SNFZ4kKvN7xI0VniQq83vEjRWeJA=";
        let given = config(&[("SLIM_EMAIL_KEY", key), ("SLIM_EMAIL_KEY_FILE", "/keys/server.key")]).unwrap();
        assert_eq!(given.key, KeySource::Given(Secret::new(key)));
        let error = config(&[("SLIM_EMAIL_KEY", "hunter2")]).unwrap_err().to_string();
        assert!(error.contains("openssl rand") && !error.contains("hunter2"));

        let runpod = [("RUNPOD_PUBLIC_IP", "192.0.2.7"), ("RUNPOD_TCP_PORT_8787", "13007")];
        assert_eq!(config(&runpod).unwrap().public_url.unwrap(), "https://192.0.2.7:13007");
        assert_eq!(config(&runpod[..1]).unwrap().public_url, None);
        let own = [runpod[0], runpod[1], ("SLIM_EMAIL_PUBLIC_URL", "https://a.example")];
        assert_eq!(config(&own).unwrap().public_url.unwrap(), "https://a.example");
    }

    #[test]
    fn opens_need_an_address_of_their_own() {
        let none = config(&[]).unwrap();
        assert_eq!((none.opens_url, none.opens_port), (None, None));
        let url = ("SLIM_EMAIL_OPENS_URL", "https://o.example.com");
        let set = config(&[url]).unwrap();
        assert_eq!((set.opens_url.unwrap().as_str(), set.opens_port), ("https://o.example.com/", Some(OPENS_PORT)));
        // It opens nothing else.
        assert!(!set.allow_internet && set.local_http_port.is_none());
        assert_eq!(config(&[url, ("SLIM_EMAIL_OPENS_PORT", "9000")]).unwrap().opens_port, Some(9000));
        assert_eq!(config(&[url, ("SLIM_EMAIL_OPENS_PORT", "0")]).unwrap().opens_port, None);
        assert!(config(&[("SLIM_EMAIL_OPENS_PORT", "9000")]).is_err());
        assert!(config(&[("SLIM_EMAIL_OPENS_URL", "http://o.example.com")]).is_err());
        assert!(config(&[("SLIM_EMAIL_OPENS_URL", "https://o.example.com/x")]).is_err());
        let same = ("SLIM_EMAIL_PUBLIC_URL", "https://o.example.com/");
        assert!(config(&[url, same]).is_err());
        // A Worker in front keeps the two apart by itself.
        assert!(config(&[url, same, ("SLIM_EMAIL_OPENS_PORT", "0")]).is_ok());
    }

    #[test]
    fn only_https_addresses_are_public() {
        assert_eq!(public_url("X", "https://mail.example.com/").unwrap(), "https://mail.example.com");
        for bad in ["http://mail.example.com", "http://localhost", "https://a.example/x", "https://u:p@a.example", "mail"] {
            assert!(public_url("X", bad).is_err(), "{bad}");
        }
        assert!(config(&[("SLIM_EMAIL_CERT_FILE", "a")]).is_err());
        assert!(config(&[("SLIM_EMAIL_CERT_FILE", "a"), ("SLIM_EMAIL_CERT_KEY_FILE", "b")]).is_err());
        assert!(config(&[("SLIM_EMAIL_ALLOW_INTERNET", "yes")]).is_err());
    }
}
