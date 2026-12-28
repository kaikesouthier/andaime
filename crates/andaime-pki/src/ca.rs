//! The controller's certificate authority and its server identity.

use crate::files::{read_text, write_private};
use crate::{CONTROLLER_NAME, PkiError, WORKER_CERT_DAYS, cert_der_from_pem, fingerprint, key_der_from_pem, provider};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType, SerialNumber,
};
use rustls::pki_types::{CertificateDer, DnsName};
use rustls::{RootCertStore, ServerConfig};
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use time::{Duration, OffsetDateTime};

const CA_YEARS: i64 = 20;
const SERVER_CERT_DAYS: i64 = 730;
/// A certificate is renewed once it is this close to its end.
pub const RENEW_BEFORE_DAYS: i64 = 30;

/// When the certificate in `pem` stops being valid.
///
/// # Errors
/// The text is not a certificate.
pub fn not_after(pem: &str) -> Result<OffsetDateTime, PkiError> {
    let der = cert_der_from_pem(pem)?;
    let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref())
        .map_err(|e| PkiError::BadCert(format!("not a certificate: {e}")))?;
    OffsetDateTime::from_unix_timestamp(cert.validity().not_after.timestamp())
        .map_err(|e| PkiError::BadCert(format!("its end is out of range: {e}")))
}

/// When the certificate in `der` starts being valid, in seconds since the Unix epoch.
pub(crate) fn not_before_secs(der: &[u8]) -> Result<i64, PkiError> {
    let (_, cert) =
        x509_parser::parse_x509_certificate(der).map_err(|e| PkiError::BadCert(format!("not a certificate: {e}")))?;
    Ok(cert.validity().not_before.timestamp())
}

/// The common name of the certificate in `pem`: a worker certificate's worker id.
///
/// # Errors
/// The text is not a certificate, or its subject has no readable common name.
pub fn cert_common_name(pem: &str) -> Result<String, PkiError> {
    let der = cert_der_from_pem(pem)?;
    let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref())
        .map_err(|e| PkiError::BadCert(format!("not a certificate: {e}")))?;
    cert.subject()
        .iter_common_name()
        .next()
        .and_then(|cn| cn.as_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| PkiError::BadCert("it names no common name".into()))
}

/// Whether the certificate in `pem` has ended or ends within [`RENEW_BEFORE_DAYS`] of `now`;
/// a certificate that cannot be read needs renewing too.
#[must_use]
pub fn needs_renewal(pem: &str, now: OffsetDateTime) -> bool {
    !not_after(pem).is_ok_and(|end| end - now >= Duration::days(RENEW_BEFORE_DAYS))
}

/// The controller's certificate authority. Holds the CA's private key: never printed.
pub struct Ca {
    cert_pem: String,
    cert_der: CertificateDer<'static>,
    key: KeyPair,
}

impl std::fmt::Debug for Ca {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ca").field("fingerprint", &self.fingerprint()).finish_non_exhaustive()
    }
}

impl Ca {
    /// Loads `dir/ca.pem` and `dir/ca.key`, or creates both if neither exists.
    ///
    /// # Errors
    /// The files cannot be read or written, or hold no valid CA. If only one of the two exists,
    /// [`PkiError::HalfCa`]: a new CA would silently cut off every enrolled worker.
    pub fn load_or_create(dir: &Path) -> Result<Self, PkiError> {
        let cert_path = dir.join("ca.pem");
        let key_path = dir.join("ca.key");
        match (cert_path.exists(), key_path.exists()) {
            (true, true) => {
                let cert_pem = read_text(&cert_path)?;
                let key = KeyPair::from_pem(&read_text(&key_path)?)?;
                let cert_der = cert_der_from_pem(&cert_pem)?;
                Ok(Self { cert_pem, cert_der, key })
            }
            (false, false) => {
                let ca = Self::generate()?;
                write_private(&key_path, ca.key.serialize_pem().as_bytes())?;
                write_private(&cert_path, ca.cert_pem.as_bytes())?;
                tracing::info!(fingerprint = %ca.fingerprint(), "created the controller CA");
                Ok(ca)
            }
            _ => Err(PkiError::HalfCa { dir: dir.to_owned() }),
        }
    }

