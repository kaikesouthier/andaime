//! A worker's side: its key, its certificate, and the TLS it dials the controller with.
//!
//! A renewed certificate is kept beside the current pair (`worker.next.key`,
//! `worker.next.pem`) until the controller has accepted it, then replaces it. Each file is
//! written atomically and the steps are ordered so that a crash at any point leaves a pair the
//! controller accepts: the current pair until the renewed one is whole, the renewed one after.

use crate::files::{read_text, remove_private, write_private};
use crate::verify::PinnedCaVerifier;
use crate::{PkiError, cert_der_from_pem, cert_key_id, fingerprint, key_der_from_pem, key_pem_id, provider};
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
use rustls::ClientConfig;
use rustls::pki_types::UnixTime;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use time::OffsetDateTime;

/// A worker's own key and certificate, kept in its data directory. The key never leaves it.
#[derive(Clone)]
pub struct WorkerIdentity {
    pub worker_id: String,
    pub key_pem: String,
    pub cert_pem: String,
    pub ca_pem: String,
}

/// Never prints the private key.
impl std::fmt::Debug for WorkerIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerIdentity").field("worker_id", &self.worker_id).finish_non_exhaustive()
    }
}

/// The paths of a worker's identity files in its data directory.
#[derive(Clone, Debug)]
pub struct WorkerFiles {
    pub key: PathBuf,
    pub cert: PathBuf,
    pub ca: PathBuf,
    pub id: PathBuf,
    /// A renewed key and certificate the controller has not accepted yet.
    pub next_key: PathBuf,
    pub next_cert: PathBuf,
}

impl WorkerFiles {
    #[must_use]
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            key: dir.join("worker.key"),
            cert: dir.join("worker.pem"),
            ca: dir.join("ca.pem"),
            id: dir.join("worker.id"),
            next_key: dir.join("worker.next.key"),
            next_cert: dir.join("worker.next.pem"),
        }
    }

    fn all_exist(&self) -> bool {
        [&self.key, &self.cert, &self.ca, &self.id].iter().all(|p| p.exists())
    }

    /// Removes the renewed pair, the certificate first, so a crash between leaves only a key,
    /// which [`WorkerIdentity::load_next`] ignores.
    fn remove_next(&self) -> Result<(), PkiError> {
        remove_private(&self.next_cert)?;
        remove_private(&self.next_key)
    }
}

impl WorkerIdentity {
    /// The identity saved in `dir`, or `None` if the worker has not finished enrolling. A
    /// partial set of files (a crash while saving) also counts as not enrolled, so the worker
    /// enrolls again with a new key.
    ///
    /// # Errors
    /// The files exist but cannot be read.
    pub fn load(dir: &Path) -> Result<Option<Self>, PkiError> {
        let f = WorkerFiles::in_dir(dir);
        if !f.all_exist() {
            return Ok(None);
        }
        Ok(Some(Self {
            worker_id: read_text(&f.id)?.trim().to_owned(),
            key_pem: read_text(&f.key)?,
            cert_pem: read_text(&f.cert)?,
            ca_pem: read_text(&f.ca)?,
        }))
    }

    /// Saves the identity, owner-only. The id file goes last, so [`load`](Self::load) never
    /// sees a half-saved identity as complete. A renewed pair left from an earlier identity is
    /// removed first: it belongs to another enrollment.
    ///
    /// # Errors
    /// A file cannot be written.
    pub fn save(&self, dir: &Path) -> Result<(), PkiError> {
        let f = WorkerFiles::in_dir(dir);
        f.remove_next()?;
        write_private(&f.key, self.key_pem.as_bytes())?;
        write_private(&f.cert, self.cert_pem.as_bytes())?;
        write_private(&f.ca, self.ca_pem.as_bytes())?;
        write_private(&f.id, self.worker_id.as_bytes())
    }

    /// The renewed identity in `dir` that the controller has not accepted yet, if a whole one
    /// is there: both files, the key matching the certificate, the certificate naming this
    /// worker. Anything less (a crash while saving it, or leftovers) is removed.
    ///
    /// # Errors
    /// The files exist but cannot be read or removed.
    pub fn load_next(dir: &Path) -> Result<Option<Self>, PkiError> {
        let f = WorkerFiles::in_dir(dir);
        if ![&f.next_key, &f.next_cert, &f.ca, &f.id].iter().all(|p| p.exists()) {
            f.remove_next()?;
            return Ok(None);
        }
        let next = Self {
            worker_id: read_text(&f.id)?.trim().to_owned(),
            key_pem: read_text(&f.next_key)?,
            cert_pem: read_text(&f.next_cert)?,
            ca_pem: read_text(&f.ca)?,
        };
        if let Err(e) = next.check_pair() {
            tracing::warn!(error = %e, "removed a renewed certificate that does not fit this worker");
            f.remove_next()?;
            return Ok(None);
        }
        Ok(Some(next))
    }

