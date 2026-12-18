//! Pure-Rust X.509 v3 Root CA and dynamic SNI leaf certificate generator
//! (reference: `src/mitm/cert/rootCA.js`, `src/mitm/cert/generate.js`).
//!
//! Uses `ring` ECDSA P-256 (`ECDSA_P256_SHA256_ASN1_SIGNING`) and a strict
//! RFC 5280 ASN.1 DER encoder/decoder with zero external `openssl` binary
//! dependency.

use base64::Engine as _;
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use ring::digest::{digest, SHA1_FOR_LEGACY_USE_ONLY};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
use rustls::sign::CertifiedKey;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

pub const ROOT_CA_COMMON_NAME: &str = "9Router MITM Root CA";
pub const ROOT_CA_ORG_NAME: &str = "9Router";
pub const ROOT_CA_COUNTRY_NAME: &str = "US";
pub const ROOT_CA_KEY_FILENAME: &str = "rootCA.key";
pub const ROOT_CA_CERT_FILENAME: &str = "rootCA.crt";
const EXPIRY_THRESHOLD_DAYS: i64 = 30;
const ROOT_CA_VALIDITY_DAYS: i64 = 3650; // ~10 years
const LEAF_CERT_VALIDITY_DAYS: i64 = 365; // 1 year

// DER-encoded OID value bytes (without tag 0x06 or length)
const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02]; // 1.2.840.10045.4.3.2
const OID_ID_EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01]; // 1.2.840.10045.2.1
const OID_PRIME256V1: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]; // 1.2.840.10045.3.1.7

const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03]; // 2.5.4.3
const OID_COUNTRY_NAME: &[u8] = &[0x55, 0x04, 0x06]; // 2.5.4.6
const OID_ORG_NAME: &[u8] = &[0x55, 0x04, 0x0A]; // 2.5.4.10

const OID_EXT_SUBJECT_KEY_ID: &[u8] = &[0x55, 0x1D, 0x0E]; // 2.5.29.14
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1D, 0x0F]; // 2.5.29.15
const OID_EXT_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1D, 0x11]; // 2.5.29.17
const OID_EXT_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x13]; // 2.5.29.19
const OID_EXT_AUTHORITY_KEY_ID: &[u8] = &[0x55, 0x1D, 0x23]; // 2.5.29.35
const OID_EXT_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1D, 0x25]; // 2.5.29.37

const OID_EKU_SERVER_AUTH: &[u8] = &[0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]; // 1.3.6.1.5.5.7.3.1
const OID_EKU_CLIENT_AUTH: &[u8] = &[0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02]; // 1.3.6.1.5.5.7.3.2

/// Errors produced by certificate generation, loading, or DER parsing.
#[derive(Debug, Error)]
pub enum CertError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("cryptographic operation failed: {0}")]
    Crypto(String),
    #[error("invalid PEM or DER certificate: {0}")]
    InvalidFormat(String),
    #[error("root CA not found at {0}")]
    NotFound(PathBuf),
}

/// File paths of the generated Root CA key and certificate.
#[derive(Debug, Clone)]
pub struct RootCaPaths {
    pub key_path: PathBuf,
    pub cert_path: PathBuf,
}

/// Loaded Root CA key pair and certificate material used to sign SNI leaf certs.
pub struct LoadedRootCa {
    pub key_pair: EcdsaKeyPair,
    pub cert_der: Vec<u8>,
    pub cert_pem: String,
    pub subject_der: Vec<u8>,
    pub ski: Vec<u8>,
}

/// Generated leaf certificate artifacts (both `rustls::sign::CertifiedKey` and PEMs).
pub struct GeneratedLeafCert {
    pub certified_key: Arc<CertifiedKey>,
    pub key_pem: String,
    pub cert_pem: String,
    pub cert_der: Vec<u8>,
}

/// Return `<mitm_dir>/rootCA.key` and `<mitm_dir>/rootCA.crt`.
pub fn root_ca_paths(mitm_dir: &Path) -> RootCaPaths {
    RootCaPaths {
        key_path: mitm_dir.join(ROOT_CA_KEY_FILENAME),
        cert_path: mitm_dir.join(ROOT_CA_CERT_FILENAME),
    }
}