    /// A new CA, in memory.
    ///
    /// # Errors
    /// Key generation or signing failed.
    pub fn generate() -> Result<Self, PkiError> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::default();
        params.distinguished_name =
            name(&[(DnType::CommonName, "Andaime controller CA"), (DnType::OrganizationName, "Andaime")]);
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages =
            vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
        set_validity(&mut params, Duration::days(1), Duration::days(365 * CA_YEARS))?;
        let cert = params.self_signed(&key)?;
        Ok(Self { cert_pem: cert.pem(), cert_der: cert.der().clone(), key })
    }

    #[must_use]
    pub fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    #[must_use]
    pub fn cert_der(&self) -> &CertificateDer<'static> {
        &self.cert_der
    }

    /// The pin enrollment tokens carry.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        fingerprint(self.cert_der.as_ref())
    }

    pub(crate) fn issuer(&self) -> Result<Issuer<'static, &KeyPair>, PkiError> {
        Ok(Issuer::from_ca_cert_der(&self.cert_der, &self.key)?)
    }

    /// A server certificate for the controller: [`CONTROLLER_NAME`] plus `names` (DNS names or IP
    /// addresses), valid for two years. Returns the certificate PEM and the key PEM.
    ///
    /// # Errors
    /// [`PkiError::BadName`] for a name that is neither an IP address nor a DNS name, or signing
    /// failed.
    pub fn server_cert(&self, names: &[String]) -> Result<(String, String), PkiError> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::default();
        params.distinguished_name = name(&[(DnType::CommonName, CONTROLLER_NAME)]);
        let mut sans = vec![SanType::DnsName(CONTROLLER_NAME.try_into()?)];
        for n in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty() && *n != CONTROLLER_NAME) {
            sans.push(match n.parse::<IpAddr>() {
                Ok(ip) => SanType::IpAddress(ip),
                Err(_) if DnsName::try_from_str(n).is_ok() => SanType::DnsName(n.to_owned().try_into()?),
                Err(_) => return Err(PkiError::BadName { name: n.to_owned() }),
            });
        }
        params.subject_alt_names = sans;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::KeyEncipherment];
        set_validity(&mut params, Duration::days(1), Duration::days(SERVER_CERT_DAYS))?;
        params.use_authority_key_identifier_extension = true;
        let cert = params.signed_by(&key, &self.issuer()?)?;
        Ok((cert.pem(), key.serialize_pem()))
    }

    /// Signs a worker's certificate signing request, at enrollment and at each renewal. Only the
    /// request's public key is used, whatever else it names: the certificate is for client
    /// authentication only, its common name is `worker_id`, and it is valid for
    /// [`WORKER_CERT_DAYS`]. Returns the certificate PEM.
    ///
    /// # Errors
    /// The request is not a valid, self-signed CSR, or signing failed.
    pub fn sign_worker_csr(&self, csr_pem: &str, worker_id: &str) -> Result<String, PkiError> {
        let mut csr = CertificateSigningRequestParams::from_pem(csr_pem)?;
        let mut params = CertificateParams::default();
        params.distinguished_name =
            name(&[(DnType::CommonName, worker_id), (DnType::OrganizationName, "Andaime workers")]);
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        set_validity(&mut params, Duration::hours(1), Duration::days(WORKER_CERT_DAYS))?;
        params.use_authority_key_identifier_extension = true;
        csr.params = params;
        Ok(csr.signed_by(&self.issuer()?)?.pem())
    }

    /// Loads the controller's server certificate from `dir` (`server.pem`, `server.key`), or
    /// issues one for `names`. A certificate issued for other names, or within
    /// [`RENEW_BEFORE_DAYS`] of its end, is replaced.
    ///
    /// # Errors
    /// The files cannot be read or written, or issuing failed.
    pub fn load_or_issue_server_cert(&self, dir: &Path, names: &[String]) -> Result<ServerIdentity, PkiError> {
        let cert_path = dir.join("server.pem");
        let key_path = dir.join("server.key");
        let names_path = dir.join("server.names");
        let wanted = names.join("\n");
        let current = read_text(&names_path).ok();
        if cert_path.exists() && key_path.exists() && current.as_deref() == Some(wanted.as_str()) {
            let cert_pem = read_text(&cert_path)?;
            if !needs_renewal(&cert_pem, OffsetDateTime::now_utc()) {
                return Ok(ServerIdentity { cert_pem, key_pem: read_text(&key_path)?, ca_pem: self.cert_pem.clone() });
            }
            tracing::info!("the controller's server certificate ends soon: issuing a new one");
        }
        let (cert_pem, key_pem) = self.server_cert(names)?;
        write_private(&key_path, key_pem.as_bytes())?;
        write_private(&cert_path, cert_pem.as_bytes())?;
        write_private(&names_path, wanted.as_bytes())?;
        tracing::info!(names = %wanted.replace('\n', ","), "issued the controller's server certificate");
        Ok(ServerIdentity { cert_pem, key_pem, ca_pem: self.cert_pem.clone() })
    }
}

fn name(parts: &[(DnType, &str)]) -> DistinguishedName {
    let mut dn = DistinguishedName::new();
    for (ty, value) in parts {
        dn.push(ty.clone(), *value);
    }
    dn
}

/// Valid from `back` ago until `ahead` from now, with a random serial number.
fn set_validity(params: &mut CertificateParams, back: Duration, ahead: Duration) -> Result<(), PkiError> {
    let now = OffsetDateTime::now_utc();
    params.not_before = now - back;
    params.not_after = now + ahead;
    let mut serial = crate::random_bytes::<16>()?;
    // Clear the top bit so the serial is a positive integer, as RFC 5280 requires.
    if let Some(first) = serial.first_mut() {
        *first &= 0x7f;
    }
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    Ok(())
}

