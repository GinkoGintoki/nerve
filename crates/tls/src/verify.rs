//! The app's side: whether to talk to whoever answers.

use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, OtherError, RootCertStore,
    SignatureScheme,
};

use crate::{Identity, provider};

/// Why the app didn't talk to a server. Nothing was sent to it by then: no
/// password, no token, no invite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// This computer doesn't know the server yet; a person has to decide.
    Unknown(Identity),
    /// It isn't the one that this computer knows.
    Changed(Identity),
    /// It has a certificate from an authority, but not a good one: expired, or
    /// for another address.
    Invalid,
    /// It doesn't encrypt: a server from before Nerve did, or none at all.
    Unencrypted,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::Unknown(identity) => {
                write!(f, "this computer doesn't know the server {identity} yet")
            }
            Refused::Changed(identity) => write!(
                f,
                "this isn't the server that this computer knows, but {identity}"
            ),
            Refused::Invalid => {
                f.write_str("the server's certificate has expired or is for another address")
            }
            Refused::Unencrypted => {
                f.write_str("the server doesn't encrypt; it may need a newer nerve-server")
            }
        }
    }
}

impl StdError for Refused {}

/// Look for a [`Refused`] in what a connection failed with.
pub fn refused(err: &(dyn StdError + 'static)) -> Option<Refused> {
    let mut next = Some(err);
    while let Some(err) = next {
        if let Some(refused) = err.downcast_ref::<Refused>() {
            return Some(refused.clone());
        }
        next = match (err.downcast_ref::<Error>(), err.downcast_ref()) {
            (Some(Error::InvalidCertificate(CertificateError::Other(other))), _) => Some(&*other.0),
            (Some(Error::InvalidCertificate(_)), _) => return Some(Refused::Invalid),
            (Some(Error::InvalidMessage(_)), _) => return Some(Refused::Unencrypted),
            // Its `source` would leave out the error right inside.
            (_, Some(io)) => std::io::Error::get_ref(io).map(|e| e as &(dyn StdError + 'static)),
            _ => err.source(),
        };
    }
    None
}

/// Accept the server with this identity and no other. Without one, accept what
/// a browser would: a certificate from an authority for the server's name.
pub fn client_config(expected: Option<Identity>) -> Arc<ClientConfig> {
    let roots = webpki_roots::TLS_SERVER_ROOTS.to_vec();
    client_config_with(expected, RootCertStore { roots })
}

/// The same with other authorities, for tests.
pub fn client_config_with(expected: Option<Identity>, roots: RootCertStore) -> Arc<ClientConfig> {
    let authorities = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider())
        .build()
        .expect("there are authorities");
    let verifier = Verifier {
        expected,
        authorities,
    };
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("the provider can do TLS 1.2 and 1.3")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

#[derive(Debug)]
struct Verifier {
    expected: Option<Identity>,
    authorities: Arc<WebPkiServerVerifier>,
}

fn refuse(why: Refused) -> Error {
    Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(why))))
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let identity = Identity::of(certificate);
        if let Some(expected) = &self.expected {
            return if *expected == identity {
                Ok(ServerCertVerified::assertion())
            } else {
                Err(refuse(Refused::Changed(identity)))
            };
        }
        self.authorities
            .verify_server_cert(certificate, others, name, ocsp, now)
            .map_err(|err| match err {
                Error::InvalidCertificate(CertificateError::UnknownIssuer) => {
                    refuse(Refused::Unknown(identity))
                }
                // From an authority, but expired or for another name.
                err => err,
            })
    }

    // Anyone can show the certificate. These check that the server also has
    // the key that belongs to it.

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.authorities
            .verify_tls12_signature(message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.authorities
            .verify_tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.authorities.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reason_is_found_inside_other_errors() {
        let within = |err: Error| std::io::Error::other(std::io::Error::other(err));
        let unknown = Refused::Unknown(Identity::of(&CertificateDer::from(&b"nerve"[..])));
        assert_eq!(refused(&within(refuse(unknown.clone()))), Some(unknown));
        let expired = Error::InvalidCertificate(CertificateError::Expired);
        assert_eq!(refused(&within(expired)), Some(Refused::Invalid));
        let plain = Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType);
        assert_eq!(refused(&within(plain)), Some(Refused::Unencrypted));
        assert_eq!(refused(&within(Error::DecryptError)), None);
    }
}
