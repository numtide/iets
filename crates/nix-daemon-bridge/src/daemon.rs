use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use connectrpc::ConnectError;
use iets_core::remote::worker::{CancelHandle, Connection, Options, Transport};
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;

use crate::codec::daemon_err;

const MAX_DAEMON_CONNS: usize = 16;
const MAX_IDLE_CONNS: usize = 8;

#[derive(Default)]
struct CancelState {
    cancelled: bool,
    handle: Option<CancelHandle>,
}

/// Race-free slot connecting an async cancellation path to a blocking daemon socket.
#[derive(Clone, Default)]
pub struct CancelSlot(Arc<Mutex<CancelState>>);

impl CancelSlot {
    pub fn install(&self, handle: Option<CancelHandle>) -> bool {
        let mut st = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if st.cancelled {
            if let Some(h) = &handle {
                h.cancel();
            }
            return false;
        }
        st.handle = handle;
        true
    }

    pub fn cancel(&self) {
        let mut st = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        st.cancelled = true;
        if let Some(h) = st.handle.take() {
            h.cancel();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancelled
    }
}

/// Bounded pool of blocking worker-protocol connections to `nix-daemon`.
pub struct DaemonPool {
    socket: PathBuf,
    permits: Arc<Semaphore>,
    idle: Mutex<Vec<Connection>>,
    trusted: OnceLock<Option<bool>>,
}

impl DaemonPool {
    pub fn new(socket: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            socket,
            permits: Arc::new(Semaphore::new(MAX_DAEMON_CONNS)),
            idle: Mutex::new(Vec::new()),
            trusted: OnceLock::new(),
        })
    }

    pub async fn trusted(self: &Arc<Self>) -> Result<Option<bool>, ConnectError> {
        if let Some(&t) = self.trusted.get() {
            return Ok(t);
        }
        self.run(|conn| Ok(conn.trusted)).await
    }

    async fn with_permit<T, F>(self: &Arc<Self>, f: F) -> Result<T, ConnectError>
    where
        T: Send + 'static,
        F: FnOnce(&Self) -> Result<T, ConnectError> + Send + 'static,
    {
        let permit = Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|_| ConnectError::unavailable("daemon pool closed"))?;
        let pool = Arc::clone(self);
        spawn_blocking(move || {
            let _permit = permit;
            f(&pool)
        })
        .await
        .map_err(|e| ConnectError::internal(format!("daemon worker task failed: {e}")))?
    }

    pub async fn run<T, F>(self: &Arc<Self>, f: F) -> Result<T, ConnectError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, ConnectError> + Send + 'static,
    {
        self.run_checked(|conn, _| f(conn)).await
    }

    /// Runs `f` on a pooled default-options connection. Any error or `*dirty = true`
    /// discards the connection so a desynchronized stream is never reused.
    pub async fn run_checked<T, F>(self: &Arc<Self>, f: F) -> Result<T, ConnectError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection, &mut bool) -> Result<T, ConnectError> + Send + 'static,
    {
        self.with_permit(move |pool| {
            let mut conn = pool.take_or_open()?;
            let _ = pool.trusted.set(conn.trusted);
            let mut dirty = false;
            let res = f(&mut conn, &mut dirty);
            if res.is_ok() && !dirty {
                pool.put_back(conn);
            }
            res
        })
        .await
    }

    /// Runs `f` on a dedicated connection opened with `options`, dropping it on return.
    pub async fn run_with_options<T, F>(
        self: &Arc<Self>,
        options: Options,
        cancel: CancelSlot,
        f: F,
    ) -> Result<T, ConnectError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, ConnectError> + Send + 'static,
    {
        self.with_permit(move |pool| {
            if cancel.is_cancelled() {
                return Err(ConnectError::canceled("request canceled"));
            }
            let transport = Transport::Unix(pool.socket.clone());
            let mut conn =
                Connection::open_with(&transport, &options, &mut |_| {}).map_err(daemon_err)?;
            let _ = pool.trusted.set(conn.trusted);
            if !cancel.install(conn.cancel_handle()) {
                return Err(ConnectError::canceled("request canceled"));
            }
            f(&mut conn)
        })
        .await
    }

    fn take_or_open(&self) -> Result<Connection, ConnectError> {
        let cached = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        if let Some(conn) = cached {
            return Ok(conn);
        }
        let transport = Transport::Unix(self.socket.clone());
        Connection::open(&transport, &mut |_| {}).map_err(daemon_err)
    }

    fn put_back(&self, conn: Connection) {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        if idle.len() < MAX_IDLE_CONNS {
            idle.push(conn);
        }
    }
}
