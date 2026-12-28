//! An audit finding: the controller served an expired server certificate again after
//! a restart, so every worker's TLS check failed. It is now renewed when it has ended or ends
//! within `RENEW_BEFORE_DAYS`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use andaime_pki::{CONTROLLER_NAME, Ca, PinnedCaVerifier, cert_der_from_pem, controller_server_name};
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, Issuer, KeyPair, SanType};
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::UnixTime;
use time::{Duration, OffsetDateTime};

#[test]
fn an_expired_server_certificate_is_renewed_at_start() {
    andaime_pki::install_default_provider();
    let dir = tempfile::tempdir().unwrap();
    let ca = Ca::load_or_create(dir.path()).unwrap();
    let names = vec!["localhost".to_owned(), "127.0.0.1".to_owned()];

    // The certificate a controller issued two years ago: same CA, same names, now expired.
    let ca_key = KeyPair::from_pem(&std::fs::read_to_string(dir.path().join("ca.key")).unwrap()).unwrap();
    let issuer = Issuer::from_ca_cert_pem(ca.cert_pem(), ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let mut p = CertificateParams::default();
    p.distinguished_name.push(DnType::CommonName, CONTROLLER_NAME);
    p.subject_alt_names = vec![
        SanType::DnsName(CONTROLLER_NAME.try_into().unwrap()),
        SanType::DnsName("localhost".try_into().unwrap()),
        SanType::IpAddress("127.0.0.1".parse().unwrap()),
    ];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let now = OffsetDateTime::now_utc();
    p.not_before = now - Duration::days(731);
    p.not_after = now - Duration::days(1);
    let expired = p.signed_by(&key, &issuer).unwrap().pem();
    std::fs::write(dir.path().join("server.pem"), &expired).unwrap();
    std::fs::write(dir.path().join("server.key"), key.serialize_pem()).unwrap();
    std::fs::write(dir.path().join("server.names"), names.join("\n")).unwrap();

    // The controller restarts.
    let identity = ca.load_or_issue_server_cert(dir.path(), &names).unwrap();
    let leaf = cert_der_from_pem(&identity.cert_pem).unwrap();
    let verifier = PinnedCaVerifier::new(&ca.fingerprint(), Some(ca.cert_der().clone()));
    let verdict = verifier.verify_server_cert(&leaf, &[], &controller_server_name().unwrap(), &[], UnixTime::now());
    assert_ne!(identity.cert_pem, expired, "the expired certificate is not served again");
    assert!(verdict.is_ok(), "a worker accepts the new one: {verdict:?}");
    assert!(!andaime_pki::needs_renewal(&identity.cert_pem, OffsetDateTime::now_utc()));
}

#[test]
fn a_certificate_is_renewed_within_thirty_days_of_its_end() {
    andaime_pki::install_default_provider();
    let dir = tempfile::tempdir().unwrap();
    let ca = Ca::load_or_create(dir.path()).unwrap();
    let names = vec!["localhost".to_owned()];
    let fresh = ca.load_or_issue_server_cert(dir.path(), &names).unwrap().cert_pem;
    let end = andaime_pki::not_after(&fresh).unwrap();
    assert!(!andaime_pki::needs_renewal(&fresh, end - Duration::days(31)));
    assert!(andaime_pki::needs_renewal(&fresh, end - Duration::days(29)));
    assert!(andaime_pki::needs_renewal(&fresh, end + Duration::days(1)));
    assert!(andaime_pki::needs_renewal("not a certificate", OffsetDateTime::now_utc()));
    // A restart with a fresh certificate keeps it.
    assert_eq!(ca.load_or_issue_server_cert(dir.path(), &names).unwrap().cert_pem, fresh);
}
