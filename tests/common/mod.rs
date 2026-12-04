//! Shared integration-test helpers for graceful `HamServer` lifecycle management.

use std::time::Duration;

use dtnpm::server::HamServer;
use hardy_async::CancellationToken;
use tokio::task::JoinHandle;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);

/// Handle to a running [`HamServer`] spawned on Tokio that cancels gracefully on drop
/// and awaits clean shutdown via [`RunningHamServer::shutdown`] or [`shutdown_all`].
pub struct RunningHamServer {
    cancel: CancellationToken,
    handle: Option<JoinHandle<anyhow::Result<()>>>,
}

impl RunningHamServer {
    /// Spawns `server.run()` and retains its cancellation token for graceful shutdown.
    #[must_use]
    pub fn spawn(server: HamServer) -> Self {
        let cancel = server.cancel_token();
        let handle = tokio::spawn(async move { server.run().await });
        Self {
            cancel,
            handle: Some(handle),
        }
    }

    /// Triggers graceful shutdown and awaits `HamServer::run()` completion.
    #[allow(dead_code)]
    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            await_server_handle(handle).await;
        }
    }
}

impl Drop for RunningHamServer {
    fn drop(&mut self) {
        // Ensure background tasks are signalled even if a test panics before explicit shutdown.
        self.cancel.cancel();
    }
}

/// Cancels all running servers in parallel and awaits their graceful teardown.
#[allow(dead_code)]
pub async fn shutdown_all(servers: impl IntoIterator<Item = RunningHamServer>) {
    let mut handles = Vec::new();
    for mut srv in servers {
        srv.cancel.cancel();
        if let Some(handle) = srv.handle.take() {
            handles.push(handle);
        }
    }
    for handle in handles {
        await_server_handle(handle).await;
    }
}

async fn await_server_handle(handle: JoinHandle<anyhow::Result<()>>) {
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, handle).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(err))) => panic!("HamServer exited with error during shutdown: {err:?}"),
        Ok(Err(join_err)) => panic!("HamServer task failed during shutdown: {join_err:?}"),
        Err(_) => panic!("HamServer did not shut down within {SHUTDOWN_TIMEOUT:?}"),
    }
}
