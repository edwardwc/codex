use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use crate::rpc::invalid_request;
use codex_app_server_protocol::JSONRPCErrorError;

pub(crate) struct DrainState {
    draining: AtomicBool,
    active_rpcs: AtomicUsize,
    active_process_starts: AtomicUsize,
    active_http_requests: AtomicUsize,
}

pub(crate) struct ActiveRpc {
    state: Arc<DrainState>,
}

pub(crate) struct ActiveProcessStart {
    state: Arc<DrainState>,
}

pub(crate) struct ActiveHttpRequest {
    state: Arc<DrainState>,
}

impl DrainState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            draining: AtomicBool::new(false),
            active_rpcs: AtomicUsize::new(0),
            active_process_starts: AtomicUsize::new(0),
            active_http_requests: AtomicUsize::new(0),
        })
    }

    pub(crate) fn begin(&self) {
        self.draining.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub(crate) fn start_rpc(self: &Arc<Self>) -> ActiveRpc {
        self.active_rpcs.fetch_add(1, Ordering::SeqCst);
        ActiveRpc {
            state: Arc::clone(self),
        }
    }

    pub(crate) fn try_start_process(
        self: &Arc<Self>,
    ) -> Result<ActiveProcessStart, JSONRPCErrorError> {
        if self.is_draining() {
            return Err(invalid_request(
                "exec-server is draining; new processes are not accepted".to_string(),
            ));
        }
        self.active_process_starts.fetch_add(1, Ordering::SeqCst);
        if self.is_draining() {
            self.active_process_starts.fetch_sub(1, Ordering::SeqCst);
            return Err(invalid_request(
                "exec-server is draining; new processes are not accepted".to_string(),
            ));
        }
        Ok(ActiveProcessStart {
            state: Arc::clone(self),
        })
    }

    pub(crate) fn try_start_http_request(
        self: &Arc<Self>,
    ) -> Result<ActiveHttpRequest, JSONRPCErrorError> {
        if self.is_draining() {
            return Err(invalid_request(
                "exec-server is draining; new HTTP requests are not accepted".to_string(),
            ));
        }
        self.active_http_requests.fetch_add(1, Ordering::SeqCst);
        if self.is_draining() {
            self.active_http_requests.fetch_sub(1, Ordering::SeqCst);
            return Err(invalid_request(
                "exec-server is draining; new HTTP requests are not accepted".to_string(),
            ));
        }
        Ok(ActiveHttpRequest {
            state: Arc::clone(self),
        })
    }

    pub(crate) fn active_http_request_count(&self) -> usize {
        self.active_http_requests.load(Ordering::SeqCst)
    }

    pub(crate) fn active_rpc_count(&self) -> usize {
        self.active_rpcs.load(Ordering::SeqCst)
    }

    pub(crate) fn active_process_start_count(&self) -> usize {
        self.active_process_starts.load(Ordering::SeqCst)
    }
}

impl Drop for ActiveRpc {
    fn drop(&mut self) {
        self.state.active_rpcs.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for ActiveProcessStart {
    fn drop(&mut self) {
        self.state
            .active_process_starts
            .fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for ActiveHttpRequest {
    fn drop(&mut self) {
        self.state
            .active_http_requests
            .fetch_sub(1, Ordering::SeqCst);
    }
}