/// Check whether the PEM certificate at `cert_path` is unreadable, expired, or
/// expiring within 30 days (reference: `isCertExpired` in `rootCA.js`).
pub fn is_cert_expired(cert_path: &Path) -> bool {
    let Ok(pem) = std::fs::read_to_string(cert_path) else {
        return true;
    };
    let Ok(der) = pem_to_der(&pem) else {
        return true;
    };
    let Ok((_, not_after)) = parse_cert_validity(&der) else {
        return true;
    };
    let threshold = Utc::now() + Duration::days(EXPIRY_THRESHOLD_DAYS);
    not_after < threshold
}

/// Check whether `key_path` is a readable ECDSA P-256 PKCS#8 private key.
fn is_valid_ecdsa_root_key(key_path: &Path) -> bool {
    let Ok(pem) = std::fs::read_to_string(key_path) else {
        return false;
    };
    let Ok(der) = pem_to_der(&pem) else {
        return false;
    };
    let rng = SystemRandom::new();
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &der, &rng).is_ok()
}

/// Generate a self-signed X.509 v3 Root CA under `mitm_dir` if missing, invalid,
/// or expiring within 30 days (reference: `generateRootCA` in `rootCA.js`).
pub fn generate_root_ca(mitm_dir: &Path) -> Result<RootCaPaths, CertError> {
    let paths = root_ca_paths(mitm_dir);
    let exists = paths.key_path.exists() && paths.cert_path.exists();
    if exists && !is_cert_expired(&paths.cert_path) && is_valid_ecdsa_root_key(&paths.key_path) {
        return Ok(paths);
    }

    if exists {
        tracing::info!("Root CA expired, expiring soon, or incompatible key — regenerating");
        let _ = std::fs::remove_file(&paths.key_path);
        let _ = std::fs::remove_file(&paths.cert_path);
    }

    std::fs::create_dir_all(mitm_dir)?;

    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|e| CertError::Crypto(format!("failed to generate Root CA keypair: {e}")))?;
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|e| CertError::Crypto(format!("failed to parse generated Root CA key: {e}")))?;

    let now = Utc::now();
    let not_before = now - Duration::minutes(5);
    let not_after = now + Duration::days(ROOT_CA_VALIDITY_DAYS);
    let serial = random_positive_serial(&rng)?;

    let subject_der = build_root_ca_name();
    let pub_key_bytes = key_pair.public_key().as_ref();
    let spki = build_ec_p256_spki(pub_key_bytes);
    let ski_digest = digest(&SHA1_FOR_LEGACY_USE_ONLY, pub_key_bytes);

    // Extensions:
    // 1. BasicConstraints (critical, CA:TRUE)
    let bc_val = der_sequence(&[&der_boolean(true)]);
    let ext_bc = build_extension(OID_EXT_BASIC_CONSTRAINTS, true, &bc_val);

    // 2. KeyUsage (critical, keyCertSign | cRLSign => 0x06, 1 trailing unused bit)
    let ku_val = der_bit_string(1, &[0x06]);
    let ext_ku = build_extension(OID_EXT_KEY_USAGE, true, &ku_val);

    // 3. SubjectKeyIdentifier (non-critical, SHA-1 of public key bit string)
    let ski_val = der_octet_string(ski_digest.as_ref());
    let ext_ski = build_extension(OID_EXT_SUBJECT_KEY_ID, false, &ski_val);

    let extensions_seq = der_sequence(&[&ext_bc, &ext_ku, &ext_ski]);
    let tbs = build_tbs_certificate(
        &serial,
        &subject_der,
        not_before,
        not_after,
        &subject_der,
        &spki,
        &extensions_seq,
    );

    let cert_der = sign_tbs_certificate(&tbs, &key_pair, &rng)?;

    let key_pem = der_to_pem("PRIVATE KEY", pkcs8.as_ref());
    let cert_pem = der_to_pem("CERTIFICATE", &cert_der);

    write_key_file(&paths.key_path, &key_pem)?;
    std::fs::write(&paths.cert_path, &cert_pem)?;

    tracing::info!(
        cert = %paths.cert_path.display(),
        "Generated native ECDSA P-256 X.509 v3 Root CA"
    );

    Ok(paths)
}

