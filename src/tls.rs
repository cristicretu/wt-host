use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, SanType,
};
use rustls::crypto::aws_lc_rs::sign::any_supported_type;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::ServerConfig;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub struct LocalCa {
    pub cert_dir: PathBuf,
    pub ca_cert_path: PathBuf,
    pub ca_key_path: PathBuf,
    pub ca_cert_pem: String,
    ca_cert: Certificate,
    ca_key: KeyPair,
    ca_der: CertificateDer<'static>,
}

impl LocalCa {
    /// Load an existing persistent Root CA from `cert_dir`, or generate a fresh ECDSA P-256
    /// Root CA (`ca-cert.pem` + `ca-key.pem`, mode 0600 on key).
    pub fn load_or_create(cert_dir: &Path) -> Result<Arc<Self>, String> {
        fs::create_dir_all(cert_dir)
            .map_err(|e| format!("failed to create cert dir {}: {e}", cert_dir.display()))?;

        let ca_cert_path = cert_dir.join("ca-cert.pem");
        let ca_key_path = cert_dir.join("ca-key.pem");

        if ca_cert_path.exists() && ca_key_path.exists() {
            let ca_cert_pem = fs::read_to_string(&ca_cert_path)
                .map_err(|e| format!("failed to read {}: {e}", ca_cert_path.display()))?;
            let ca_key_pem = fs::read_to_string(&ca_key_path)
                .map_err(|e| format!("failed to read {}: {e}", ca_key_path.display()))?;

            let ca_key = KeyPair::from_pem(&ca_key_pem)
                .map_err(|e| format!("failed to parse CA key: {e}"))?;
            let ca_params = CertificateParams::from_ca_cert_pem(&ca_cert_pem)
                .map_err(|e| format!("failed to parse CA cert params: {e}"))?;
            let ca_cert = ca_params
                .self_signed(&ca_key)
                .map_err(|e| format!("failed to reconstruct CA cert: {e}"))?;

            let mut reader = std::io::BufReader::new(ca_cert_pem.as_bytes());
            let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut reader)
                .collect::<Result<_, _>>()
                .map_err(|e| format!("failed to decode CA cert DER: {e}"))?;
            let ca_der = certs
                .into_iter()
                .next()
                .ok_or_else(|| "empty CA cert PEM".to_string())?;

            return Ok(Arc::new(Self {
                cert_dir: cert_dir.to_path_buf(),
                ca_cert_path,
                ca_key_path,
                ca_cert_pem,
                ca_cert,
                ca_key,
                ca_der,
            }));
        }

        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params
            .distinguished_name
            .push(DnType::CommonName, "wt-host Local Dev CA");
        params
            .distinguished_name
            .push(DnType::OrganizationName, "wt-host");

        let ca_key = KeyPair::generate().map_err(|e| format!("CA keygen failed: {e}"))?;
        let ca_cert = params
            .self_signed(&ca_key)
            .map_err(|e| format!("CA self-sign failed: {e}"))?;

        let ca_cert_pem = ca_cert.pem();
        let ca_key_pem = ca_key.serialize_pem();

        fs::write(&ca_cert_path, &ca_cert_pem)
            .map_err(|e| format!("failed to write {}: {e}", ca_cert_path.display()))?;
        fs::write(&ca_key_path, &ca_key_pem)
            .map_err(|e| format!("failed to write {}: {e}", ca_key_path.display()))?;
        let _ = fs::set_permissions(&ca_key_path, fs::Permissions::from_mode(0o600));

        let ca_der = ca_cert.der().clone();

