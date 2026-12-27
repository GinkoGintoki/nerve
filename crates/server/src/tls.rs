//! Encrypted connections on the server's one TCP port.
//!
//! The server makes its certificate at the first start and keeps it for good:
//! apps recognize the server by it (see `nerve-tls`).

use std::io::{ErrorKind, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::serve::Listener;
use nerve_tls::Identity;
use nerve_tls::rustls::ServerConfig;
use nerve_tls::rustls::pki_types::pem::PemObject;
use nerve_tls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio_rustls::TlsAcceptor;
use tokio_util::either::Either;

/// In the data directory; holds the certificate and its secret key.
pub const FILE: &str = "identity.pem";

/// How long a new connection may take to say what it wants.
const GREETING: Duration = Duration::from_secs(10);
/// What every encrypted connection starts with.
const HANDSHAKE: u8 = 0x16;

/// The server's certificate, ready for use.
pub struct Certificate {
    identity: Identity,
    acceptor: TlsAcceptor,
}

impl Certificate {
    /// The one in `data_dir`, or a new one if there is none. Never replaces
    /// one it can't read: every app would take that for another server.
    pub fn of(data_dir: &Path) -> anyhow::Result<Self> {
        let path = data_dir.join(FILE);
        let pem = match std::fs::read(&path) {
            Ok(pem) => pem,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let pem = make()?;
                write_secret(&path, &pem).with_context(|| format!("writing {}", path.display()))?;
                pem
            }
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        Self::from_pem(&pem).with_context(|| {
            format!(
                "{} is damaged. Restore it from a backup. If there is none, delete it: \
                 the server then gets a new identity, and every app asks about it",
                path.display()
            )
        })
    }

    /// One that nobody knows, for tests.
    pub fn temporary() -> anyhow::Result<Self> {
        Self::from_pem(&make()?)
    }

    fn from_pem(pem: &[u8]) -> anyhow::Result<Self> {
        let certificate = CertificateDer::from_pem_slice(pem).context("the certificate")?;
        let key = PrivateKeyDer::from_pem_slice(pem).context("the key")?;
        let identity = Identity::of(&certificate);
        let mut config = ServerConfig::builder_with_provider(nerve_tls::provider())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            identity,
            acceptor: Arc::new(config).into(),
        })
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }
}

fn make() -> anyhow::Result<Vec<u8>> {
    let key = rcgen::KeyPair::generate()?;
    // The name is never looked at. It is valid until the year 4096.
    let certificate = rcgen::CertificateParams::new(["nerve".to_owned()])?.self_signed(&key)?;
    Ok(format!("{}{}", certificate.pem(), key.serialize_pem()).into_bytes())
}

/// Readable by this user only, and never half a file under this name.
fn write_secret(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let part = path.with_extension("part");
    let _ = std::fs::remove_file(&part);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&part)?;
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&part, path)
}

type Connection = Either<tokio_rustls::server::TlsStream<TcpStream>, TcpStream>;

/// Hands out connections once they are encrypted. Ones from this computer may
/// also be plain: nobody can listen there, and a web server in front of Nerve
/// (with its own certificate) talks to it that way.
pub struct Encrypted {
    ready: mpsc::Receiver<(Connection, SocketAddr)>,
    addr: SocketAddr,
    accepting: AbortHandle,
}

impl Encrypted {
    pub fn new(mut listener: TcpListener, certificate: &Certificate) -> std::io::Result<Self> {
        let addr = listener.local_addr()?;
        let acceptor = certificate.acceptor.clone();
        let (tx, ready) = mpsc::channel(64);
        let accepting = tokio::spawn(async move {
            loop {
                let (stream, peer) = Listener::accept(&mut listener).await;
                let (acceptor, tx) = (acceptor.clone(), tx.clone());
                // Each on its own, so that a slow one keeps nobody waiting.
                tokio::spawn(async move {
                    let greeted = tokio::time::timeout(GREETING, greet(stream, peer, &acceptor));
                    if let Ok(Some(connection)) = greeted.await {
                        let _ = tx.send((connection, peer)).await;
                    }
                });
            }
        });
        Ok(Self {
            ready,
            addr,
            accepting: accepting.abort_handle(),
        })
    }
}