/// Ensure Root CA exists and is valid, then load it into memory.
pub fn ensure_and_load_root_ca(mitm_dir: &Path) -> Result<LoadedRootCa, CertError> {
    generate_root_ca(mitm_dir)?;
    load_root_ca(mitm_dir)
}

/// Load existing Root CA key pair and certificate from `mitm_dir`.
pub fn load_root_ca(mitm_dir: &Path) -> Result<LoadedRootCa, CertError> {
    let paths = root_ca_paths(mitm_dir);
    if !paths.key_path.exists() {
        return Err(CertError::NotFound(paths.key_path));
    }
    if !paths.cert_path.exists() {
        return Err(CertError::NotFound(paths.cert_path));
    }

    let key_pem = std::fs::read_to_string(&paths.key_path)?;
    let cert_pem = std::fs::read_to_string(&paths.cert_path)?;
    let key_der = pem_to_der(&key_pem)?;
    let cert_der = pem_to_der(&cert_pem)?;

    let rng = SystemRandom::new();
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &key_der, &rng)
        .map_err(|e| CertError::Crypto(format!("failed to load Root CA ECDSA PKCS#8 key: {e}")))?;

    let subject_der = extract_cert_subject_der(&cert_der)?;
    let ski = digest(&SHA1_FOR_LEGACY_USE_ONLY, key_pair.public_key().as_ref())
        .as_ref()
        .to_vec();

    Ok(LoadedRootCa {
        key_pair,
        cert_der,
        cert_pem,
        subject_der,
        ski,
    })
}

/// Dynamically generate and sign a leaf X.509 v3 certificate for `domain`
/// using `root_ca`, returning a `rustls::sign::CertifiedKey` carrying the
/// full `[leaf, root_ca]` chain (reference: `generateLeafCert` in `rootCA.js`).
pub fn generate_leaf_cert(
    domain: &str,
    root_ca: &LoadedRootCa,
) -> Result<GeneratedLeafCert, CertError> {
    let clean_domain = domain.trim();
    let effective_domain = if clean_domain.is_empty() {
        "localhost"
    } else {
        clean_domain
    };

    let rng = SystemRandom::new();
    let leaf_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|e| CertError::Crypto(format!("failed to generate leaf keypair: {e}")))?;
    let leaf_key_pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, leaf_pkcs8.as_ref(), &rng)
            .map_err(|e| CertError::Crypto(format!("failed to parse leaf keypair: {e}")))?;

    let now = Utc::now();
    let not_before = now - Duration::minutes(5);
    let not_after = now + Duration::days(LEAF_CERT_VALIDITY_DAYS);
    let serial = random_positive_serial(&rng)?;

    let subject_der = build_cn_only_name(effective_domain);
    let leaf_pub = leaf_key_pair.public_key().as_ref();
    let spki = build_ec_p256_spki(leaf_pub);
    let leaf_ski = digest(&SHA1_FOR_LEGACY_USE_ONLY, leaf_pub);

    // Extensions:
    // 1. BasicConstraints (CA:FALSE -> empty SEQUENCE in DER)
    let bc_val = der_sequence(&[]);
    let ext_bc = build_extension(OID_EXT_BASIC_CONSTRAINTS, true, &bc_val);

    // 2. KeyUsage (critical, digitalSignature => bit 0 = 0x80, 7 trailing unused bits)
    let ku_val = der_bit_string(7, &[0x80]);
    let ext_ku = build_extension(OID_EXT_KEY_USAGE, true, &ku_val);

    // 3. ExtendedKeyUsage (serverAuth + clientAuth)
    let oid_sa = der_oid(OID_EKU_SERVER_AUTH);
    let oid_ca = der_oid(OID_EKU_CLIENT_AUTH);
    let eku_val = der_sequence(&[&oid_sa, &oid_ca]);
    let ext_eku = build_extension(OID_EXT_EXT_KEY_USAGE, false, &eku_val);

    // 4. SubjectAltName (IP address or DNS:domain + DNS:*.domain)
    let san_val = build_san_extension_value(effective_domain);
    let ext_san = build_extension(OID_EXT_SUBJECT_ALT_NAME, false, &san_val);

    // 5. SubjectKeyIdentifier & AuthorityKeyIdentifier (improves OS/WebPKI chain building)
    let ski_val = der_octet_string(leaf_ski.as_ref());
    let ext_ski = build_extension(OID_EXT_SUBJECT_KEY_ID, false, &ski_val);

    let aki_key_id = der_tlv(0x80, &root_ca.ski);
    let aki_val = der_sequence(&[&aki_key_id]);
    let ext_aki = build_extension(OID_EXT_AUTHORITY_KEY_ID, false, &aki_val);

    let extensions_seq = der_sequence(&[&ext_bc, &ext_ku, &ext_eku, &ext_san, &ext_ski, &ext_aki]);

    let tbs = build_tbs_certificate(
        &serial,
        &root_ca.subject_der,
        not_before,
        not_after,
        &subject_der,
        &spki,
        &extensions_seq,
    );

    let cert_der = sign_tbs_certificate(&tbs, &root_ca.key_pair, &rng)?;

    let key_der_enum = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_pkcs8.as_ref().to_vec()));
    let signing_key = rustls::crypto::ring::sign::any_supported_type(&key_der_enum)
        .map_err(|e| CertError::Crypto(format!("failed to create rustls signing key: {e}")))?;

    let chain = vec![
        CertificateDer::from(cert_der.clone()),
        CertificateDer::from(root_ca.cert_der.clone()),
    ];
    let certified_key = Arc::new(CertifiedKey::new(chain, signing_key));

    let key_pem = der_to_pem("PRIVATE KEY", leaf_pkcs8.as_ref());
    let cert_pem = der_to_pem("CERTIFICATE", &cert_der);

    Ok(GeneratedLeafCert {
        certified_key,
        key_pem,
        cert_pem,
        cert_der,
    })
}

