//! Accepting connections, and this machine's address on the home network.

use anyhow::{Context, Result};
use axum::{Extension, Router};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

/// Connections open at once, in all and from one address. A device uses two
/// or three; a proxy on this machine isn't held to the second.
const MOST: usize = 256;
const MOST_PER_ADDRESS: usize = 32;
/// Time for the TLS handshake, and for a request's first lines.
const PATIENCE: Duration = Duration::from_secs(15);
/// Room for a request's first lines. Bodies pass through in pieces of this.
const MOST_HEADERS: usize = 64 * 1024;
/// Time running requests get when the server stops.
const GOODBYE: Duration = Duration::from_secs(3);

/// The address a connection came from.
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub IpAddr);

/// Whether an address belongs to a home network, this machine, or a private
/// network of the owner's devices (100.64.0.0/10, used by such services).
pub fn is_near(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let shared = ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]);
            ip.is_private() || ip.is_loopback() || ip.is_link_local() || shared
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

/// This machine's address on the network it reaches others through.
pub fn own_address() -> Result<Ipv4Addr> {
    // Connecting a UDP socket sends nothing; it only picks the way out.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).context("this machine is on no network")?;
    match socket.local_addr()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Ok(ip),
        _ => anyhow::bail!("this machine is on no network"),
    }
}

/// Ends when the server is asked to stop.
pub async fn stopping(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await.map(drop);
}

/// Serve `router` until `stop` becomes true. Without `tls`, only pass a
/// listener on this machine's own loopback address.
pub async fn serve(
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    router: Router,
    internet: bool,
    mut stop: watch::Receiver<bool>,
) {
    let places = Arc::new(Semaphore::new(MOST));
    let callers = Callers::default();
    let mut connections = JoinSet::new();
    loop {
        let (stream, peer) = tokio::select! {
            () = stopping(&mut stop) => break,
            Some(_) = connections.join_next() => continue,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    // Mostly too many open files, which passes.
                    tracing::warn!("can't accept a connection: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let ip = peer.ip().to_canonical();
        if !internet && !is_near(ip) {
            // Closed without an answer. A router that forwards the port keeps
            // the sender's address, so this holds then too.
            continue;
        }
        let Ok(place) = places.clone().try_acquire_owned() else { continue };
        let Some(call) = callers.enter(ip) else { continue };
        let _ = stream.set_nodelay(true);
        let router = router.clone().layer(Extension(Peer(ip)));
        let (tls, stop) = (tls.clone(), stop.clone());
        connections.spawn(async move {
            match tls {
                None => talk(stream, router, stop).await,
                Some(tls) => {
                    if let Ok(Ok(stream)) = tokio::time::timeout(PATIENCE, tls.accept(stream)).await {
                        talk(stream, router, stop).await;
                    }
                }
            }
            drop((place, call));
        });
    }
    drop(listener);
    let _ = tokio::time::timeout(GOODBYE, async { while connections.join_next().await.is_some() {} }).await;
}

async fn talk(stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static, router: Router, mut stop: watch::Receiver<bool>) {
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(TokioTimer::new()).header_read_timeout(PATIENCE).max_buf_size(MOST_HEADERS);
    let connection = http.serve_connection(TokioIo::new(stream), TowerToHyperService::new(router)).with_upgrades();
    let mut connection = std::pin::pin!(connection);
    tokio::select! {
        // A broken connection is the client's business.
        _ = &mut connection => {}
        () = stopping(&mut stop) => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

#[derive(Clone, Default)]
struct Callers(Arc<Mutex<HashMap<IpAddr, usize>>>);

struct Call(Callers, IpAddr);

impl Callers {
    fn enter(&self, ip: IpAddr) -> Option<Call> {
        let mut callers = self.0.lock().unwrap();
        let count = callers.entry(ip).or_default();
        if *count >= MOST_PER_ADDRESS && !ip.is_loopback() {
            return None;
        }
        *count += 1;
        Some(Call(self.clone(), ip))
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let mut callers = self.0.0.lock().unwrap();
        if let Some(count) = callers.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                callers.remove(&self.1);
            }
        }
    }
}

/// The address part of a link, for a server answering on `port`.
pub fn home_url(port: u16, internet: bool) -> Result<String> {
    let ip = own_address()?;
    anyhow::ensure!(
        !crate::container::is_inner_address(ip),
        "this container has a network of its own, so its address is unknown: set SLIM_EMAIL_PUBLIC_URL to https://, the address of \
         the machine it runs on, and the port"
    );
    anyhow::ensure!(
        internet || is_near(ip.into()),
        "this machine is directly on the internet ({ip}), not on a home network; see \"Away from home\" in the README"
    );
    Ok(format!("https://{}", SocketAddr::from((ip, port))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_near_addresses_are_near() {
        for near in [
            "192.168.1.9",
            "10.0.0.1",
            "172.31.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "100.100.1.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(is_near(near.parse().unwrap()), "{near}");
        }
        for far in ["8.8.8.8", "172.32.0.1", "100.128.0.1", "2001:4860::1", "::ffff:8.8.8.8", "0.0.0.0"] {
            assert!(!is_near(far.parse().unwrap()), "{far}");
        }
    }

    #[test]
    fn one_address_cant_take_every_connection() {
        let callers = Callers::default();
        let near: IpAddr = "192.168.1.9".parse().unwrap();
        let mut calls: Vec<_> = (0..MOST_PER_ADDRESS).map(|_| callers.enter(near).unwrap()).collect();
        assert!(callers.enter(near).is_none());
        assert!(callers.enter("192.168.1.10".parse().unwrap()).is_some());
        calls.pop();
        assert!(callers.enter(near).is_some());
        drop(calls);
        assert!(callers.0.lock().unwrap().is_empty());
    }
}