impl Drop for Encrypted {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

impl Listener for Encrypted {
    type Io = Connection;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Connection, SocketAddr) {
        match self.ready.recv().await {
            Some(connection) => connection,
            // Only if the task above is gone, and it never ends by itself.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.addr)
    }
}

async fn greet(stream: TcpStream, peer: SocketAddr, acceptor: &TlsAcceptor) -> Option<Connection> {
    let _ = stream.set_nodelay(true);
    let mut first = [0];
    if stream.peek(&mut first).await.ok()? == 0 {
        return None;
    }
    if first[0] == HANDSHAKE {
        match acceptor.accept(stream).await {
            Ok(stream) => return Some(Either::Left(stream)),
            // Usual for an app that doesn't know this server yet.
            Err(err) => tracing::debug!("no encrypted connection with {peer}: {err}"),
        }
        return None;
    }
    if peer.ip().to_canonical().is_loopback() {
        return Some(Either::Right(stream));
    }
    tracing::info!("turned away {peer}: its app is from before connections were encrypted");
    let _ = turn_away(stream).await;
    None
}

/// Say in plain HTTP why not; older apps show the message.
async fn turn_away(mut stream: TcpStream) -> std::io::Result<()> {
    let error = nerve_proto::ApiError {
        code: "encryption_required".into(),
        message: "this server needs a newer version of Nerve, one that encrypts".into(),
    };
    let body = serde_json::to_string(&error)?;
    let reply = format!(
        "HTTP/1.1 426 Upgrade Required\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(reply.as_bytes()).await?;
    stream.shutdown().await?;
    // Closing with something unread would take the reply back.
    let mut rest = [0; 4096];
    let drained = async { while matches!(stream.read(&mut rest).await, Ok(n) if n > 0) {} };
    let _ = tokio::time::timeout(Duration::from_secs(2), drained).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_stays_the_same_server() {
        let dir = tempfile::tempdir().unwrap();
        let first = Certificate::of(dir.path()).unwrap();
        let again = Certificate::of(dir.path()).unwrap();
        assert_eq!(first.identity(), again.identity());
        assert_ne!(
            first.identity(),
            Certificate::temporary().unwrap().identity()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = std::fs::metadata(dir.path().join(FILE)).unwrap();
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_damaged_one_is_kept_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        Certificate::of(dir.path()).unwrap();
        let path = dir.path().join(FILE);
        let whole = std::fs::read(&path).unwrap();
        let half = &whole[..whole.len() / 2];
        std::fs::write(&path, half).unwrap();
        let err = Certificate::of(dir.path()).err().unwrap();
        assert!(format!("{err:#}").contains("is damaged"), "{err:#}");
        assert_eq!(std::fs::read(&path).unwrap(), half);
    }

    /// Everyone gets to see the certificate, so showing it proves nothing.
    #[tokio::test]
    async fn a_copied_certificate_is_no_use_without_its_key() {
        use nerve_tls::rustls::ServerConfig;
        use nerve_tls::rustls::sign::{CertifiedKey, SingleCertAndKey};

        let (right, other) = (make().unwrap(), make().unwrap());
        let certificate = CertificateDer::from_pem_slice(&right).unwrap();
        let identity = Identity::of(&certificate);
        for (key, works) in [(&right, true), (&other, false)] {
            let key = PrivateKeyDer::from_pem_slice(key).unwrap();
            let provider = nerve_tls::provider();
            let key = provider.key_provider.load_private_key(key).unwrap();
            let shown = CertifiedKey::new(vec![certificate.clone()], key);
            let config = ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_cert_resolver(Arc::new(SingleCertAndKey::from(shown)));
            let (app, server) = tokio::io::duplex(16 * 1024);
            let server = TlsAcceptor::from(Arc::new(config)).accept(server);
            let app =
                tokio_rustls::TlsConnector::from(nerve_tls::client_config(Some(identity.clone())))
                    .connect("nerve.example".try_into().unwrap(), app);
            let (app, _) = tokio::join!(app, server);
            assert_eq!(app.is_ok(), works);
        }
    }

    /// Greets a connection as if it came from `peer`; what the other side
    /// sent and got.
    async fn plain_from(peer: &str) -> (Option<Connection>, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let request = b"POST /api/auth/login HTTP/1.1\r\nHost: nerve\r\n\r\n";
            stream.write_all(request).await.unwrap();
            let mut reply = String::new();
            let read = stream.read_to_string(&mut reply);
            let _ = tokio::time::timeout(Duration::from_millis(500), read).await;
            reply
        });
        let (stream, _) = listener.accept().await.unwrap();
        let certificate = Certificate::temporary().unwrap();
        let peer = SocketAddr::new(peer.parse().unwrap(), 50_000);
        let greeted = greet(stream, peer, &certificate.acceptor).await;
        (greeted, client.await.unwrap())
    }

    #[tokio::test]
    async fn plain_connections_only_from_this_computer() {
        for here in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert!(plain_from(here).await.0.is_some(), "{here}");
        }
        for elsewhere in [
            "192.168.1.20",
            "203.0.113.7",
            "::ffff:10.0.0.2",
            "2001:db8::1",
        ] {
            let (greeted, reply) = plain_from(elsewhere).await;
            assert!(greeted.is_none(), "{elsewhere}");
            assert!(reply.starts_with("HTTP/1.1 426 "), "{elsewhere}: {reply}");
            let (_, body) = reply.split_once("\r\n\r\n").unwrap();
            let error: nerve_proto::ApiError = serde_json::from_str(body).unwrap();
            assert_eq!(error.code, "encryption_required");
        }
    }
}