/// Write a private key file with restricted permissions on Unix (`0600`).
fn write_key_file(path: &Path, pem: &str) -> Result<(), std::io::Error> {
    std::fs::write(path, pem)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

// ── ASN.1 DER Builder ─────────────────────────────────────────────────────────

fn random_positive_serial(rng: &SystemRandom) -> Result<[u8; 16], CertError> {
    let mut serial = [0u8; 16];
    rng.fill(&mut serial)
        .map_err(|_| CertError::Crypto("system RNG failed for certificate serial".into()))?;
    // Clear MSB so DER INTEGER is positive without needing an extra leading 0x00,
    // and ensure at least one non-zero bit in the leading byte so DER stays minimal.
    serial[0] = (serial[0] & 0x7F) | 0x01;
    Ok(serial)
}

fn der_push_length(len: usize, out: &mut Vec<u8>) {
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xFF) as u8);
    } else if len <= 0xFF_FFFF {
        out.push(0x83);
        out.push((len >> 16) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
    } else {
        out.push(0x84);
        out.push(((len >> 24) & 0xFF) as u8);
        out.push(((len >> 16) & 0xFF) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
    }
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(tag);
    der_push_length(content.len(), &mut out);
    out.extend_from_slice(content);
    out
}

fn der_sequence(items: &[&[u8]]) -> Vec<u8> {
    let total: usize = items.iter().map(|i| i.len()).sum();
    let mut body = Vec::with_capacity(total);
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x30, &body)
}

fn der_set(items: &[&[u8]]) -> Vec<u8> {
    let total: usize = items.iter().map(|i| i.len()).sum();
    let mut body = Vec::with_capacity(total);
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x31, &body)
}

fn der_oid(oid_bytes: &[u8]) -> Vec<u8> {
    der_tlv(0x06, oid_bytes)
}

fn der_boolean(value: bool) -> Vec<u8> {
    der_tlv(0x01, &[if value { 0xFF } else { 0x00 }])
}

