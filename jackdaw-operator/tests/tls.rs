//! The server over TLS: the way the kube-apiserver reaches an aggregated API.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use axum::Router;
use axum::routing::get;
use jackdaw_operator::tls::{self, TlsErrorKind};
use rcgen::{CertificateParams, IsCa, Issuer, KeyPair, SanType};
use std::path::{Path, PathBuf};
use tokio::net::TcpListener;

/// A CA, and a certificate for `localhost` that it signed, written as PEM files in `dir`.
struct Pki {
    ca_pem: String,
    cert: PathBuf,
    key: PathBuf,
}

fn pki(dir: &Path) -> Pki {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf_params = CertificateParams::new(Vec::new()).unwrap();
    leaf_params.subject_alt_names = vec![SanType::DnsName("localhost".try_into().unwrap())];
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    let cert = dir.join("tls.crt");
    let key = dir.join("tls.key");
    std::fs::write(&cert, leaf.pem()).unwrap();
    std::fs::write(&key, leaf_key.serialize_pem()).unwrap();
    Pki {
        ca_pem: ca.pem(),
        cert,
        key,
    }
}

async fn serve(pki: &Pki) -> u16 {
    let acceptor = tls::acceptor(&pki.cert, &pki.key).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route("/ping", get(|| async { "pong" }));
    tokio::spawn(tls::serve(listener, acceptor, app));
    port
}

#[tokio::test]
async fn answers_over_https_to_a_client_that_trusts_the_ca() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki(dir.path());
    let port = serve(&pki).await;

    let client = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(pki.ca_pem.as_bytes()).unwrap())
        .build()
        .unwrap();
    let body = client
        .get(format!("https://localhost:{port}/ping"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    assert_eq!(body, "pong");
}

#[tokio::test]
async fn refuses_a_client_that_does_not_trust_the_ca() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki(dir.path());
    let port = serve(&pki).await;

    let result = reqwest::get(format!("https://localhost:{port}/ping")).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn does_not_answer_plain_http() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki(dir.path());
    let port = serve(&pki).await;

    let result = reqwest::get(format!("http://127.0.0.1:{port}/ping")).await;

    assert!(result.is_err());
}

#[test]
fn a_missing_certificate_file_is_reported_with_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki(dir.path());
    let missing = dir.path().join("absent.crt");

    let error = tls::acceptor(&missing, &pki.key).err().unwrap();

    assert_eq!(error.kind(), TlsErrorKind::CertificateUnreadable);
    assert!(error.to_string().contains("absent.crt"), "{error}");
}

#[test]
fn a_missing_key_file_is_reported_with_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki(dir.path());
    let missing = dir.path().join("absent.key");

    let error = tls::acceptor(&pki.cert, &missing).err().unwrap();

    assert_eq!(error.kind(), TlsErrorKind::KeyUnreadable);
    assert!(error.to_string().contains("absent.key"), "{error}");
}

#[test]
fn a_certificate_file_without_certificates_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki(dir.path());
    let empty = dir.path().join("empty.crt");
    std::fs::write(&empty, "").unwrap();

    let error = tls::acceptor(&empty, &pki.key).err().unwrap();

    assert_eq!(error.kind(), TlsErrorKind::NoCertificate);
}

#[test]
fn a_key_file_without_a_key_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki(dir.path());
    let empty = dir.path().join("empty.key");
    std::fs::write(&empty, "not a key").unwrap();

    let error = tls::acceptor(&pki.cert, &empty).err().unwrap();

    assert_eq!(error.kind(), TlsErrorKind::KeyUnreadable);
}

#[test]
fn a_key_that_does_not_belong_to_the_certificate_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let first = pki(dir.path());
    let other_dir = tempfile::tempdir().unwrap();
    let second = pki(other_dir.path());

    let error = tls::acceptor(&first.cert, &second.key).err().unwrap();

    assert_eq!(error.kind(), TlsErrorKind::KeyMismatch);
}
