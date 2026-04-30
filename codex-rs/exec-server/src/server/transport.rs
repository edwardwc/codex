use std::io::Write as _;
use std::net::SocketAddr;
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::signal::unix::Signal;
#[cfg(unix)]
use tokio::signal::unix::SignalKind;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_tungstenite::accept_async;
use tracing::info;
use tracing::warn;

use crate::ExecServerRunOptions;
use crate::ExecServerRuntimePaths;
use crate::connection::JsonRpcConnection;
use crate::server::processor::ConnectionProcessor;

pub const DEFAULT_LISTEN_URL: &str = "ws://127.0.0.1:0";

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum ExecServerListenUrlParseError {
    UnsupportedListenUrl(String),
    InvalidWebSocketListenUrl(String),
}

impl std::fmt::Display for ExecServerListenUrlParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecServerListenUrlParseError::UnsupportedListenUrl(listen_url) => write!(
                f,
                "unsupported --listen URL `{listen_url}`; expected `ws://IP:PORT`"
            ),
            ExecServerListenUrlParseError::InvalidWebSocketListenUrl(listen_url) => write!(
                f,
                "invalid websocket --listen URL `{listen_url}`; expected `ws://IP:PORT`"
            ),
        }
    }
}

impl std::error::Error for ExecServerListenUrlParseError {}

pub(crate) fn parse_listen_url(
    listen_url: &str,
) -> Result<SocketAddr, ExecServerListenUrlParseError> {
    if let Some(socket_addr) = listen_url.strip_prefix("ws://") {
        return socket_addr.parse::<SocketAddr>().map_err(|_| {
            ExecServerListenUrlParseError::InvalidWebSocketListenUrl(listen_url.to_string())
        });
    }

    Err(ExecServerListenUrlParseError::UnsupportedListenUrl(
        listen_url.to_string(),
    ))
}

pub(crate) async fn run_transport(
    listen_url: &str,
    runtime_paths: ExecServerRuntimePaths,
    options: ExecServerRunOptions,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let bind_address = parse_listen_url(listen_url)?;
    run_websocket_listener(bind_address, runtime_paths, options).await
}

async fn run_websocket_listener(
    bind_address: SocketAddr,
    runtime_paths: ExecServerRuntimePaths,
    options: ExecServerRunOptions,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let listener = TcpListener::bind(bind_address).await?;
    let local_addr = listener.local_addr()?;
    let processor = ConnectionProcessor::new(runtime_paths);
    let mut connection_tasks = JoinSet::new();
    let mut shutdown_signals = ShutdownSignals::new()?;
    tracing::info!("codex-exec-server listening on ws://{local_addr}");
    println!("ws://{local_addr}");
    std::io::stdout().flush()?;

    loop {
        reap_finished_connections(&mut connection_tasks);
        tokio::select! {
            accept_result = listener.accept() => {
                let (stream, peer_addr) = accept_result?;
                let processor = processor.clone();
                connection_tasks.spawn(async move {
                    match accept_async(stream).await {
                        Ok(websocket) => {
                            processor
                                .run_connection(JsonRpcConnection::from_websocket(
                                    websocket,
                                    format!("exec-server websocket {peer_addr}"),
                                ))
                                .await;
                        }
                        Err(err) => {
                            warn!(
                                "failed to accept exec-server websocket connection from {peer_addr}: {err}"
                            );
                        }
                    }
                });
            }
            _ = shutdown_signals.recv() => {
                break;
            }
        }
    }

    drop(listener);
    processor.begin_drain();
    info!(
        timeout_ms = options.graceful_shutdown_timeout.as_millis(),
        "exec-server graceful shutdown started"
    );

    tokio::select! {
        _ = processor.wait_until_idle() => {
            info!("exec-server graceful shutdown drained active work");
        }
        _ = sleep(options.graceful_shutdown_timeout) => {
            warn!("exec-server graceful shutdown timed out; forcing remaining sessions to stop");
            processor.shutdown_all_sessions().await;
        }
        _ = shutdown_signals.recv() => {
            warn!("exec-server received second shutdown signal; forcing remaining sessions to stop");
            processor.shutdown_all_sessions().await;
        }
    }

    connection_tasks.abort_all();
    while connection_tasks.join_next().await.is_some() {}
    processor.shutdown_all_sessions().await;
    Ok(())
}

fn reap_finished_connections(connection_tasks: &mut JoinSet<()>) {
    while let Some(result) = connection_tasks.try_join_next() {
        if let Err(err) = result {
            warn!("exec-server websocket task failed: {err}");
        }
    }
}

#[cfg(unix)]
struct ShutdownSignals {
    interrupt: Signal,
    terminate: Signal,
}

#[cfg(unix)]
impl ShutdownSignals {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            interrupt: tokio::signal::unix::signal(SignalKind::interrupt())?,
            terminate: tokio::signal::unix::signal(SignalKind::terminate())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

#[cfg(not(unix))]
struct ShutdownSignals;

#[cfg(not(unix))]
impl ShutdownSignals {
    fn new() -> std::io::Result<Self> {
        Ok(Self)
    }

    async fn recv(&mut self) {
        if let Err(err) = tokio::signal::ctrl_c().await {
            warn!("failed while waiting for exec-server shutdown signal: {err}");
        }
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod transport_tests;