fn der_integer_unsigned(raw: &[u8]) -> Vec<u8> {
    let first_nonzero = raw.iter().position(|&b| b != 0);
    let trimmed = match first_nonzero {
        Some(idx) => raw.get(idx..).unwrap_or(&[0]),
        None => &[0u8][..],
    };
    let mut content = Vec::with_capacity(trimmed.len() + 1);
    if trimmed.first().is_some_and(|&b| b >= 0x80) {
        content.push(0x00);
    }
    content.extend_from_slice(trimmed);
    der_tlv(0x02, &content)
}

fn der_octet_string(bytes: &[u8]) -> Vec<u8> {
    der_tlv(0x04, bytes)
}

fn der_utf8_string(s: &str) -> Vec<u8> {
    der_tlv(0x0C, s.as_bytes())
}

fn der_printable_string(s: &str) -> Vec<u8> {
    der_tlv(0x13, s.as_bytes())
}

fn der_bit_string(unused_bits: u8, bytes: &[u8]) -> Vec<u8> {
    let mut content = Vec::with_capacity(bytes.len() + 1);
    content.push(unused_bits);
    content.extend_from_slice(bytes);
    der_tlv(0x03, &content)
}

fn der_explicit(tag_num: u8, inner: &[u8]) -> Vec<u8> {
    der_tlv(0xA0 | tag_num, inner)
}

fn der_time(dt: DateTime<Utc>) -> Vec<u8> {
    let year = dt.year();
    if (1950..=2049).contains(&year) {
        let s = dt.format("%y%m%d%H%M%SZ").to_string();
        der_tlv(0x17, s.as_bytes())
    } else {
        let s = dt.format("%Y%m%d%H%M%SZ").to_string();
        der_tlv(0x18, s.as_bytes())
    }
}

fn build_rdn(oid: &[u8], value_der: &[u8]) -> Vec<u8> {
    let oid_der = der_oid(oid);
    let atv = der_sequence(&[&oid_der, value_der]);
    der_set(&[&atv])
}

fn build_root_ca_name() -> Vec<u8> {
    let cn = build_rdn(OID_COMMON_NAME, &der_utf8_string(ROOT_CA_COMMON_NAME));
    let org = build_rdn(OID_ORG_NAME, &der_utf8_string(ROOT_CA_ORG_NAME));
    let country = build_rdn(
        OID_COUNTRY_NAME,
        &der_printable_string(ROOT_CA_COUNTRY_NAME),
    );
    der_sequence(&[&cn, &org, &country])
}

fn build_cn_only_name(cn_val: &str) -> Vec<u8> {
    let cn = build_rdn(OID_COMMON_NAME, &der_utf8_string(cn_val));
    der_sequence(&[&cn])
}

fn build_ecdsa_sha256_alg_id() -> Vec<u8> {
    // RFC 5758 §3.2: parameters MUST be omitted for ecdsa-with-SHA256
    let oid = der_oid(OID_ECDSA_WITH_SHA256);
    der_sequence(&[&oid])
}

fn build_ec_p256_spki(uncompressed_pub_key: &[u8]) -> Vec<u8> {
    let oid_ec = der_oid(OID_ID_EC_PUBLIC_KEY);
    let oid_curve = der_oid(OID_PRIME256V1);
    let alg_id = der_sequence(&[&oid_ec, &oid_curve]);
    let pub_bits = der_bit_string(0, uncompressed_pub_key);
    der_sequence(&[&alg_id, &pub_bits])
}

fn build_extension(oid: &[u8], critical: bool, value_der: &[u8]) -> Vec<u8> {
    let oid_der = der_oid(oid);
    let val_octet = der_octet_string(value_der);
    if critical {
        let crit = der_boolean(true);
        der_sequence(&[&oid_der, &crit, &val_octet])
    } else {
        der_sequence(&[&oid_der, &val_octet])
    }
}

fn build_san_extension_value(domain: &str) -> Vec<u8> {
    let mut entries: Vec<Vec<u8>> = Vec::new();
    let stripped = domain.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = stripped.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => entries.push(der_tlv(0x87, &v4.octets())),
            IpAddr::V6(v6) => entries.push(der_tlv(0x87, &v6.octets())),
        }
    } else {
        entries.push(der_tlv(0x82, domain.as_bytes()));
        if !domain.starts_with("*.") {
            let wildcard = format!("*.{domain}");
            entries.push(der_tlv(0x82, wildcard.as_bytes()));
        }
        if domain.eq_ignore_ascii_case("localhost") {
            entries.push(der_tlv(0x87, &[127, 0, 0, 1]));
            entries.push(der_tlv(
                0x87,
                &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            ));
        }
    }
    let refs: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
    der_sequence(&refs)
}

