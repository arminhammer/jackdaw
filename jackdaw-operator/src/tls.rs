//! HTTPS for the server.
//!
//! The kube-apiserver forwards requests for an aggregated API over TLS only, so the server has to terminate it. Build
//! an [`acceptor`] from a PEM certificate chain and key (the files of a `kubernetes.io/tls` Secret), then [`serve`] a
//! router with it. The certificate must be valid for the Service's DNS name, such as `jackdaw.default.svc`.
//!
//! The files are read once, so a rotated certificate takes a restart.

use axum::Router;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs::default_provider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::backtrace::Backtrace;
use std::convert::Infallible;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// Why a [`TlsAcceptor`] could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsErrorKind {
    /// The certificate file could not be read or is not PEM.
    CertificateUnreadable,
    /// The certificate file holds no certificate.
    NoCertificate,
    /// The key file could not be read, is not PEM, or holds no private key.
    KeyUnreadable,
    /// The key is not the one of the certificate, or of a kind that TLS cannot use.
    KeyMismatch,
}

/// The TLS files could not be turned into a server configuration.
#[derive(Debug)]
pub struct TlsError {
    kind: TlsErrorKind,
    path: PathBuf,
    source: Option<Box<dyn Error + Send + Sync + 'static>>,
    backtrace: Backtrace,
}

impl TlsError {
    fn new(
        kind: TlsErrorKind,
        path: &Path,
        source: Option<Box<dyn Error + Send + Sync + 'static>>,
    ) -> Self {
        Self {
            kind,
            path: path.to_path_buf(),
            source,
            backtrace: Backtrace::capture(),
        }
    }

    /// What went wrong.
    #[must_use]
    pub fn kind(&self) -> TlsErrorKind {
        self.kind
    }

    /// Where it was captured.
    #[must_use]
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.path.display();
        match self.kind {
            TlsErrorKind::CertificateUnreadable => write!(f, "cannot read the certificate {path}"),
            TlsErrorKind::NoCertificate => write!(f, "{path} holds no certificate"),
            TlsErrorKind::KeyUnreadable => write!(f, "cannot read a private key from {path}"),
            TlsErrorKind::KeyMismatch => {
                write!(f, "the key {path} cannot be used with the certificate")
            }
        }
    }
}

impl Error for TlsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| -> &(dyn Error + 'static) { source })
    }
}

/// Builds an acceptor from a PEM certificate chain and a PEM private key. Clients may speak HTTP/2 or HTTP/1.1.
///
/// # Errors
///
/// When a file cannot be read, holds no certificate or key, or the two do not belong together.
pub fn acceptor(cert: &Path, key: &Path) -> Result<TlsAcceptor, TlsError> {
    let chain = CertificateDer::pem_file_iter(cert)
        .map_err(|e| TlsError::new(TlsErrorKind::CertificateUnreadable, cert, Some(Box::new(e))))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| TlsError::new(TlsErrorKind::CertificateUnreadable, cert, Some(Box::new(e))))?;
    if chain.is_empty() {
        return Err(TlsError::new(TlsErrorKind::NoCertificate, cert, None));
    }
    let key_der = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| TlsError::new(TlsErrorKind::KeyUnreadable, key, Some(Box::new(e))))?;
    let mut config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| TlsError::new(TlsErrorKind::KeyMismatch, key, Some(Box::new(e))))?
        .with_no_client_auth()
        .with_single_cert(chain, key_der)
        .map_err(|e| TlsError::new(TlsErrorKind::KeyMismatch, key, Some(Box::new(e))))?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// How long to wait before accepting again after the listener fails (out of file descriptors, for instance).
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Serves `app` over TLS to every connection `listener` accepts. It does not return: stop it by dropping its future.
///
/// A connection that fails its handshake, or breaks later, is logged and dropped; the others are not affected.
pub async fn serve(listener: TcpListener, acceptor: TlsAcceptor, app: Router) -> Infallible {
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _peer)) => stream,
            Err(error) => {
                tracing::warn!(%error, "accepting a connection failed");
                tokio::time::sleep(ACCEPT_BACKOFF).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let tls = match acceptor.accept(stream).await {
                Ok(tls) => tls,
                Err(error) => {
                    tracing::debug!(%error, "TLS handshake failed");
                    return;
                }
            };
            let served = Builder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(TokioIo::new(tls), TowerToHyperService::new(app))
                .await;
            if let Err(error) = served {
                tracing::debug!(%error, "connection ended with an error");
            }
        });
    }
}