    /// Saves this renewed identity beside the current one, owner-only: the key, then the
    /// certificate, each replaced atomically. Until both are written, [`load_next`] finds
    /// nothing and the current pair stays in use.
    ///
    /// [`load_next`]: Self::load_next
    ///
    /// # Errors
    /// A file cannot be written.
    pub fn save_next(&self, dir: &Path) -> Result<(), PkiError> {
        let f = WorkerFiles::in_dir(dir);
        write_private(&f.next_key, self.key_pem.as_bytes())?;
        write_private(&f.next_cert, self.cert_pem.as_bytes())
    }

    /// Makes this renewed identity, which the controller has accepted, the current one: its key
    /// and certificate replace the old pair, then the renewed files go. A crash part way leaves
    /// the renewed pair whole, so [`load_next`](Self::load_next) finds it again and this runs
    /// again.
    ///
    /// # Errors
    /// A file cannot be written or removed.
    pub fn make_current(&self, dir: &Path) -> Result<(), PkiError> {
        let f = WorkerFiles::in_dir(dir);
        write_private(&f.key, self.key_pem.as_bytes())?;
        write_private(&f.cert, self.cert_pem.as_bytes())?;
        f.remove_next()
    }

    /// Removes a renewed pair, as when the controller refused it.
    ///
    /// # Errors
    /// A file cannot be removed.
    pub fn discard_next(dir: &Path) -> Result<(), PkiError> {
        WorkerFiles::in_dir(dir).remove_next()
    }

    /// The identity a renewal answered with: `cert_pem` for `key_pem`, the new key this worker
    /// made for its request. Checked before anything is saved: the certificate is for that key
    /// and this worker's id, verifies as a client certificate under this identity's CA now, and
    /// is not the current one.
    ///
    /// # Errors
    /// [`PkiError::BadCert`] saying what does not fit.
    pub fn renewed(&self, key_pem: String, cert_pem: String) -> Result<Self, PkiError> {
        let next = Self { worker_id: self.worker_id.clone(), key_pem, cert_pem, ca_pem: self.ca_pem.clone() };
        next.check_pair()?;
        let leaf = cert_der_from_pem(&next.cert_pem)?;
        if fingerprint(leaf.as_ref()) == fingerprint(cert_der_from_pem(&self.cert_pem)?.as_ref()) {
            return Err(PkiError::BadCert("it is the current certificate".into()));
        }
        // Checked now, or at its start if this machine's clock lags the controller's: the
        // controller judges the time at each connection, with its own clock.
        let start = u64::try_from(crate::ca::not_before_secs(leaf.as_ref())?).unwrap_or(0);
        let at = UnixTime::since_unix_epoch(std::time::Duration::from_secs(start.max(UnixTime::now().as_secs())));
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der_from_pem(&self.ca_pem)?)?;
        rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider())
            .build()
            .map_err(|e| PkiError::Verifier(e.to_string()))?
            .verify_client_cert(&leaf, &[], at)
            .map_err(|e| PkiError::BadCert(format!("it does not verify under this worker's CA: {e}")))?;
        Ok(next)
    }

    /// Whether the certificate has ended or ends within [`crate::RENEW_BEFORE_DAYS`], or cannot
    /// be read: time to renew it.
    #[must_use]
    pub fn renewal_due(&self) -> bool {
        crate::needs_renewal(&self.cert_pem, OffsetDateTime::now_utc())
    }

    /// The key matches the certificate, and the certificate names this worker.
    fn check_pair(&self) -> Result<(), PkiError> {
        if key_pem_id(&self.key_pem)? != cert_key_id(cert_der_from_pem(&self.cert_pem)?.as_ref())? {
            return Err(PkiError::BadCert("it is not for this key".into()));
        }
        let name = crate::cert_common_name(&self.cert_pem)?;
        if name != self.worker_id {
            return Err(PkiError::BadCert(format!("it names {name}, not {}", self.worker_id)));
        }
        Ok(())
    }

    /// The fingerprint of the CA this identity trusts.
    ///
    /// # Errors
    /// The stored CA is not a PEM certificate.
    pub fn ca_fingerprint(&self) -> Result<String, PkiError> {
        Ok(fingerprint(cert_der_from_pem(&self.ca_pem)?.as_ref()))
    }

    /// TLS for dialing the controller with this identity (mutual TLS).
    ///
    /// # Errors
    /// The stored certificate, CA or key is invalid.
    pub fn client_config(&self) -> Result<Arc<ClientConfig>, PkiError> {
        let ca = cert_der_from_pem(&self.ca_pem)?;
        let verifier = PinnedCaVerifier::new(&fingerprint(ca.as_ref()), Some(ca));
        let chain = vec![cert_der_from_pem(&self.cert_pem)?];
        let mut cfg = ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_auth_cert(chain, key_der_from_pem(&self.key_pem)?)?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }
}