fn build_tbs_certificate(
    serial: &[u8],
    issuer_der: &[u8],
    not_before: DateTime<Utc>,
    not_after: DateTime<Utc>,
    subject_der: &[u8],
    spki_der: &[u8],
    extensions_seq_der: &[u8],
) -> Vec<u8> {
    let v3 = der_explicit(0, &der_integer_unsigned(&[2]));
    let serial_der = der_integer_unsigned(serial);
    let sig_alg = build_ecdsa_sha256_alg_id();
    let nb = der_time(not_before);
    let na = der_time(not_after);
    let validity = der_sequence(&[&nb, &na]);
    let exts = der_explicit(3, extensions_seq_der);

    der_sequence(&[
        &v3,
        &serial_der,
        &sig_alg,
        issuer_der,
        &validity,
        subject_der,
        spki_der,
        &exts,
    ])
}

fn sign_tbs_certificate(
    tbs: &[u8],
    issuer_key: &EcdsaKeyPair,
    rng: &SystemRandom,
) -> Result<Vec<u8>, CertError> {
    let sig = issuer_key
        .sign(rng, tbs)
        .map_err(|_| CertError::Crypto("ECDSA signing failed".into()))?;
    let sig_alg = build_ecdsa_sha256_alg_id();
    let sig_bits = der_bit_string(0, sig.as_ref());
    Ok(der_sequence(&[tbs, &sig_alg, &sig_bits]))
}

// ── PEM Helpers ───────────────────────────────────────────────────────────────

pub fn der_to_pem(label: &str, der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = String::with_capacity(b64.len() + label.len() * 2 + 64);
    out.push_str("-----BEGIN ");
    out.push_str(label);
    out.push_str("-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

pub fn pem_to_der(pem: &str) -> Result<Vec<u8>, CertError> {
    let mut b64 = String::with_capacity(pem.len());
    let mut in_block = false;
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("-----BEGIN ") && trimmed.ends_with("-----") {
            in_block = true;
            continue;
        }
        if trimmed.starts_with("-----END ") && trimmed.ends_with("-----") {
            break;
        }
        if in_block {
            b64.push_str(trimmed);
        }
    }
    if b64.is_empty() {
        return Err(CertError::InvalidFormat("no PEM block found".into()));
    }
    base64::engine::general_purpose::STANDARD
        .decode(&b64)
        .map_err(|e| CertError::InvalidFormat(format!("invalid PEM base64: {e}")))
}

// ── Strict ASN.1 DER Reader ───────────────────────────────────────────────────

struct DerTlv<'a> {
    tag: u8,
    content: &'a [u8],
    full: &'a [u8],
    rest: &'a [u8],
}

fn read_der_tlv(input: &[u8]) -> Result<DerTlv<'_>, CertError> {
    let (&tag, after_tag) = input
        .split_first()
        .ok_or_else(|| CertError::InvalidFormat("unexpected EOF reading DER tag".into()))?;
    let (&first_len, after_first_len) = after_tag
        .split_first()
        .ok_or_else(|| CertError::InvalidFormat("unexpected EOF reading DER length".into()))?;

    let (len, header_len) = if first_len < 0x80 {
        (usize::from(first_len), 2usize)
    } else {
        let num_bytes = usize::from(first_len & 0x7F);
        if num_bytes == 0 || num_bytes > 4 {
            return Err(CertError::InvalidFormat(format!(
                "unsupported DER length octet 0x{first_len:02X}"
            )));
        }
        let len_bytes = after_first_len
            .get(..num_bytes)
            .ok_or_else(|| CertError::InvalidFormat("truncated DER length bytes".into()))?;
        let mut len = 0usize;
        for &b in len_bytes {
            len = (len << 8) | usize::from(b);
        }
        (len, 2 + num_bytes)
    };

    let end = header_len
        .checked_add(len)
        .ok_or_else(|| CertError::InvalidFormat("DER length overflow".into()))?;
    let full = input
        .get(..end)
        .ok_or_else(|| CertError::InvalidFormat("truncated DER value".into()))?;
    let content = input
        .get(header_len..end)
        .ok_or_else(|| CertError::InvalidFormat("truncated DER content".into()))?;
    let rest = input.get(end..).unwrap_or(&[]);

    Ok(DerTlv {
        tag,
        content,
        full,
        rest,
    })
}

