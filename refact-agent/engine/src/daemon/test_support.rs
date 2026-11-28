use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use tokio::net::TcpListener;
use tokio_util::task::AbortOnDropHandle;

use super::state::DaemonState;

pub(super) async fn serve_worker_callbacks(
    state: &Arc<DaemonState>,
) -> (Router, AbortOnDropHandle<Result<(), hyper::Error>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    state.supervisor.set_daemon_port(port).await;
    let router = super::server::make_router(state.clone(), port);
    let server = hyper::Server::from_tcp(listener.into_std().unwrap())
        .unwrap()
        .serve(
            router
                .clone()
                .into_make_service_with_connect_info::<SocketAddr>(),
        );
    (router, AbortOnDropHandle::new(tokio::spawn(server)))
}
