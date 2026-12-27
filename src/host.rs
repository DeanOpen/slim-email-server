//! Running the server on somebody's own computer, for the desktop app: it runs
//! as a process of its own, so mail goes out while the app is closed.
//!
//! The app calls `slim-email-server host status|start|stop`, which print a
//! [`Status`]. The server leaves its state in `host.json` in the data folder;
//! whether it is alive shows in the folder's lock.

use crate::config::Config;
use crate::server::{Lock, create_private};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Stopped,
    Starting,
    Running,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub code: String,
    pub message: String,
}

/// `ServerHostStatus` of the desktop app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub supported: bool,
    pub state: State,
    pub error: Option<Problem>,
    pub url: Option<String>,
    pub start_at_sign_in: bool,
    /// A server with an owner has its data on this computer, running or not:
    /// a reinstalled app gets back in with `host start` and `host link --json`.
    pub has_owner: bool,
    /// Always null until an install for other machines is published.
    pub install_command: Option<String>,
}

/// host.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Note {
    state: State,
    #[serde(default)]
    error: Option<Problem>,
    #[serde(default)]
    url: Option<String>,
    /// Kept, because links name it.
    #[serde(default)]
    port: Option<u16>,
}

const NAME: &str = "slim-email-server";
const STOP_FILE: &str = "stop";

pub struct Host {
    config: Config,
}

impl Host {
    pub fn new(config: Config) -> Host {
        Host { config }
    }

    fn file(&self) -> PathBuf {
        self.config.data_dir.join("host.json")
    }

    fn read(&self) -> Note {
        let note = std::fs::read(self.file()).ok().and_then(|text| serde_json::from_slice(&text).ok());
        note.unwrap_or(Note { state: State::Stopped, error: None, url: None, port: None })
    }

    fn write(&self, note: &Note) -> Result<()> {
        let new = tempfile::NamedTempFile::new_in(&self.config.data_dir)?;
        serde_json::to_writer(&new, note)?;
        new.persist(self.file())?;
        Ok(())
    }

    fn alive(&self) -> Result<bool> {
        Ok(self.config.data_dir.exists() && Lock::take(&self.config)?.is_none())
    }

    fn at_sign_in(&self) -> Result<auto_launch::AutoLaunch> {
        let program = std::env::current_exe()?;
        let program = program.to_str().context("the program's path has unusual characters")?;
        Ok(auto_launch::AutoLaunchBuilder::new()
            .set_app_name(NAME)
            .set_app_path(program)
            .set_use_launch_agent(true)
            .set_args(&["host", "run"])
            .build()?)
    }

    pub fn status(&self) -> Result<Status> {
        let note = self.read();
        let (state, error) = match (self.alive()?, note.state) {
            (true, State::Running) => (State::Running, None),
            (true, _) => (State::Starting, None),
            (false, State::Stopped) => (State::Stopped, None),
            (false, State::Failed) => (State::Failed, note.error),
            // It says it runs, but nothing holds the lock.
            (false, State::Starting | State::Running) => {
                let message = "The server ended unexpectedly.".to_string();
                (State::Failed, Some(Problem { code: "stopped".into(), message }))
            }
        };
        Ok(Status {
            supported: auto_launch::AutoLaunch::is_support(),
            state,
            error,
            url: note.url.filter(|_| state == State::Running),
            start_at_sign_in: self.at_sign_in()?.is_enabled().unwrap_or(false),
            has_owner: crate::keys::has_owner(&self.config.data_dir),
            install_command: None,
        })
    }

    pub fn start(&self, start_at_sign_in: bool) -> Result<Status> {
        let at_sign_in = self.at_sign_in()?;
        if start_at_sign_in {
            // On Linux it goes into a folder in here, which a new account may not have.
            #[cfg(target_os = "linux")]
            std::fs::create_dir_all(dirs::home_dir().context("there is no home folder")?.join(".config"))?;
            at_sign_in.enable().context("can't start the server at sign-in")?;
        } else if at_sign_in.is_enabled().unwrap_or(false) {
            at_sign_in.disable()?;
        }
        if self.alive()? {
            return self.status();
        }
        create_private(&self.config.data_dir)?;
        let _ = std::fs::remove_file(self.config.data_dir.join(STOP_FILE));
        self.write(&Note { state: State::Starting, error: None, url: None, ..self.read() })?;

        let mut command = Command::new(std::env::current_exe()?);
        command.args(["host", "run"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // Its own group, so it outlives the app and its terminal.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0000_0008 | 0x0000_0200);
        let mut child = command.spawn().context("can't start the server program")?;
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end && self.read().state == State::Starting && child.try_wait()?.is_none() {
            std::thread::sleep(Duration::from_millis(50));
        }
        self.status()
    }

    /// Also stops it from starting at sign-in.
    pub fn stop(&self) -> Result<Status> {
        let at_sign_in = self.at_sign_in()?;
        if at_sign_in.is_enabled().unwrap_or(false) {
            at_sign_in.disable()?;
        }
        if self.alive()? {
            std::fs::write(self.config.data_dir.join(STOP_FILE), "")?;
            let end = Instant::now() + Duration::from_secs(20);
            while self.alive()? {
                anyhow::ensure!(Instant::now() < end, "the server doesn't stop");
                std::thread::sleep(Duration::from_millis(100));
            }
        } else if self.config.data_dir.exists() {
            self.write(&Note { state: State::Stopped, error: None, url: None, ..self.read() })?;
        }
        self.status()
    }

    /// Be the server, until asked to stop.
    pub async fn run(mut self, stop_signal: impl Future<Output = ()>) -> Result<()> {
        create_private(&self.config.data_dir)?;
        if self.alive()? {
            // Started twice, by the app and at sign-in.
            return Ok(());
        }
        let stop_file = self.config.data_dir.join(STOP_FILE);
        let _ = std::fs::remove_file(&stop_file);
        let mut note = Note { state: State::Starting, error: None, url: None, ..self.read() };
        self.write(&note)?;
        if let Some(port) = note.port {
            self.config.port = port;
        } else if std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, self.config.port)).is_err() {
            // Taken by another program: any free port will do the first time.
            self.config.port = 0;
        }
        let started = async {
            let server = crate::start(&self.config).await?;
            let url = server.url();
            anyhow::Ok((server, url))
        };
        let (server, url) = match started.await {
            Ok(started) => started,
            Err(error) => {
                note.state = State::Failed;
                note.error = Some(Problem { code: "start_failed".into(), message: format!("{error:#}") });
                self.write(&note)?;
                return Err(error);
            }
        };
        note.state = State::Running;
        note.port = Some(server.port);
        note.url = url.ok();
        self.write(&note)?;
        let asked = async {
            while !stop_file.exists() {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        };
        tokio::select! { _ = asked => {}, _ = stop_signal => {} }
        // Before the lock goes, so nobody sees a server that vanished.
        note.state = State::Stopped;
        note.url = None;
        self.write(&note)?;
        server.stop().await;
        let _ = std::fs::remove_file(&stop_file);
        Ok(())
    }
}