fn read_expected_tag<'a>(input: &'a [u8], expected: u8) -> Result<DerTlv<'a>, CertError> {
    let tlv = read_der_tlv(input)?;
    if tlv.tag != expected {
        return Err(CertError::InvalidFormat(format!(
            "expected DER tag 0x{expected:02X}, got 0x{:02X}",
            tlv.tag
        )));
    }
    Ok(tlv)
}

/// Walk `Certificate -> TBSCertificate` and return the slice starting at `Validity`.
fn tbs_at_validity(cert_der: &[u8]) -> Result<&[u8], CertError> {
    let outer = read_expected_tag(cert_der, 0x30)?;
    let tbs = read_expected_tag(outer.content, 0x30)?;
    let mut cursor = tbs.content;

    // Optional explicit [0] version
    let first = read_der_tlv(cursor)?;
    if first.tag == 0xA0 {
        cursor = first.rest;
    }

    // serialNumber (INTEGER)
    cursor = read_expected_tag(cursor, 0x02)?.rest;
    // signature (AlgorithmIdentifier SEQUENCE)
    cursor = read_expected_tag(cursor, 0x30)?.rest;
    // issuer (Name SEQUENCE)
    cursor = read_expected_tag(cursor, 0x30)?.rest;
    Ok(cursor)
}

/// Parse `(notBefore, notAfter)` from an X.509 DER certificate.
pub fn parse_cert_validity(cert_der: &[u8]) -> Result<(DateTime<Utc>, DateTime<Utc>), CertError> {
    let cursor = tbs_at_validity(cert_der)?;
    let validity = read_expected_tag(cursor, 0x30)?;
    let nb_tlv = read_der_tlv(validity.content)?;
    let na_tlv = read_der_tlv(nb_tlv.rest)?;
    let not_before = parse_asn1_time(nb_tlv.tag, nb_tlv.content)?;
    let not_after = parse_asn1_time(na_tlv.tag, na_tlv.content)?;
    Ok((not_before, not_after))
}

/// Extract raw DER bytes of the `Subject` Name field from an X.509 certificate.
pub fn extract_cert_subject_der(cert_der: &[u8]) -> Result<Vec<u8>, CertError> {
    let cursor = tbs_at_validity(cert_der)?;
    // Skip validity
    let after_validity = read_expected_tag(cursor, 0x30)?.rest;
    // Read subject SEQUENCE
    let subject = read_expected_tag(after_validity, 0x30)?;
    Ok(subject.full.to_vec())
}