        Ok(Arc::new(Self {
            cert_dir: cert_dir.to_path_buf(),
            ca_cert_path,
            ca_key_path,
            ca_cert_pem,
            ca_cert,
            ca_key,
            ca_der,
        }))
    }

    /// Sign a leaf certificate covering `hostname` (plus its wildcard parent if `*.localhost`)
    /// valid for local HTTPS + HTTP/2 in Chrome, Safari, and Firefox.
    pub fn sign_leaf(&self, hostname: &str) -> Result<Arc<CertifiedKey>, String> {
        let clean = hostname.trim().to_ascii_lowercase();
        let mut sans: Vec<String> = vec![
            "localhost".to_string(),
            "*.localhost".to_string(),
        ];
        if !clean.is_empty() && clean != "localhost" {
            sans.push(clean.clone());
            if let Some((_, parent)) = clean.split_once('.') {
                if parent.ends_with(".localhost") || parent == "localhost" {
                    let wild = format!("*.{parent}");
                    if !sans.contains(&wild) {
                        sans.push(wild);
                    }
                }
            }
        }

        let mut params = CertificateParams::new(sans)
            .map_err(|e| format!("leaf cert params error: {e}"))?;
        params.subject_alt_names.push(SanType::IpAddress(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        ));
        params.subject_alt_names.push(SanType::IpAddress(
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        ));
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params
            .distinguished_name
            .push(DnType::CommonName, if clean.is_empty() { "localhost" } else { &clean });

        let leaf_key = KeyPair::generate().map_err(|e| format!("leaf keygen failed: {e}"))?;
        let leaf_cert = params
            .signed_by(&leaf_key, &self.ca_cert, &self.ca_key)
            .map_err(|e| format!("leaf signing failed: {e}"))?;

        let cert_chain = vec![leaf_cert.der().clone(), self.ca_der.clone()];
        let priv_key = PrivateKeyDer::try_from(leaf_key.serialize_der())
            .map_err(|e| format!("private key DER error: {e}"))?;
        let signing_key = any_supported_type(&priv_key)
            .map_err(|e| format!("signing key error: {e}"))?;

        Ok(Arc::new(CertifiedKey::new(cert_chain, signing_key)))
    }
}

/// Dynamic SNI certificate resolver: signs and caches leaf certs on first handshake for any
/// subdomain depth (e.g. `feat-auth.anara.localhost`, `localhost`, etc.).
#[derive(Debug)]
struct DynamicCertResolver {
    ca: Arc<LocalCa>,
    cache: RwLock<HashMap<String, Arc<CertifiedKey>>>,
    fallback: Arc<CertifiedKey>,
}

impl std::fmt::Debug for LocalCa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalCa")
            .field("ca_cert_path", &self.ca_cert_path)
            .finish()
    }
}

impl DynamicCertResolver {
    fn new(ca: Arc<LocalCa>, default_repo: &str) -> Result<Self, String> {
        let initial_host = format!("default.{default_repo}.localhost");
        let fallback = ca.sign_leaf(&initial_host)?;
        let mut map = HashMap::new();
        map.insert("localhost".to_string(), Arc::clone(&fallback));
        map.insert(format!("*.{default_repo}.localhost"), Arc::clone(&fallback));
        Ok(Self {
            ca,
            cache: RwLock::new(map),
            fallback,
        })
    }

    fn cache_key(sni: &str) -> String {
        let low = sni.trim().to_ascii_lowercase();
        if let Some((_, parent)) = low.split_once('.') {
            if parent.ends_with(".localhost") || parent == "localhost" {
                return format!("*.{parent}");
            }
        }
        if low.is_empty() {
            "localhost".to_string()
        } else {
            low
        }
    }
}

impl ResolvesServerCert for DynamicCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let sni = client_hello.server_name().unwrap_or("localhost");
        let key = Self::cache_key(sni);
        if let Ok(guard) = self.cache.read() {
            if let Some(cert) = guard.get(&key) {
                return Some(Arc::clone(cert));
            }
        }
        match self.ca.sign_leaf(sni) {
            Ok(cert) => {
                if let Ok(mut guard) = self.cache.write() {
                    guard.insert(key, Arc::clone(&cert));
                }
                Some(cert)
            }
            Err(_) => Some(Arc::clone(&self.fallback)),
        }
    }
}

pub fn build_tls_acceptor(
    ca: Arc<LocalCa>,
    default_repo: &str,
) -> Result<tokio_rustls::TlsAcceptor, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let resolver = Arc::new(DynamicCertResolver::new(ca, default_repo)?);
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls protocol version error: {e}"))?
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(cfg)))
}

pub fn default_cert_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("WT_HOST_CERT_DIR") {
        return PathBuf::from(custom);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".wt-host").join("certs");
    }
    std::env::temp_dir().join("wt-host-certs")
}
