//! How a worker decides to trust the controller, and the controller a service with a certificate of
//! its own.

use crate::{CONTROLLER_NAME, fingerprint, provider};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, DnsName, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::sync::Arc;

/// The server name workers verify (see [`CONTROLLER_NAME`]).
///
/// # Errors
/// Never in practice: [`CONTROLLER_NAME`] is a valid DNS name, which a test checks.
pub fn controller_server_name() -> Result<ServerName<'static>, rustls::Error> {
    DnsName::try_from_str(CONTROLLER_NAME)
        .map(|name| ServerName::DnsName(name.to_owned()))
        .map_err(|_| rustls::Error::General(format!("{CONTROLLER_NAME} is not a valid DNS name")))
}

/// Trusts a server whose chain verifies under the normal WebPKI rules (validity, server-auth
/// usage, the name [`CONTROLLER_NAME`]) against a CA with a pinned SHA-256 fingerprint.
///
/// With a known CA certificate, that one is used. Without one, as when enrolling, the CA is
/// taken from the chain the server presents, but only if its fingerprint matches the pin.
#[derive(Debug)]
pub struct PinnedCaVerifier {
    fingerprint: String,
    ca: Option<CertificateDer<'static>>,
    provider: Arc<CryptoProvider>,
}

impl PinnedCaVerifier {
    #[must_use]
    pub fn new(fingerprint: &str, ca: Option<CertificateDer<'static>>) -> Self {
        Self { fingerprint: fingerprint.to_ascii_lowercase(), ca, provider: provider() }
    }

    fn pinned_ca(&self, intermediates: &[CertificateDer<'_>]) -> Result<CertificateDer<'static>, rustls::Error> {
        match &self.ca {
            Some(ca) if fingerprint(ca.as_ref()) == self.fingerprint => Ok(ca.clone()),
            Some(_) => Err(rustls::Error::General("the stored controller CA does not match its pin".into())),
            None => intermediates
                .iter()
                .find(|c| fingerprint(c.as_ref()) == self.fingerprint)
                .map(|c| c.clone().into_owned())
                .ok_or_else(|| {
                    rustls::Error::General(
                        "the controller's certificate authority does not match the enrollment token's fingerprint"
                            .into(),
                    )
                }),
        }
    }
}

impl ServerCertVerifier for PinnedCaVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let mut roots = RootCertStore::empty();
        roots.add(self.pinned_ca(intermediates)?)?;
        let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), self.provider.clone())
            .build()
            .map_err(|e| rustls::Error::General(format!("verifier: {e}")))?;
        // Whatever address the worker dialed, the certificate must name the controller.
        inner.verify_server_cert(end_entity, &[], &controller_server_name()?, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Trusts exactly one certificate, by its SHA-256 fingerprint: that of a server whose certificate
/// no known authority signed. Its name and dates do not count, but the server must prove in the
/// handshake that it holds the certificate's key.
#[derive(Debug)]
pub struct PinnedCertVerifier {
    fingerprint: String,
    provider: Arc<CryptoProvider>,
}

impl PinnedCertVerifier {
    #[must_use]
    pub fn new(fingerprint: &str) -> Self {
        Self { fingerprint: fingerprint.to_ascii_lowercase(), provider: provider() }
    }

    /// A client that trusts this one certificate and shows none of its own.
    ///
    /// # Errors
    /// Never in practice: the provider supports the default TLS versions.
    pub fn client_config(self) -> Result<ClientConfig, rustls::Error> {
        let provider = Arc::clone(&self.provider);
        Ok(ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(self))
            .with_no_client_auth())
    }
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let shown = fingerprint(end_entity.as_ref());
        if shown == self.fingerprint {
            return Ok(ServerCertVerified::assertion());
        }
        Err(rustls::Error::General(format!("its certificate is {shown}, not the pinned {}", self.fingerprint)))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ca, cert_der_from_pem, worker_csr};

    fn verify(v: &PinnedCaVerifier, leaf: &CertificateDer<'_>, chain: &[CertificateDer<'_>]) -> bool {
        v.verify_server_cert(leaf, chain, &controller_server_name().unwrap(), &[], UnixTime::now()).is_ok()
    }

    #[test]
    fn the_controller_name_is_a_valid_server_name() {
        assert!(controller_server_name().is_ok());
    }

    #[test]
    fn the_pinned_ca_is_accepted_and_another_refused() {
        let ca = Ca::generate().unwrap();
        let other = Ca::generate().unwrap();
        let (cert_pem, _) = ca.server_cert(&["10.0.0.1".into()]).unwrap();
        let leaf = cert_der_from_pem(&cert_pem).unwrap();
        let chain = [ca.cert_der().clone()];
        assert!(verify(&PinnedCaVerifier::new(&ca.fingerprint(), None), &leaf, &chain));
        assert!(verify(&PinnedCaVerifier::new(&ca.fingerprint().to_uppercase(), None), &leaf, &chain));
        assert!(!verify(&PinnedCaVerifier::new(&other.fingerprint(), None), &leaf, &chain));
        assert!(verify(&PinnedCaVerifier::new(&ca.fingerprint(), Some(ca.cert_der().clone())), &leaf, &[]));
        // A stored CA that does not match the pin is refused outright.
        let mismatched = PinnedCaVerifier::new(&ca.fingerprint(), Some(other.cert_der().clone()));
        assert!(!verify(&mismatched, &leaf, &chain));
    }

    #[test]
    fn a_leaf_signed_by_another_ca_fails_even_beside_the_pinned_one() {
        let ca = Ca::generate().unwrap();
        let other = Ca::generate().unwrap();
        let (evil_pem, _) = other.server_cert(&[]).unwrap();
        let evil = cert_der_from_pem(&evil_pem).unwrap();
        assert!(!verify(&PinnedCaVerifier::new(&ca.fingerprint(), None), &evil, &[ca.cert_der().clone()]));
    }

    #[test]
    fn a_worker_cert_cannot_pose_as_the_controller() {
        let ca = Ca::generate().unwrap();
        let (_, csr) = worker_csr(CONTROLLER_NAME).unwrap();
        let worker_pem = ca.sign_worker_csr(&csr, CONTROLLER_NAME).unwrap();
        let leaf = cert_der_from_pem(&worker_pem).unwrap();
        let v = PinnedCaVerifier::new(&ca.fingerprint(), None);
        assert!(!verify(&v, &leaf, &[ca.cert_der().clone()]), "a client-auth certificate must not verify as a server");
    }

    #[test]
    fn one_certificate_is_pinned_whatever_its_name() {
        let ca = Ca::generate().unwrap();
        let cert = |ip: &str| cert_der_from_pem(&ca.server_cert(&[ip.into()]).unwrap().0).unwrap();
        let (pinned, other) = (cert("203.0.113.7"), cert("203.0.113.7"));
        let v = PinnedCertVerifier::new(&fingerprint(pinned.as_ref()).to_uppercase());
        let check = |cert: &CertificateDer<'_>| {
            v.verify_server_cert(cert, &[], &ServerName::try_from("203.0.113.9").unwrap(), &[], UnixTime::now())
        };
        assert!(check(&pinned).is_ok());
        assert!(check(&other).unwrap_err().to_string().contains("not the pinned"));
        assert!(PinnedCertVerifier::new("ab").client_config().is_ok());
    }
}
