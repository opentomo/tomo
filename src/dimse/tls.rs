use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::crypto::ring::default_provider;
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::*;

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, DimseError> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(path)
        .map_err(|e| {
            DimseError::Tls(format!(
                "failed reading certificate {}: {e}",
                path.display()
            ))
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            DimseError::Tls(format!(
                "failed parsing certificate {}: {e}",
                path.display()
            ))
        })?;
    if certs.is_empty() {
        return Err(DimseError::Tls(format!(
            "no certificates found in PEM file {}",
            path.display()
        )));
    }
    Ok(certs)
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, DimseError> {
    PrivateKeyDer::from_pem_file(path).map_err(|e| {
        DimseError::Tls(format!(
            "failed loading private key {}: {e}",
            path.display()
        ))
    })
}

/// Builds a rustls `TlsAcceptor` from a `DimseTlsConfig`, optionally enforcing client-certificate mTLS
/// and configuring TLS ALPN protocols (e.g., `b"h2"` for gRPC HTTP/2).
pub fn build_tls_acceptor_with_alpn(
    tls: &DimseTlsConfig,
    alpn_protocols: Vec<Vec<u8>>,
) -> Result<TlsAcceptor, DimseError> {
    let certs = load_certs(&tls.cert_path)?;
    let key = load_private_key(&tls.key_path)?;
    let provider = Arc::new(default_provider());
    let builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| DimseError::Tls(format!("failed configuring TLS protocol versions: {e}")))?;

    let builder = if let Some(ca_path) = &tls.client_ca_path {
        let mut roots = RootCertStore::empty();
        for ca in load_certs(ca_path)? {
            roots
                .add(ca)
                .map_err(|e| DimseError::Tls(format!("invalid client CA cert: {e}")))?;
        }
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .map_err(|e| DimseError::Tls(format!("failed building mTLS client verifier: {e}")))?;
        builder.with_client_cert_verifier(verifier)
    } else {
        builder.with_no_client_auth()
    };

    let mut server_config = builder
        .with_single_cert(certs, key)
        .map_err(|e| DimseError::Tls(format!("invalid server TLS cert/key pair: {e}")))?;
    if !alpn_protocols.is_empty() {
        server_config.alpn_protocols = alpn_protocols;
    }
    Ok(TlsAcceptor::from(Arc::new(server_config)))
}

/// Builds a rustls `TlsAcceptor` from a `DimseTlsConfig`, optionally enforcing client-certificate mTLS.
pub fn build_dimse_tls_acceptor(tls: &DimseTlsConfig) -> Result<TlsAcceptor, DimseError> {
    build_tls_acceptor_with_alpn(tls, Vec::new())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TlsFilesFingerprint {
    cert: Option<(Option<SystemTime>, u64)>,
    key: Option<(Option<SystemTime>, u64)>,
    client_ca: Option<(Option<SystemTime>, u64)>,
}

fn file_fingerprint(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

impl TlsFilesFingerprint {
    fn from_config(cfg: &DimseTlsConfig) -> Self {
        Self {
            cert: file_fingerprint(&cfg.cert_path),
            key: file_fingerprint(&cfg.key_path),
            client_ca: cfg.client_ca_path.as_deref().and_then(file_fingerprint),
        }
    }
}

struct CachedTlsAcceptor {
    acceptor: TlsAcceptor,
    last_checked: Instant,
    fingerprint: TlsFilesFingerprint,
}

/// Thread-safe hot-reloading TLS acceptor shared by DIMSE SCP and gRPC TLS listeners.
///
/// Periodically inspects certificate/key/CA file metadata (mtime + size) and atomically swaps
/// in a rebuilt `TlsAcceptor` on change. If a reload fails (e.g., partial atomic secret rotation),
/// the previous valid acceptor is retained and a warning is logged.
pub struct ReloadableTlsAcceptor {
    config: DimseTlsConfig,
    alpn_protocols: Vec<Vec<u8>>,
    check_interval: Duration,
    cached: RwLock<CachedTlsAcceptor>,
}

impl ReloadableTlsAcceptor {
    pub fn new(config: DimseTlsConfig, alpn_protocols: Vec<Vec<u8>>) -> Result<Self, DimseError> {
        let acceptor = build_tls_acceptor_with_alpn(&config, alpn_protocols.clone())?;
        let fingerprint = TlsFilesFingerprint::from_config(&config);
        Ok(Self {
            config,
            alpn_protocols,
            check_interval: Duration::from_secs(5),
            cached: RwLock::new(CachedTlsAcceptor {
                acceptor,
                last_checked: Instant::now(),
                fingerprint,
            }),
        })
    }

    pub fn with_check_interval(mut self, interval: Duration) -> Self {
        self.check_interval = interval;
        self
    }

    pub fn current(&self) -> TlsAcceptor {
        if let Ok(guard) = self.cached.read() {
            if guard.last_checked.elapsed() < self.check_interval {
                return guard.acceptor.clone();
            }
        }
        let Ok(mut guard) = self.cached.write() else {
            panic!("reloadable TLS acceptor lock poisoned");
        };
        if guard.last_checked.elapsed() < self.check_interval {
            return guard.acceptor.clone();
        }
        guard.last_checked = Instant::now();
        let next_fp = TlsFilesFingerprint::from_config(&self.config);
        if next_fp == guard.fingerprint {
            return guard.acceptor.clone();
        }
        match build_tls_acceptor_with_alpn(&self.config, self.alpn_protocols.clone()) {
            Ok(next_acceptor) => {
                tracing::info!(
                    cert = %self.config.cert_path.display(),
                    "reloaded TLS certificate/key bundle from disk"
                );
                guard.acceptor = next_acceptor.clone();
                guard.fingerprint = next_fp;
                next_acceptor
            }
            Err(err) => {
                tracing::warn!(
                    cert = %self.config.cert_path.display(),
                    %err,
                    "TLS certificate reload failed; retaining previous valid acceptor"
                );
                guard.acceptor.clone()
            }
        }
    }
}

/// Builds a rustls `TlsConnector` for outbound DIMSE-TLS SCU connections (including integration tests).
pub fn build_dimse_tls_connector(tls: &DimseTlsClientConfig) -> Result<TlsConnector, DimseError> {
    let mut roots = RootCertStore::empty();
    for ca in load_certs(&tls.ca_cert_path)? {
        roots
            .add(ca)
            .map_err(|e| DimseError::Tls(format!("invalid server CA cert: {e}")))?;
    }
    let provider = Arc::new(default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| DimseError::Tls(format!("failed configuring client TLS versions: {e}")))?
        .with_root_certificates(roots);

    let client_config = match (&tls.client_cert_path, &tls.client_key_path) {
        (Some(cert_path), Some(key_path)) => {
            let certs = load_certs(cert_path)?;
            let key = load_private_key(key_path)?;
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| DimseError::Tls(format!("invalid mTLS client cert/key: {e}")))?
        }
        (None, None) => builder.with_no_client_auth(),
        _ => {
            return Err(DimseError::Tls(
                "client_cert_path and client_key_path must be specified together".to_string(),
            ));
        }
    };
    Ok(TlsConnector::from(Arc::new(client_config)))
}