fn parse_asn1_time(tag: u8, bytes: &[u8]) -> Result<DateTime<Utc>, CertError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| CertError::InvalidFormat("non-UTF8 ASN.1 time".into()))?;
    let trimmed = text.strip_suffix('Z').ok_or_else(|| {
        CertError::InvalidFormat(format!("ASN.1 time missing trailing Z: {text}"))
    })?;

    let (year, rest) = match tag {
        0x17 => {
            // UTCTime: YYMMDDHHMMSS
            if trimmed.len() != 12 {
                return Err(CertError::InvalidFormat(format!(
                    "unexpected UTCTime length: {text}"
                )));
            }
            let yy: i32 = trimmed
                .get(0..2)
                .ok_or_else(|| CertError::InvalidFormat("short UTCTime".into()))?
                .parse()
                .map_err(|_| CertError::InvalidFormat(format!("bad UTCTime year: {text}")))?;
            // RFC 5280 §4.1.2.5.1
            let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
            (year, trimmed.get(2..).unwrap_or(""))
        }
        0x18 => {
            // GeneralizedTime: YYYYMMDDHHMMSS
            if trimmed.len() < 14 {
                return Err(CertError::InvalidFormat(format!(
                    "unexpected GeneralizedTime length: {text}"
                )));
            }
            let year: i32 = trimmed
                .get(0..4)
                .ok_or_else(|| CertError::InvalidFormat("short GeneralizedTime".into()))?
                .parse()
                .map_err(|_| {
                    CertError::InvalidFormat(format!("bad GeneralizedTime year: {text}"))
                })?;
            (year, trimmed.get(4..14).unwrap_or(""))
        }
        other => {
            return Err(CertError::InvalidFormat(format!(
                "unexpected ASN.1 time tag 0x{other:02X}"
            )));
        }
    };

    let parse_u32 = |slice: Option<&str>| -> Result<u32, CertError> {
        slice
            .ok_or_else(|| CertError::InvalidFormat(format!("truncated time: {text}")))?
            .parse::<u32>()
            .map_err(|_| CertError::InvalidFormat(format!("invalid numeric time field: {text}")))
    };

    let month = parse_u32(rest.get(0..2))?;
    let day = parse_u32(rest.get(2..4))?;
    let hour = parse_u32(rest.get(4..6))?;
    let minute = parse_u32(rest.get(6..8))?;
    let second = parse_u32(rest.get(8..10))?;

    let date = NaiveDate::from_ymd_opt(year, month, day)
        .ok_or_else(|| CertError::InvalidFormat(format!("invalid date in ASN.1 time: {text}")))?;
    let time = NaiveTime::from_hms_opt(hour, minute, second)
        .ok_or_else(|| CertError::InvalidFormat(format!("invalid clock in ASN.1 time: {text}")))?;
    Ok(DateTime::from_naive_utc_and_offset(
        NaiveDateTime::new(date, time),
        Utc,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_ca_and_leaf_cert_roundtrip_and_validity() {
        let dir = tempfile::tempdir().unwrap();
        let paths = generate_root_ca(dir.path()).unwrap();
        assert!(paths.key_path.exists());
        assert!(paths.cert_path.exists());
        assert!(!is_cert_expired(&paths.cert_path));

        // Second call is idempotent and does not regenerate
        let orig_cert = std::fs::read_to_string(&paths.cert_path).unwrap();
        generate_root_ca(dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&paths.cert_path).unwrap(),
            orig_cert
        );

        let root_ca = load_root_ca(dir.path()).unwrap();
        let (nb, na) = parse_cert_validity(&root_ca.cert_der).unwrap();
        assert!(na - nb > Duration::days(3600));

        let leaf = generate_leaf_cert("daily-cloudcode-pa.googleapis.com", &root_ca).unwrap();
        assert_eq!(leaf.certified_key.cert.len(), 2);
        let (lnb, lna) = parse_cert_validity(&leaf.cert_der).unwrap();
        assert!(lna - lnb >= Duration::days(364));
        assert!(lna - lnb <= Duration::days(366));
    }

    #[test]
    fn expired_or_corrupt_cert_detected_and_regenerated() {
        let dir = tempfile::tempdir().unwrap();
        let paths = root_ca_paths(dir.path());
        std::fs::write(&paths.key_path, "corrupt").unwrap();
        std::fs::write(&paths.cert_path, "not a pem").unwrap();
        assert!(is_cert_expired(&paths.cert_path));

        generate_root_ca(dir.path()).unwrap();
        assert!(!is_cert_expired(&paths.cert_path));
    }

    #[test]
    fn generalized_time_beyond_2050_parses() {
        let dt = DateTime::from_naive_utc_and_offset(
            NaiveDateTime::new(
                NaiveDate::from_ymd_opt(2055, 6, 15).unwrap(),
                NaiveTime::from_hms_opt(12, 30, 45).unwrap(),
            ),
            Utc,
        );
        let encoded = der_time(dt);
        let tlv = read_der_tlv(&encoded).unwrap();
        assert_eq!(tlv.tag, 0x18);
        let decoded = parse_asn1_time(tlv.tag, tlv.content).unwrap();
        assert_eq!(decoded, dt);
    }
}