/// The controller's TLS identity: its leaf certificate and key, and the CA that signed it.
#[derive(Clone)]
pub struct ServerIdentity {
    pub cert_pem: String,
    pub key_pem: String,
    pub ca_pem: String,
}

impl std::fmt::Debug for ServerIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerIdentity").finish_non_exhaustive()
    }
}

impl ServerIdentity {
    fn chain(&self) -> Result<Vec<CertificateDer<'static>>, PkiError> {
        Ok(vec![cert_der_from_pem(&self.cert_pem)?, cert_der_from_pem(&self.ca_pem)?])
    }

    /// TLS for the panel: no client certificates, HTTP/1.1 only, because the panel's live
    /// updates are WebSocket upgrades, which browsers make over HTTP/1.1.
    ///
    /// # Errors
    /// The stored certificate or key is invalid.
    pub fn panel_config(&self) -> Result<Arc<ServerConfig>, PkiError> {
        let mut cfg = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(self.chain()?, key_der_from_pem(&self.key_pem)?)?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }

    /// TLS for the worker listener. A client certificate signed by the CA is verified when
    /// presented; connections without one are let through for enrollment. HTTP/1.1 only.
    ///
    /// # Errors
    /// The stored certificates or key are invalid.
    pub fn worker_listener_config(&self) -> Result<Arc<ServerConfig>, PkiError> {
        let mut roots = RootCertStore::empty();
        roots.add(cert_der_from_pem(&self.ca_pem)?)?;
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider())
            .allow_unauthenticated()
            .build()
            .map_err(|e| PkiError::Verifier(e.to_string()))?;
        let mut cfg = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .with_client_cert_verifier(verifier)
            .with_single_cert(self.chain()?, key_der_from_pem(&self.key_pem)?)?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn the_ca_persists_and_keeps_its_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let a = Ca::load_or_create(dir.path()).unwrap();
        let b = Ca::load_or_create(dir.path()).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.fingerprint().len(), 64);
        assert!(!format!("{a:?}").contains("PRIVATE"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join("ca.key")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn half_a_ca_is_an_error_not_a_new_ca() {
        let dir = tempfile::tempdir().unwrap();
        Ca::load_or_create(dir.path()).unwrap();
        fs::remove_file(dir.path().join("ca.key")).unwrap();
        assert!(matches!(Ca::load_or_create(dir.path()), Err(PkiError::HalfCa { .. })));
    }

    #[test]
    fn the_server_cert_is_reissued_when_names_change() {
        let dir = tempfile::tempdir().unwrap();
        let ca = Ca::generate().unwrap();
        let a = ca.load_or_issue_server_cert(dir.path(), &["127.0.0.1".into()]).unwrap();
        let b = ca.load_or_issue_server_cert(dir.path(), &["127.0.0.1".into()]).unwrap();
        assert_eq!(a.cert_pem, b.cert_pem);
        let c = ca.load_or_issue_server_cert(dir.path(), &["127.0.0.1".into(), "andaime.example".into()]).unwrap();
        assert_ne!(a.cert_pem, c.cert_pem);
        c.panel_config().unwrap();
        c.worker_listener_config().unwrap();
    }

    #[test]
    fn an_invalid_dns_name_is_refused() {
        let ca = Ca::generate().unwrap();
        for bad in ["not a name", "a..b", "-x.example", "x_y.example!"] {
            assert!(matches!(ca.server_cert(&[bad.into()]), Err(PkiError::BadName { .. })), "{bad}");
        }
        ca.server_cert(&["andaime-ctl".into(), "ctl.example.org".into(), "::1".into()]).unwrap();
    }

    #[test]
    fn a_worker_certificate_names_the_id_it_is_signed_for_not_the_one_requested() {
        let ca = Ca::generate().unwrap();
        let (_, csr) = crate::worker_csr("w-02").unwrap();
        let cert = ca.sign_worker_csr(&csr, "w-01").unwrap();
        assert_eq!(cert_common_name(&cert).unwrap(), "w-01");
        let days = (not_after(&cert).unwrap() - OffsetDateTime::now_utc()).whole_days();
        assert!((WORKER_CERT_DAYS - 1..=WORKER_CERT_DAYS).contains(&days), "{days}");
        assert!(cert_common_name("not a certificate").is_err());
    }

    #[test]
    fn a_garbage_csr_is_refused() {
        let ca = Ca::generate().unwrap();
        let pem = "-----BEGIN CERTIFICATE REQUEST-----\nAAAA\n-----END CERTIFICATE REQUEST-----\n";
        assert!(ca.sign_worker_csr(pem, "w").is_err());
    }
}
