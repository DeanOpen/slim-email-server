use anyhow::{Context, Result, bail};
use slim_email_server::host::Host;
use slim_email_server::{Config, admin, container, tls};
use std::io::IsTerminal;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    if let ["help" | "--help" | "-h"] = args[..] {
        println!("{}", admin::HELP);
        return Ok(());
    }
    // `host link` and others are the same commands for this computer's server.
    let host = args.first() == Some(&"host");
    if host {
        args.remove(0);
    }
    let config = Config::from_env(host, |name| std::env::var(name).ok().or_else(|| container::main_process_var(name)))?;
    if host && let ["status"] | ["start"] | ["start", "--at-sign-in"] | ["stop"] = args[..] {
        let host = Host::new(config);
        let status = match args[0] {
            "status" => host.status(),
            "start" => host.start(args.len() == 2),
            _ => host.stop(),
        }?;
        println!("{}", serde_json::to_string(&status)?);
        return Ok(());
    }

    // Two threads are plenty for waiting on mail servers, and keep memory low.
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let result = runtime.block_on(async {
        match &args[..] {
            ["run"] if host => {
                log();
                Host::new(config).run(stop_signal()).await
            }
            [] | ["serve"] if !host => {
                log();
                serve(config).await
            }
            ["healthcheck"] => tokio::time::timeout(Duration::from_secs(5), healthcheck(config.port)).await?,
            args => admin::run(&config, args).await,
        }
    });
    // Don't wait for a mail server that is slow to answer.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

fn log() {
    // The engine's messages can name people and mail, so only its errors are
    // kept unless RUST_LOG asks for more.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "error,slim_email_server=info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
}

async fn serve(config: Config) -> Result<()> {
    let server = slim_email_server::start(&config).await?;
    match server.url() {
        Ok(url) => tracing::info!("ready at {url}"),
        Err(error) => tracing::warn!("ready on port {}, but no link can be made: {error:#}", server.port),
    }
    if !server.has_owner()? {
        if std::io::stdout().is_terminal() {
            admin::run(&config, &["link"]).await?;
        } else {
            // A link is a secret, so it doesn't go to a log.
            tracing::info!("no owner yet: run \"slim-email-server link\" on this machine");
        }
    }
    stop_signal().await;
    server.stop().await;
    Ok(())
}

async fn stop_signal() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("signals work");
        tokio::select! { _ = interrupt => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = interrupt.await;
}

/// For the container's health check: its image has no HTTP client.
async fn healthcheck(port: u16) -> Result<()> {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.context("the server doesn't answer")?;
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls::client_without_checks()?));
    let mut stream = connector.connect("localhost".try_into()?, stream).await?;
    stream.write_all(b"GET /v1/info HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await?;
    let mut answer = [0; 12];
    stream.read_exact(&mut answer).await?;
    if &answer != b"HTTP/1.1 200" {
        bail!("the server is not healthy");
    }
    Ok(())
}
