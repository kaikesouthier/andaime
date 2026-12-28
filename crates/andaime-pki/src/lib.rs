//! The controller's private certificate authority and the TLS configurations built on it.
//!
//! - The controller creates a CA on first start (`ca.pem`, `ca.key`, owner-only) and a server
//!   certificate signed by it. The server certificate always carries the DNS name
//!   [`CONTROLLER_NAME`], so a worker can verify it whatever address it dials (an IP, a
//!   service name, a tunnel), plus any names the owner configures.
//! - An enrollment token carries the SHA-256 fingerprint of the CA certificate. A worker that has
//!   nothing but the token trusts the controller only if the chain it presents contains a CA with
//!   that fingerprint and the leaf verifies against it ([`PinnedCaVerifier`]).
//! - A worker makes its own key pair and sends a certificate signing request, so the private key
//!   never leaves the worker. The controller signs it with the CA ([`Ca::sign_worker_csr`]). The
//!   certificate's common name is the worker id and its only extended key usage is client
//!   authentication, so a worker certificate can never pose as the controller.
//! - The worker listener asks for a client certificate but also accepts connections without one,
//!   because enrollment has none. The hub refuses everything but enrollment on such connections.
//! - A worker renews its certificate the same way, over its authenticated session: a new key, a
//!   new request, signed for the session's worker id. The renewed pair is saved beside the
//!   current one and replaces it only once the controller has accepted it
//!   ([`WorkerIdentity::save_next`], [`WorkerIdentity::make_current`]).

mod ca;
mod files;
mod verify;
mod worker;

pub use ca::{Ca, RENEW_BEFORE_DAYS, ServerIdentity, cert_common_name, needs_renewal, not_after};
pub use files::{create_private_dir, read_text, write_private};
pub use verify::{PinnedCaVerifier, PinnedCertVerifier, controller_server_name};
pub use worker::{WorkerFiles, WorkerIdentity, enroll_client_config, worker_csr};

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;

/// The DNS name every controller certificate carries and every worker verifies.
pub const CONTROLLER_NAME: &str = "andaime-controller";

/// How long a worker certificate is valid.
pub const WORKER_CERT_DAYS: i64 = 365;

/// Everything that can go wrong with keys, certificates and their files.
#[derive(Debug, thiserror::Error)]
pub enum PkiError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error("certificate: {0}")]
    Cert(#[from] rcgen::Error),
    #[error("tls: {0}")]
    Tls(#[from] rustls::Error),
    #[error("not a PEM {what}")]
    NotPem { what: &'static str },
    #[error("the client certificate verifier could not be built: {0}")]
    Verifier(String),
    #[error("`{name}` is neither an IP address nor a DNS name")]
    BadName { name: String },
    #[error("the system random generator failed")]
    Random,
    #[error("certificate: {0}")]
    BadCert(String),
    #[error("{dir}: only one of ca.pem and ca.key exists; restore the other or remove both to start over")]
    HalfCa { dir: PathBuf },
}

/// The crypto provider every Andaime TLS config uses. It is explicit, so it does not depend on
/// which provider some other crate installed as the process default.
#[must_use]
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Installs [`provider`] as the process default if none is installed yet. Call it once at
/// start-up, so crates that build their own rustls configs (reqwest) agree with Andaime's.
pub fn install_default_provider() {
    // An error means a provider is installed already, which is fine.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// SHA-256 of a DER certificate as lowercase hex: the pin an enrollment token carries.
#[must_use]
pub fn fingerprint(der: &[u8]) -> String {
    hex::encode(Sha256::digest(der))
}

/// The id of a certificate's public key (DER): SHA-256 of the key's bits (the subject public key of
/// its SubjectPublicKeyInfo) as lowercase hex. A key has the same id in a certificate, a signing
/// request ([`csr_key_id`]) and its key file, so it tells whether two of them hold the same key.
///
/// # Errors
/// The bytes are not a certificate.
pub fn cert_key_id(cert_der: &[u8]) -> Result<String, PkiError> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert_der)
        .map_err(|e| PkiError::BadCert(format!("not a certificate: {e}")))?;
    Ok(fingerprint(&cert.public_key().subject_public_key.data))
}

/// The id of the public key in a certificate signing request (see [`cert_key_id`]). The request's
/// own signature is checked first, so the key is one its sender holds.
///
/// # Errors
/// The text is not a valid, self-signed signing request.
pub fn csr_key_id(csr_pem: &str) -> Result<String, PkiError> {
    let csr = rcgen::CertificateSigningRequestParams::from_pem(csr_pem)?;
    Ok(fingerprint(rcgen::PublicKeyData::der_bytes(&csr.public_key)))
}

/// The id of the public key of a private key in PEM (see [`cert_key_id`]).
fn key_pem_id(key_pem: &str) -> Result<String, PkiError> {
    Ok(fingerprint(rcgen::KeyPair::from_pem(key_pem)?.public_key_raw()))
}

/// `N` bytes from the crypto provider's secure random generator.
///
/// # Errors
/// [`PkiError::Random`] if the operating system's generator fails.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], PkiError> {
    let mut bytes = [0u8; N];
    provider().secure_random.fill(&mut bytes).map_err(|_| PkiError::Random)?;
    Ok(bytes)
}

/// The first certificate of a PEM text, as DER.
///
/// # Errors
/// [`PkiError::NotPem`] if the text holds no certificate.
pub fn cert_der_from_pem(pem: &str) -> Result<CertificateDer<'static>, PkiError> {
    CertificateDer::from_pem_slice(pem.as_bytes()).map_err(|_| PkiError::NotPem { what: "certificate" })
}

fn key_der_from_pem(pem: &str) -> Result<PrivateKeyDer<'static>, PkiError> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|_| PkiError::NotPem { what: "private key" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_are_lowercase_sha256_hex() {
        let fp = fingerprint(b"abc");
        assert_eq!(fp, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn random_bytes_differ() {
        assert_ne!(random_bytes::<32>().unwrap(), random_bytes::<32>().unwrap());
    }

    #[test]
    fn a_key_has_one_id_in_its_file_its_request_and_its_certificate() {
        let ca = Ca::generate().unwrap();
        let (key_pem, csr_pem) = worker_csr("w").unwrap();
        let cert = cert_der_from_pem(&ca.sign_worker_csr(&csr_pem, "w-01").unwrap()).unwrap();
        let id = key_pem_id(&key_pem).unwrap();
        assert_eq!(id.len(), 64);
        assert_eq!(csr_key_id(&csr_pem).unwrap(), id);
        assert_eq!(cert_key_id(cert.as_ref()).unwrap(), id);
        let (other, _) = worker_csr("w").unwrap();
        assert_ne!(key_pem_id(&other).unwrap(), id);
        assert!(csr_key_id("not a request").is_err());
        assert!(cert_key_id(b"not a certificate").is_err());
    }

    #[test]
    fn garbage_is_not_pem() {
        assert!(matches!(cert_der_from_pem("hello"), Err(PkiError::NotPem { what: "certificate" })));
        assert!(matches!(key_der_from_pem("hello"), Err(PkiError::NotPem { what: "private key" })));
    }
}