/// A new key pair and a certificate signing request for it. Returns the key PEM and the CSR PEM.
///
/// # Errors
/// Key generation or signing failed.
pub fn worker_csr(name: &str) -> Result<(String, String), PkiError> {
    let key = KeyPair::generate()?;
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, name);
    params.distinguished_name = dn;
    let csr = params.serialize_request(&key)?;
    Ok((key.serialize_pem(), csr.pem()?))
}

/// TLS for enrolling: no client certificate, the controller trusted through the token's pin.
///
/// # Errors
/// rustls refused the configuration.
pub fn enroll_client_config(ca_fingerprint: &str) -> Result<Arc<ClientConfig>, PkiError> {
    let verifier = PinnedCaVerifier::new(ca_fingerprint, None);
    let mut cfg = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Ca;
    use rustls::RootCertStore;
    use std::fs;

    fn identity(ca: &Ca) -> WorkerIdentity {
        let (key_pem, csr_pem) = worker_csr("w-test").unwrap();
        let cert_pem = ca.sign_worker_csr(&csr_pem, "w-01").unwrap();
        WorkerIdentity { worker_id: "w-01".into(), key_pem, cert_pem, ca_pem: ca.cert_pem().to_owned() }
    }

    #[test]
    fn a_signed_csr_verifies_as_a_client_certificate() {
        crate::install_default_provider();
        let ca = Ca::generate().unwrap();
        let id = identity(&ca);
        assert_eq!(id.ca_fingerprint().unwrap(), ca.fingerprint());
        id.client_config().unwrap();
        enroll_client_config(&ca.fingerprint()).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(ca.cert_der().clone()).unwrap();
        let v =
            rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider()).build().unwrap();
        v.verify_client_cert(&cert_der_from_pem(&id.cert_pem).unwrap(), &[], UnixTime::now()).unwrap();
    }

    #[test]
    fn an_identity_saves_loads_and_hides_its_key() {
        let dir = tempfile::tempdir().unwrap();
        assert!(WorkerIdentity::load(dir.path()).unwrap().is_none());
        let id = identity(&Ca::generate().unwrap());
        id.save(dir.path()).unwrap();
        let back = WorkerIdentity::load(dir.path()).unwrap().unwrap();
        assert_eq!((back.worker_id.as_str(), back.key_pem.as_str()), ("w-01", id.key_pem.as_str()));
        assert!(!format!("{back:?}").contains("PRIVATE"));
    }

    #[test]
    fn a_half_saved_identity_counts_as_not_enrolled() {
        let dir = tempfile::tempdir().unwrap();
        identity(&Ca::generate().unwrap()).save(dir.path()).unwrap();
        fs::remove_file(WorkerFiles::in_dir(dir.path()).id).unwrap();
        assert!(WorkerIdentity::load(dir.path()).unwrap().is_none());
    }

    /// What a controller answers to a renewal of `current`: a certificate for a new key.
    fn renewal(ca: &Ca, current: &WorkerIdentity) -> WorkerIdentity {
        let (key_pem, csr_pem) = worker_csr("w-test").unwrap();
        let cert_pem = ca.sign_worker_csr(&csr_pem, &current.worker_id).unwrap();
        current.renewed(key_pem, cert_pem).unwrap()
    }

    fn pair(id: &WorkerIdentity) -> (String, String) {
        (id.key_pem.clone(), id.cert_pem.clone())
    }

    /// The pair a restarted worker dials with: a whole renewed one first, else the current one.
    fn in_use(dir: &Path) -> (String, String) {
        let current = WorkerIdentity::load(dir).unwrap().unwrap();
        WorkerIdentity::load_next(dir).unwrap().map_or_else(|| pair(&current), |next| pair(&next))
    }

    #[test]
    fn a_renewed_certificate_is_checked_before_it_is_kept() {
        crate::install_default_provider();
        let ca = Ca::generate().unwrap();
        let current = identity(&ca);
        let next = renewal(&ca, &current);
        assert_ne!(next.key_pem, current.key_pem);
        assert_eq!(next.worker_id, "w-01");

        let (key, csr) = worker_csr("w-test").unwrap();
        let cert = ca.sign_worker_csr(&csr, "w-01").unwrap();
        let refused = |key: &str, cert: String| current.renewed(key.to_owned(), cert).unwrap_err().to_string();
        let (other_key, _) = worker_csr("w-test").unwrap();
        assert!(refused(&other_key, cert.clone()).contains("not for this key"));
        assert!(refused(&key, ca.sign_worker_csr(&csr, "w-02").unwrap()).contains("names w-02, not w-01"));
        let stranger = Ca::generate().unwrap().sign_worker_csr(&csr, "w-01").unwrap();
        assert!(refused(&key, stranger).contains("does not verify"));
        assert!(refused(&current.key_pem, current.cert_pem.clone()).contains("the current certificate"));
        current.renewed(key, cert).unwrap();

        // From a controller whose clock is two hours ahead: still taken.
        let (key, csr) = worker_csr("w-test").unwrap();
        let ahead = ca_signed_at(&ca, &csr, "w-01", time::Duration::hours(2));
        current.renewed(key, ahead).unwrap();
    }

    /// A worker certificate as a controller whose clock is `skew` ahead of this one signs it.
    fn ca_signed_at(ca: &Ca, csr_pem: &str, worker_id: &str, skew: time::Duration) -> String {
        let mut csr = rcgen::CertificateSigningRequestParams::from_pem(csr_pem).unwrap();
        let mut p = rcgen::CertificateParams::default();
        p.distinguished_name.push(rcgen::DnType::CommonName, worker_id);
        p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
        let now = OffsetDateTime::now_utc() + skew;
        p.not_before = now - time::Duration::hours(1);
        p.not_after = now + time::Duration::days(365);
        csr.params = p;
        csr.signed_by(&ca.issuer().unwrap()).unwrap().pem()
    }

    #[test]
    fn a_crash_at_any_step_of_a_renewal_leaves_a_pair_that_works() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let f = WorkerFiles::in_dir(d);
        let ca = Ca::generate().unwrap();
        let current = identity(&ca);
        current.save(d).unwrap();
        let next = renewal(&ca, &current);
        assert_eq!(in_use(d), pair(&current));

        // A crash after the renewed key, with its certificate still in a temporary file: the
        // current pair stays in use, and the lone key goes.
        write_private(&f.next_key, next.key_pem.as_bytes()).unwrap();
        fs::write(d.join("worker.next.pem.tmp"), "-----BEGIN CERTIFICATE-----\nMIIB").unwrap();
        assert_eq!(in_use(d), pair(&current));
        assert!(!f.next_key.exists());

        // Saved whole: the renewed pair is tried first, and the current one is still there.
        next.save_next(d).unwrap();
        assert_eq!(in_use(d), pair(&next));
        assert_eq!(pair(&WorkerIdentity::load(d).unwrap().unwrap()), pair(&current));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&f.next_key).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // Accepted, and a crash while it replaces the current pair: after the key, the files of
        // the current pair do not match, but the renewed pair is still whole and used.
        write_private(&f.key, next.key_pem.as_bytes()).unwrap();
        assert_eq!(in_use(d), pair(&next));
        write_private(&f.cert, next.cert_pem.as_bytes()).unwrap();
        assert_eq!(in_use(d), pair(&next));
        // A crash after removing the renewed certificate but not its key.
        fs::remove_file(&f.next_cert).unwrap();
        assert_eq!(in_use(d), pair(&next));
        assert!(!f.next_key.exists());

        // Done in one go: one pair, the renewed one.
        let again = renewal(&ca, &next);
        again.save_next(d).unwrap();
        again.make_current(d).unwrap();
        assert!(!f.next_key.exists() && !f.next_cert.exists());
        assert_eq!(in_use(d), pair(&again));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&f.key).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_renewed_pair_that_does_not_fit_or_was_refused_goes() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let f = WorkerFiles::in_dir(d);
        let ca = Ca::generate().unwrap();
        let current = identity(&ca);
        current.save(d).unwrap();

        // A key and a certificate that do not belong together.
        let next = renewal(&ca, &current);
        WorkerIdentity { key_pem: current.key_pem.clone(), ..next.clone() }.save_next(d).unwrap();
        assert!(WorkerIdentity::load_next(d).unwrap().is_none());
        assert!(!f.next_key.exists() && !f.next_cert.exists());

        // One the controller refused.
        next.save_next(d).unwrap();
        WorkerIdentity::discard_next(d).unwrap();
        assert_eq!(in_use(d), pair(&current));

        // Left from an earlier enrollment: a new enrollment removes it.
        next.save_next(d).unwrap();
        identity(&ca).save(d).unwrap();
        assert!(!f.next_key.exists() && !f.next_cert.exists());
    }

    #[test]
    fn a_certificate_is_due_for_renewal_only_near_its_end() {
        let ca = Ca::generate().unwrap();
        assert!(!identity(&ca).renewal_due());
        assert!(WorkerIdentity { cert_pem: "not a certificate".into(), ..identity(&ca) }.renewal_due());
    }
}
