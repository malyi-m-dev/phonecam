//! Automatic Local Root CA & Server TLS certificate generator (rcgen + rustls).

use anyhow::{Context, Result};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::collections::BTreeSet;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use time::{Duration, OffsetDateTime};

fn load_or_create_ca(cert_dir: &Path) -> Result<(Certificate, KeyPair, PathBuf)> {
    let ca_cert_path = cert_dir.join("ca.crt");
    let ca_key_path = cert_dir.join("ca.key");

    if ca_cert_path.exists() && ca_key_path.exists() {
        if let (Ok(cert_pem), Ok(key_pem)) = (
            fs::read_to_string(&ca_cert_path),
            fs::read_to_string(&ca_key_path),
        ) {
            if let Ok(key_pair) = KeyPair::from_pem(&key_pem) {
                if let Ok(params) = CertificateParams::from_ca_cert_pem(&cert_pem) {
                    if let Ok(cert) = params.self_signed(&key_pair) {
                        return Ok((cert, key_pair, ca_cert_path));
                    }
                }
            }
        }
    }

    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "PhoneCam Local CA");
    dn.push(DnType::OrganizationName, "PhoneCam");
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
    ];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(3650);

    let key_pair = KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;

    fs::write(&ca_key_path, key_pair.serialize_pem())?;
    fs::write(&ca_cert_path, cert.pem())?;
    Ok((cert, key_pair, ca_cert_path))
}

fn ensure_server_cert(
    cert_dir: &Path,
    ca_cert: &Certificate,
    ca_key: &KeyPair,
    ips: &[String],
) -> Result<(PathBuf, PathBuf)> {
    let server_cert_path = cert_dir.join("server.crt");
    let server_key_path = cert_dir.join("server.key");
    let san_meta_path = cert_dir.join("san.json");

    let mut sorted_ips: BTreeSet<String> = ips.iter().cloned().collect();
    sorted_ips.insert("127.0.0.1".to_string());
    let ips_vec: Vec<String> = sorted_ips.into_iter().collect();

    if server_cert_path.exists() && server_key_path.exists() && san_meta_path.exists() {
        if let Ok(raw) = fs::read_to_string(&san_meta_path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                let saved: Vec<String> = val
                    .get("ips")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                if saved == ips_vec {
                    return Ok((server_cert_path, server_key_path));
                }
            }
        }
    }

    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    let cn = ips.first().map(|s| s.as_str()).unwrap_or("localhost");
    dn.push(DnType::CommonName, cn);
    dn.push(DnType::OrganizationName, "PhoneCam");
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

    let mut sans = vec![SanType::DnsName("localhost".try_into()?)];
    for ip_str in &ips_vec {
        if let Ok(ip) = ip_str.parse::<IpAddr>() {
            sans.push(SanType::IpAddress(ip));
        }
    }
    params.subject_alt_names = sans;

    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(730);

    let key_pair = KeyPair::generate()?;
    let cert = params.signed_by(&key_pair, ca_cert, ca_key)?;

    fs::write(&server_key_path, key_pair.serialize_pem())?;
    fs::write(&server_cert_path, cert.pem())?;
    fs::write(
        &san_meta_path,
        serde_json::to_string_pretty(&serde_json::json!({ "ips": ips_vec }))?,
    )?;

    Ok((server_cert_path, server_key_path))
}

pub fn ensure_tls_config(cert_dir: &Path, ips: &[String]) -> Result<(Arc<rustls::ServerConfig>, PathBuf)> {
    fs::create_dir_all(cert_dir)?;
    let (ca_cert, ca_key, ca_cert_path) = load_or_create_ca(cert_dir)?;
    let (server_cert_path, server_key_path) = ensure_server_cert(cert_dir, &ca_cert, &ca_key, ips)?;

    let cert_bytes = fs::read(&server_cert_path).context("read server.crt")?;
    let key_bytes = fs::read(&server_key_path).context("read server.key")?;

    let mut cert_reader = std::io::Cursor::new(cert_bytes);
    let certs: Vec<CertificateDer<'static>> =
        rustls_pemfile::certs(&mut cert_reader).collect::<std::result::Result<_, _>>()?;

    let mut key_reader = std::io::Cursor::new(key_bytes);
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut key_reader)?
        .context("No private key found in server.key")?;

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;

    Ok((Arc::new(config), ca_cert_path))
}
