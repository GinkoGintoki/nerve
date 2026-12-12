//! The relay's UDP sockets: one per address of this computer.
//!
//! WebRTC ignores replies that don't come from the address it sent to. A
//! single socket on "every address" (0.0.0.0) leaves the reply address to the
//! system, which picks it by route: the app on the server's own computer sends
//! to 127.0.0.1 from the network address, and would get its replies from the
//! network address. (Choosing the reply address per packet isn't possible on
//! macOS.) So each address gets its own socket, which answers from that
//! address, and the list follows the computer's addresses as VPNs or Wi-Fi
//! come and go.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// How often this computer's addresses are checked for changes.
pub const RESCAN: Duration = Duration::from_secs(5);
/// Larger than any packet WebRTC sends.
const MAX_PACKET: usize = 2048;

/// A packet, and the socket it came in on: replies go out the same way.
pub struct Datagram {
    pub socket: Arc<UdpSocket>,
    pub from: SocketAddr,
    /// When it arrived. The streamer's app judges from these times how much
    /// the network takes, so waiting for the relay must not count.
    pub at: Instant,
    pub data: Vec<u8>,
}

pub struct Sockets {
    listen: SocketAddr,
    /// The task receiving on each address; dropping it closes the socket.
    bound: HashMap<IpAddr, Receiver>,
    /// Addresses that couldn't be used, so each is reported once.
    failed: HashSet<IpAddr>,
    received: mpsc::Sender<Datagram>,
}

struct Receiver(JoinHandle<()>);

impl Drop for Receiver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Sockets {
    /// Bind `listen`; for 0.0.0.0, every IPv4 address of this computer, and
    /// for [::] every address. Received packets go to `received`.
    pub fn bind(listen: SocketAddr, received: mpsc::Sender<Datagram>) -> io::Result<Self> {
        let mut sockets = Self {
            listen,
            bound: HashMap::new(),
            failed: HashSet::new(),
            received,
        };
        if sockets.follows_changes() {
            let addresses = local_addresses(listen.ip())?;
            let mut last_error = None;
            for &ip in &addresses {
                if let Err(err) = sockets.add(ip) {
                    last_error = Some(err);
                }
            }
            if sockets.bound.is_empty() {
                return Err(last_error.unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::AddrNotAvailable, "no network address")
                }));
            }
        } else {
            sockets.add(listen.ip())?;
        }
        Ok(sockets)
    }

    /// Whether [`Sockets::rescan`] has anything to do.
    pub fn follows_changes(&self) -> bool {
        self.listen.ip().is_unspecified()
    }

    /// Start using new addresses and let go of the ones that are gone.
    pub fn rescan(&mut self) {
        let addresses = match local_addresses(self.listen.ip()) {
            Ok(addresses) => addresses,
            Err(err) => return tracing::warn!("listing this computer's addresses: {err}"),
        };
        self.bound.retain(|ip, _| addresses.contains(ip));
        self.failed.retain(|ip| addresses.contains(ip));
        for ip in addresses {
            if !self.bound.contains_key(&ip) {
                let _ = self.add(ip);
            }
        }
    }

    fn add(&mut self, ip: IpAddr) -> io::Result<()> {
        let port = self.listen.port();
        let socket = match bind(SocketAddr::new(ip, port)) {
            Ok(socket) => socket,
            Err(err) => {
                if self.failed.insert(ip) {
                    tracing::warn!(%ip, port, "voice can't use this address: {err}");
                }
                return Err(err);
            }
        };
        tracing::debug!(%ip, port, "voice listening");
        self.failed.remove(&ip);
        let task = tokio::spawn(receive(Arc::new(socket), self.received.clone()));
        self.bound.insert(ip, Receiver(task));
        Ok(())
    }
}

async fn receive(socket: Arc<UdpSocket>, received: mpsc::Sender<Datagram>) {
    let mut buf = vec![0u8; MAX_PACKET];
    loop {
        match socket.recv_from(&mut buf).await {
            Ok((len, from)) => {
                let datagram = Datagram {
                    socket: socket.clone(),
                    from,
                    at: Instant::now(),
                    data: buf[..len].to_vec(),
                };
                if received.send(datagram).await.is_err() {
                    return; // the relay has stopped
                }
            }
            // Windows reports "port unreachable" for an earlier send this way.
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
            Err(err) => {
                tracing::debug!("voice socket: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

fn bind(addr: SocketAddr) -> io::Result<UdpSocket> {
    let socket = std::net::UdpSocket::bind(addr)?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket)
}

/// This computer's addresses that a client could send to.
fn local_addresses(listen: IpAddr) -> io::Result<HashSet<IpAddr>> {
    let addresses = if_addrs::get_if_addrs()?
        .into_iter()
        .map(|interface| interface.ip())
        .filter(|ip| match ip {
            IpAddr::V4(_) => true,
            // Link-local IPv6 addresses only work together with an interface number.
            IpAddr::V6(v6) => listen.is_ipv6() && !v6.is_unicast_link_local(),
        })
        .collect();
    Ok(addresses)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn every_address_gets_a_socket() {
        let (tx, _rx) = mpsc::channel(1);
        // A free port (port 0 would give each address a different one).
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let sockets = Sockets::bind(SocketAddr::from(([0, 0, 0, 0], port)), tx).unwrap();
        assert!(sockets.follows_changes());
        let localhost = IpAddr::from([127, 0, 0, 1]);
        assert!(
            sockets.bound.contains_key(&localhost),
            "{:?}",
            sockets.bound.keys()
        );
        assert!(
            sockets.bound.keys().all(IpAddr::is_ipv4),
            "0.0.0.0 means IPv4 only"
        );
    }
}
