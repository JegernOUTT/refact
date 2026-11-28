use std::net::TcpListener;
use std::sync::Arc;

use axum::Router;
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;

use super::WAIT;

const TEST_CA: &[u8] = include_bytes!("tls/test-ca.pem");
const SERVER_CERT: &[u8] = include_bytes!("tls/localhost-test-cert.pem");
const SERVER_KEY: &[u8] = include_bytes!("tls/localhost-test-key.pem");

pub(super) fn fixture_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(WAIT)
        .tls_certs_only([reqwest::Certificate::from_pem(TEST_CA).unwrap()])
        .build()
        .unwrap()
}

pub(super) struct HttpsServer {
    task: JoinHandle<()>,
}

impl HttpsServer {
    pub(super) fn base(listener: &TcpListener) -> String {
        format!("https://{}", listener.local_addr().unwrap())
    }

    pub(super) fn start(router: Router, listener: TcpListener) -> Self {
        let cert = CertificateDer::from_pem_slice(SERVER_CERT).unwrap();
        let key = PrivateKeyDer::from_pem_slice(SERVER_KEY).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(
            rustls::crypto::aws_lc_rs::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    connection = listener.accept() => {
                        let (stream, _) = connection.unwrap();
                        let acceptor = acceptor.clone();
                        let router = router.clone();
                        connections.spawn(async move {
                            if let Ok(stream) = acceptor.accept(stream).await {
                                let _ = hyper::server::conn::Http::new()
                                    .http1_only(true)
                                    .serve_connection(stream, router)
                                    .await;
                            }
                        });
                    }
                    Some(result) = connections.join_next() => result.unwrap(),
                }
            }
        });
        Self {
            task,
        }
    }
}

impl Drop for HttpsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
