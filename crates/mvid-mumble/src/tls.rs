//! rustls configuration for Mumble clients and servers.
//!
//! This crate uses the `ring` crypto provider. Every config built here passes
//! that provider explicitly, so it does not depend on process-wide defaults;
//! [`install_default_crypto_provider`] additionally installs it as the process
//! default (idempotent) for other rustls users in the same process.
//!
//! Server verification for clients ([`ServerVerification`]):
//! * `Pinned(sha1)` — accept only a server certificate whose DER SHA-1 matches
//!   (hostname and chain are ignored; handshake signatures are still checked).
//! * `AcceptAny` — accept any certificate (dev only; logs a warning).
//! * `WebPki` — normal WebPKI validation against the Mozilla root set
//!   (`webpki-roots`), including the hostname.
//!
//! Server config ([`server_config`]) requests, but does not require, a client
//! certificate and accepts any self-signed one, after checking that the client
//! proved possession of its key. Read the peer certificate with
//! [`peer_cert_hash`].

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};

use crate::cert::{Identity, cert_hash, normalize_sha1_hex};
use crate::error::{Error, Result};

/// The crypto provider used by this crate (`ring`).
pub fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Installs `ring` as rustls' process-wide default provider.
///
/// Safe to call any number of times; if another provider is already installed
/// it is left in place (this crate's configs never rely on the default).
pub fn install_default_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none()
        && rustls::crypto::ring::default_provider()
            .install_default()
            .is_err()
    {
        tracing::debug!("a rustls default crypto provider was installed concurrently");
    }
}

/// How a client authenticates the server certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerVerification {
    /// Accept only a certificate whose lowercase hex SHA-1 (over the DER) equals
    /// this value. Colons/uppercase are accepted and normalised.
    Pinned(String),
    /// Accept any certificate. Development only.
    AcceptAny,
    /// Standard WebPKI validation against the bundled Mozilla roots.
    WebPki,
}

/// Builds a rustls client config that presents `identity` as client
/// certificate and verifies the server as specified.
pub fn client_config(
    identity: &Identity,
    verification: ServerVerification,
) -> Result<Arc<rustls::ClientConfig>> {
    install_default_crypto_provider();
    let provider = crypto_provider();
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let builder = match verification {
        ServerVerification::Pinned(pin) => {
            let pin = normalize_sha1_hex(&pin)?;
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(LenientServerVerifier {
                    pin: Some(pin),
                    algs: provider.signature_verification_algorithms,
                }))
        }
        ServerVerification::AcceptAny => {
            tracing::warn!(
                "TLS server certificate verification is DISABLED (accept-any); use only for development"
            );
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(LenientServerVerifier {
                    pin: None,
                    algs: provider.signature_verification_algorithms,
                }))
        }
        ServerVerification::WebPki => {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            builder.with_root_certificates(roots)
        }
    };
    let config = builder.with_client_auth_cert(
        vec![identity.cert_der().clone()],
        identity.key_der().clone_key(),
    )?;
    Ok(Arc::new(config))
}

/// Builds a rustls server config presenting `identity`, which requests an
/// optional client certificate and accepts any (self-signed) one.
pub fn server_config(identity: &Identity) -> Result<Arc<rustls::ServerConfig>> {
    install_default_crypto_provider();
    let provider = crypto_provider();
    let verifier = Arc::new(AnyClientCertVerifier {
        algs: provider.signature_verification_algorithms,
    });
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![identity.cert_der().clone()],
            identity.key_der().clone_key(),
        )?;
    Ok(Arc::new(config))
}

/// The peer's end-entity certificate (DER), if it presented one.
pub fn peer_cert_der<D>(conn: &rustls::ConnectionCommon<D>) -> Option<CertificateDer<'static>> {
    conn.peer_certificates().and_then(|c| c.first()).cloned()
}

/// Mumble hash (lowercase hex SHA-1 of the DER) of the peer's certificate.
pub fn peer_cert_hash<D>(conn: &rustls::ConnectionCommon<D>) -> Option<String> {
    peer_cert_der(conn).map(|c| cert_hash(&c))
}

/// Converts a host string (DNS name or IP literal, IPv6 with or without
/// brackets) into a rustls [`ServerName`].
pub fn server_name(host: &str) -> Result<ServerName<'static>> {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return Ok(ServerName::IpAddress(ip.into()));
    }
    ServerName::try_from(trimmed.to_owned()).map_err(|_| Error::InvalidServerName(host.to_owned()))
}

/// Server verifier for pinned or accept-any modes. Handshake signatures are
/// always verified, so the server must own the presented certificate's key.
#[derive(Debug)]
struct LenientServerVerifier {
    pin: Option<String>,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for LenientServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let actual = cert_hash(end_entity);
        match &self.pin {
            Some(pin) if *pin != actual => {
                tracing::error!(server = ?server_name, expected = %pin, actual = %actual, "server certificate does not match pinned SHA-1");
                Err(rustls::Error::InvalidCertificate(
                    CertificateError::ApplicationVerificationFailure,
                ))
            }
            Some(_) => {
                tracing::debug!(hash = %actual, "server certificate matches pin");
                Ok(ServerCertVerified::assertion())
            }
            None => {
                tracing::warn!(server = ?server_name, hash = %actual, "accepting unverified server certificate");
                Ok(ServerCertVerified::assertion())
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// Accepts any client certificate (or none), like Murmur. Possession of the
/// key is still proven through the handshake signature.
#[derive(Debug)]
struct AnyClientCertVerifier {
    algs: WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for AnyClientCertVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_names() {
        assert!(matches!(
            server_name("127.0.0.1").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            server_name("[::1]").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            server_name("mumble.example.org").unwrap(),
            ServerName::DnsName(_)
        ));
        assert!(server_name("bad host!").is_err());
    }

    #[test]
    fn configs_build() {
        let id = Identity::generate("t", &["localhost".into()]).unwrap();
        server_config(&id).unwrap();
        client_config(&id, ServerVerification::AcceptAny).unwrap();
        client_config(&id, ServerVerification::WebPki).unwrap();
        client_config(&id, ServerVerification::Pinned(id.hash())).unwrap();
        assert!(client_config(&id, ServerVerification::Pinned("nope".into())).is_err());
    }
}
