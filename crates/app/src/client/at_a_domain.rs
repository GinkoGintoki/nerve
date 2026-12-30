//! Joining at a domain name, where a web server with a certificate from an
//! authority stands in front of Nerve.

use std::net::SocketAddr;

use nerve_server::{AppState, db::Db, tls::Certificate};
use nerve_tls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use nerve_tls::rustls::{RootCertStore, ServerConfig};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use super::*;

/// The only domain name that surely leads to this computer.
const NAME: &str = "localhost";

struct Nerve {
    addr: SocketAddr,
    db: Db,
    invite: String,
}

impl Nerve {
    async fn users(&self) -> i64 {
        self.db
            .call(|c| c.query_row("SELECT count(*) FROM users", [], |row| row.get(0)))
            .await
            .unwrap()
    }
}

/// The invite is one from home: it ends with Nerve's own identity.
async fn nerve() -> Nerve {
    let db = Db::open_in_memory().unwrap();
    let code = nerve_server::owner_invite_if_needed(&db).await.unwrap();
    let certificate = Certificate::temporary().unwrap();
    let invite = nerve_tls::invite_text(&code.unwrap(), Some(certificate.identity()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = AppState::new(db.clone()).with_certificate(certificate);
    tokio::spawn(nerve_server::serve(listener, state, std::future::pending()));
    Nerve { addr, db, invite }
}

struct Authority {
    certificate: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
}

impl Authority {
    fn new(name: &str) -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new([]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(DnType::CommonName, name);
        let certificate = params.self_signed(&key).unwrap().der().clone();
        let issuer = Issuer::new(params, key);
        Self {
            certificate,
            issuer,
        }
    }

    /// What stands in front of Nerve, with a certificate for this name.
    async fn front(&self, name: &str, nerve: SocketAddr) -> u16 {
        let key = KeyPair::generate().unwrap();
        let params = CertificateParams::new([name.to_owned()]).unwrap();
        let certificate = params.signed_by(&key, &self.issuer).unwrap();
        let key = PrivateKeyDer::try_from(key.serialize_der()).unwrap();
        let config = ServerConfig::builder_with_provider(nerve_tls::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.der().clone()], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((app, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    // The app may hang up here: that is what refusing looks like.
                    let Ok(mut app) = acceptor.accept(app).await else {
                        return;
                    };
                    let mut nerve = TcpStream::connect(nerve).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut app, &mut nerve).await;
                });
            }
        });
        port
    }

    /// The app of someone who trusts this authority, as all do the real ones.
    fn known_to(&self, port: u16) -> Option<Api> {
        let mut roots = RootCertStore::empty();
        roots.add(self.certificate.clone()).unwrap();
        let tls = nerve_tls::client_config_with(None, roots);
        Some(Api::through(&address(port), None, tls).unwrap())
    }
}

fn address(port: u16) -> String {
    format!("https://{NAME}:{port}")
}

/// As the sign-in window does it.
fn invited(port: u16, invite: &str) -> Api {
    let (_, identity) = nerve_tls::read_invite(invite).unwrap();
    Api::known(&address(port), identity).unwrap()
}

#[tokio::test]
async fn an_invite_from_home_works_at_the_domain() {
    let (nerve, authority) = (nerve().await, Authority::new("known to all"));
    let port = authority.front(NAME, nerve.addr).await;
    let api = invited(port, &nerve.invite);

    // Without the authority it is refused, which was the trouble.
    let reply = api.register(&nerve.invite, "ana", None, "password1").await;
    assert!(
        matches!(reply, Err(ClientError::Refused(Refused::Changed(_)))),
        "{reply:?}"
    );
    assert_eq!(nerve.users().await, 0);

    let by_name = authority.known_to(port);
    let (api, reply) = api
        .join_or(by_name, &nerve.invite, "ana", None, "password1")
        .await;
    let token = reply.unwrap().token;
    assert_eq!(nerve.users().await, 1);
    // From now on it is the name that counts: the web server gets a new
    // certificate every few weeks.
    assert_eq!(api.identity(), None);

    // Live events go the same way.
    let runtime = tokio::runtime::Handle::current();
    let (_gateway, mut updates) = Gateway::spawn(&runtime, api.gateway_url(), token);
    loop {
        let update = tokio::time::timeout(Duration::from_secs(5), updates.recv()).await;
        match update.expect("an update in time").expect("one more") {
            GatewayUpdate::Connecting { .. } => {}
            GatewayUpdate::Event(event) => {
                assert!(matches!(*event, ServerEvent::Ready { .. }), "{event:?}");
                break;
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn at_the_domain_an_impostor_still_gets_nothing() {
    let (nerve, authority) = (nerve().await, Authority::new("known to all"));
    let join = async |port, invite: &str| {
        let api = invited(port, &nerve.invite);
        let by_name = authority.known_to(port);
        let (api, reply) = api.join_or(by_name, invite, "ana", None, "password1").await;
        assert_eq!(nerve.users().await, 0);
        match reply {
            Err(ClientError::Refused(why)) => (api.identity().is_some(), why),
            other => panic!("{other:?}"),
        }
    };

    // Vouched for by an authority that nobody knows.
    let port = Authority::new("known to nobody")
        .front(NAME, nerve.addr)
        .await;
    let (strict, why) = join(port, &nerve.invite).await;
    assert!(strict && matches!(why, Refused::Changed(_)), "{why:?}");

    // By the right one, but for another name.
    let port = authority.front("nerve.example", nerve.addr).await;
    let (_, why) = join(port, &nerve.invite).await;
    assert_eq!(why, Refused::Invalid);

    // By the right one, but it isn't the invite that says who the server is:
    // this computer remembers it, so a person has to look at it.
    let port = authority.front(NAME, nerve.addr).await;
    let code = nerve_tls::read_invite(&nerve.invite).unwrap().0;
    let (strict, why) = join(port, code).await;
    assert!(strict && matches!(why, Refused::Changed(_)), "{why:?}");
}

/// At home nothing changes: the server's own certificate is the right one.
#[tokio::test]
async fn nerve_itself_is_known_by_its_identity() {
    let nerve = nerve().await;
    let api = invited(nerve.addr.port(), &nerve.invite);
    let identity = api.identity().cloned();
    let (api, reply) = api.join(&nerve.invite, "ana", None, "password1").await;
    reply.unwrap();
    assert!(identity.is_some() && api.identity() == identity.as_ref());
}

#[test]
fn only_a_name_can_be_vouched_for() {
    let by_name = |server: &str| {
        let identity = "abcd-efgh-ijkl-mnop-qrst-uvwx".parse().unwrap();
        let api = Api::known(server, Some(identity)).unwrap();
        api.by_name().map(|api| (api.identity, api.base))
    };
    for server in ["nerve.example", "https://nerve.example:8787"] {
        let (identity, base) = by_name(server).unwrap();
        assert_eq!(identity, None);
        assert_eq!(base, normalize_server(server).unwrap());
    }
    for server in ["192.168.10.3:7878", "203.0.113.7", "[2001:db8::1]:7878"] {
        assert_eq!(by_name(server), None, "{server}");
    }
}
