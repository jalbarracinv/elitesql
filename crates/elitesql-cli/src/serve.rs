//! `elitesql serve` — the sidecar mode for multi-worker deployments.
//!
//! One process owns the embedded engine; clients (gunicorn workers, PHP-FPM
//! pools, other processes, or an app on another host) connect over a Unix
//! domain socket or TCP and speak a line-delimited JSON protocol. Concurrency
//! comes from the engine itself: readers never block writers, writers only meet
//! at commit — each connection is served by its own thread over one shared `Db`.
//!
//! Protocol (one JSON object per line, response per request in order):
//!   -> {"op":"auth","token":"..."}            (TCP only; must come first)
//!   -> {"op":"query","sql":"SELECT ...","params"?: [...] | {...}}
//!   -> {"op":"query_open","sql":"SELECT ...","params"?: [...] | {...}}
//!   -> {"op":"query_next","max_rows"?:512} | {"op":"query_close"}
//!      (query, query_open, query_in_txn, txn_get and the searches take
//!      "vector_encoding"?: "list" | "f32" | "f16": vectors as base64 binary)
//!   -> {"op":"search_vector","table":...,"column":...,"vector":[...],...}
//!   -> {"op":"checkpoint"} | {"op":"compact"} | {"op":"ping"}
//!   -> {"op":"backup","name":"...","verify"?:true}   (needs --backup-dir)
//!   <- {"ok":true,"result":...}
//!   <- {"ok":false,"code":N,"error":"..."}
//!
//! A request may carry an `"id"`; the response echoes it. Clients that can
//! time out MUST send ids and verify them: a late response would otherwise be
//! consumed by the next request. Codes 1..=18 are the engine's
//! (`Error::code()`); 20 is authentication and 21 is the transaction deadline
//! (rolled back, safe to retry as a whole). Code 17 (`CommitUnknown`) and a
//! connection lost after `commit` was sent both describe writes that MAY be
//! published: verify before retrying, never retry blindly.
//!
//! Transport and trust. A Unix socket is authenticated by filesystem
//! permissions, so its connections start trusted. A TCP port is reachable by
//! anyone who can route to it, so it requires a shared token and every request
//! before a successful `auth` is refused. The protocol is **not encrypted**:
//! run TCP over a loopback bind, a private network, an SSH tunnel or a VPN, and
//! treat the token as a credential that travels in cleartext otherwise.

use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use elitesql_core::jsonio::VectorEncoding;
use elitesql_core::{jsonio, Db, Error, QueryCursor, QueryOutput, Record, Txn, Value};
use serde_json::{json, Value as J};

/// Protocol-level error code for authentication, outside the engine's range
/// (`Error::code()` currently returns 1..=18) so clients can tell them apart.
const AUTH_ERROR_CODE: u32 = 20;
/// Protocol-level code for a transaction that outlived the sidecar deadline:
/// it was rolled back and nothing it staged is published. Distinct from the
/// engine's `InvalidArgument` (8) so a client can retry the whole unit.
pub(crate) const TXN_EXPIRED_ERROR_CODE: u32 = 21;
/// The connection limit is reached; nothing was executed, so retrying later
/// is safe.
const SERVER_BUSY_ERROR_CODE: u32 = 22;
const SIDECAR_TXN_TIMEOUT: Duration = Duration::from_secs(30);
const SIDECAR_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(250);
const ACCEPT_POLL_MS: i32 = 100;
const MAX_REQUEST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_BUFFERED_ROWS: usize = 10_000;
const DEFAULT_CURSOR_ROWS: usize = 512;
const MAX_CURSOR_ROWS: usize = 4_096;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Connection handlers that panicked since startup (`health` and `stats`).
/// A panic closes only its own connection; the engine fences writes if it
/// interrupted an operation holding an engine lock.
static HANDLER_PANICS: AtomicU64 = AtomicU64::new(0);
/// Why the server is stopping with a failure (a fenced database with
/// `--exit-on-fence`). `serve` returns it as an error, so the
/// process exits non-zero and a supervisor restarts it; reopening the
/// database re-validates the WAL.
static FAILURE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn request_failure_shutdown(reason: String) {
    let mut failure = FAILURE.lock().unwrap_or_else(|poison| poison.into_inner());
    if failure.is_none() {
        eprintln!("elitesql serve: stopping: {reason}");
        *failure = Some(reason);
    }
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
}

#[cfg(unix)]
extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
}

#[cfg(unix)]
fn install_shutdown_handlers() {
    SHUTDOWN_REQUESTED.store(false, Ordering::Release);
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle_shutdown_signal as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        // Deliberately omit SA_RESTART so blocking syscalls wake up on signal.
        action.sa_flags = 0;
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}

#[cfg(not(unix))]
fn install_shutdown_handlers() {
    SHUTDOWN_REQUESTED.store(false, Ordering::Release);
}

fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Acquire)
}

struct SidecarCursor<'db> {
    cursor: QueryCursor<'db>,
    pending: Option<Vec<Value>>,
    /// Chosen at query_open; every query_next encodes (and sizes) rows with it.
    encoding: VectorEncoding,
}

struct ResponseBuffer {
    bytes: Vec<u8>,
    overflowed: bool,
}

impl ResponseBuffer {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(1024),
            overflowed: false,
        }
    }
}

impl Write for ResponseBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(bytes.len()) > MAX_RESPONSE_BYTES {
            self.overflowed = true;
            return Err(std::io::Error::other("sidecar response limit exceeded"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub struct ServeOptions {
    /// Unix socket path to bind, when serving locally.
    pub socket_path: Option<String>,
    /// `host:port` to bind, when serving over the network.
    pub tcp: Option<String>,
    /// Shared secret. Required for TCP, ignored for a Unix socket.
    pub token: Option<String>,
    /// Upper bound on concurrent connections, since each one costs a thread.
    pub max_connections: usize,
    /// Stop with a failure as soon as the database fences writes (after a
    /// failed WAL sync or an internal panic), so a supervisor restarts the
    /// process and the reopen re-validates the WAL. Without it the server
    /// keeps answering reads and reports `writable: false` in `health`.
    pub exit_on_fence: bool,
    /// Close a connection with no transaction or cursor after this long
    /// without a request. `None` keeps idle connections open.
    pub idle_timeout: Option<Duration>,
    /// How long a transaction or cursor may wait for its next request
    /// before it is rolled back (the connection stays open and the next
    /// request is answered with code 21).
    pub txn_timeout: Duration,
    /// Directory where the `backup` op may write. `None` disables the op:
    /// a client must never choose an arbitrary path for the server to write.
    pub backup_dir: Option<PathBuf>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        ServeOptions {
            socket_path: None,
            tcp: None,
            token: None,
            max_connections: 128,
            exit_on_fence: false,
            idle_timeout: None,
            txn_timeout: SIDECAR_TXN_TIMEOUT,
            backup_dir: None,
        }
    }
}

/// What one connection needs to know about the server's limits.
#[derive(Clone)]
struct ConnConfig {
    txn_timeout: Duration,
    auth_timeout: Duration,
    idle_timeout: Option<Duration>,
    exit_on_fence: bool,
    backup_dir: Option<Arc<Path>>,
}

impl ConnConfig {
    fn from_options(options: &ServeOptions) -> Self {
        ConnConfig {
            txn_timeout: options.txn_timeout,
            auth_timeout: SIDECAR_AUTH_TIMEOUT,
            idle_timeout: options.idle_timeout,
            exit_on_fence: options.exit_on_fence,
            backup_dir: options.backup_dir.as_deref().map(Arc::from),
        }
    }
}

/// Whether a connection still has to prove who it is.
#[derive(Clone)]
enum Auth {
    /// Unix socket: the filesystem already decided who may connect.
    Trusted,
    Token(Arc<String>),
}

/// Compares in time independent of how many leading bytes match, so a caller
/// cannot discover the token one byte at a time.
fn token_matches(expected: &str, supplied: &str) -> bool {
    let (a, b) = (expected.as_bytes(), supplied.as_bytes());
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

/// The two listeners differ only in how a connection is duplicated for the
/// reader half, so the serving loop is written once over this.
trait Stream: Read + Write + Send + Sized + 'static {
    fn duplicate(&self) -> std::io::Result<Self>;
    fn peer(&self) -> String;
    fn set_nonblocking(&self, nonblocking: bool) -> std::io::Result<()>;
    fn set_timeouts(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    fn set_read_timeout_only(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    fn set_write_timeout_only(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    fn shutdown_write(&self) -> std::io::Result<()>;
}

impl Stream for UnixStream {
    fn duplicate(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
    fn peer(&self) -> String {
        "unix".into()
    }
    fn set_nonblocking(&self, nonblocking: bool) -> std::io::Result<()> {
        UnixStream::set_nonblocking(self, nonblocking)
    }
    fn set_timeouts(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_read_timeout(timeout)?;
        self.set_write_timeout(timeout)
    }
    fn set_read_timeout_only(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_read_timeout(timeout)
    }
    fn set_write_timeout_only(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_write_timeout(timeout)
    }
    fn shutdown_write(&self) -> std::io::Result<()> {
        self.shutdown(std::net::Shutdown::Write)
    }
}

impl Stream for TcpStream {
    fn duplicate(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
    fn peer(&self) -> String {
        self.peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| "tcp".into())
    }
    fn set_nonblocking(&self, nonblocking: bool) -> std::io::Result<()> {
        TcpStream::set_nonblocking(self, nonblocking)
    }
    fn set_timeouts(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_read_timeout(timeout)?;
        self.set_write_timeout(timeout)
    }
    fn set_read_timeout_only(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_read_timeout(timeout)
    }
    fn set_write_timeout_only(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_write_timeout(timeout)
    }
    fn shutdown_write(&self) -> std::io::Result<()> {
        self.shutdown(std::net::Shutdown::Write)
    }
}

trait Listener {
    type Conn: Stream;
    fn poll_accept(&self, timeout_ms: i32) -> std::io::Result<Option<Self::Conn>>;
}

#[cfg(unix)]
fn poll_readable(fd: std::os::fd::RawFd, timeout_ms: i32) -> std::io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(err);
    }
    Ok(rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0)
}

impl Listener for UnixListener {
    type Conn = UnixStream;
    fn poll_accept(&self, timeout_ms: i32) -> std::io::Result<Option<UnixStream>> {
        #[cfg(unix)]
        if !poll_readable(self.as_raw_fd(), timeout_ms)? {
            return Ok(None);
        }
        match self.accept() {
            Ok((stream, _)) => Ok(Some(stream)),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Ok(None),
            Err(err) => Err(err),
        }
    }
}

impl Listener for TcpListener {
    type Conn = TcpStream;
    fn poll_accept(&self, timeout_ms: i32) -> std::io::Result<Option<TcpStream>> {
        #[cfg(unix)]
        if !poll_readable(self.as_raw_fd(), timeout_ms)? {
            return Ok(None);
        }
        match self.accept() {
            Ok((stream, _)) => {
                // Responses are written whole; Nagle plus delayed ACK would
                // hold the tail of a large one for tens of milliseconds.
                let _ = stream.set_nodelay(true);
                // A peer that vanished (host crash, NAT drop) is eventually
                // detected instead of holding a slot and its thread forever.
                set_keepalive(&stream);
                Ok(Some(stream))
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Ok(None),
            Err(err) => Err(err),
        }
    }
}

fn set_keepalive(stream: &TcpStream) {
    #[cfg(unix)]
    {
        let on: libc::c_int = 1;
        // SAFETY: valid socket descriptor and a c_int option value.
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_KEEPALIVE,
                &on as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

/// Each connection holds two descriptors (its socket and the duplicate the
/// reader uses). Make sure the limit allows `max` of them plus the
/// database's own files, raising the soft limit when the hard one allows;
/// otherwise lower `max`, because running out of descriptors makes accept
/// fail for everyone.
// `rlim_t` is 64-bit here but 32-bit on some targets: keep the conversions.
#[allow(clippy::useless_conversion)]
fn descriptor_capped_connections(max: usize) -> usize {
    const RESERVED: u64 = 256;
    #[cfg(unix)]
    {
        let wanted = (max as u64).saturating_mul(2).saturating_add(RESERVED);
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid out pointer.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return max;
        }
        if u64::from(limit.rlim_cur) < wanted {
            let raised = libc::rlimit {
                rlim_cur: wanted.min(u64::from(limit.rlim_max)) as libc::rlim_t,
                rlim_max: limit.rlim_max,
            };
            // SAFETY: valid in pointer.
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
                limit.rlim_cur = raised.rlim_cur;
            }
        }
        let current = u64::from(limit.rlim_cur);
        if current < wanted {
            let capped = (current.saturating_sub(RESERVED) / 2).max(1) as usize;
            eprintln!(
                "warning: the descriptor limit ({current}) is too low for {max} connections; \
                 serving at most {capped}. Raise `ulimit -n` to allow more."
            );
            return capped.min(max);
        }
        max
    }
    #[cfg(not(unix))]
    max
}

pub fn serve(db: Db, options: ServeOptions) -> Result<(), String> {
    install_shutdown_handlers();
    *FAILURE.lock().unwrap_or_else(|poison| poison.into_inner()) = None;
    HANDLER_PANICS.store(0, Ordering::Release);
    let mut options = options;
    options.max_connections = descriptor_capped_connections(options.max_connections.max(1));
    if let Some(dir) = options.backup_dir.take() {
        options.backup_dir = Some(checked_backup_dir(&dir)?);
    }
    let db = Arc::new(db);
    let live = Arc::new(AtomicUsize::new(0));
    let result = match (&options.socket_path, &options.tcp) {
        (Some(path), None) => serve_unix(Arc::clone(&db), path, &options, Arc::clone(&live)),
        (None, Some(addr)) => serve_tcp(Arc::clone(&db), addr, &options, Arc::clone(&live)),
        (Some(_), Some(_)) => Err("choose one transport: a socket path or --tcp, not both".into()),
        (None, None) => Err("serve needs a socket path or --tcp <host:port>".into()),
    };
    drain_and_close(db, &live);
    result?;
    match FAILURE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take()
    {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
}

/// The backup directory must exist when the server starts: creating it
/// silently would hide a mistyped path until the first backup is needed.
fn checked_backup_dir(dir: &Path) -> Result<PathBuf, String> {
    let resolved =
        std::fs::canonicalize(dir).map_err(|e| format!("--backup-dir {}: {e}", dir.display()))?;
    if !resolved.is_dir() {
        return Err(format!("--backup-dir {} is not a directory", dir.display()));
    }
    Ok(resolved)
}

fn drain_and_close(db: Arc<Db>, live: &AtomicUsize) {
    let deadline = Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    while live.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let remaining = live.load(Ordering::Acquire);
    if remaining > 0 {
        eprintln!(
            "elitesql serve: {remaining} connection(s) still active after drain timeout; checkpointing before exit"
        );
        let _ = db.checkpoint();
    } else if let Ok(owned) = Arc::try_unwrap(db) {
        // Explicit drop flushes WAL and consolidates derived indexes cleanly.
        drop(owned);
    }
}

fn serve_unix(
    db: Arc<Db>,
    socket_path: &str,
    options: &ServeOptions,
    live: Arc<AtomicUsize>,
) -> Result<(), String> {
    // Remove only a provably stale Unix socket. Never unlink a regular file or
    // steal the pathname of a listener that is still accepting connections.
    if let Ok(metadata) = std::fs::symlink_metadata(socket_path) {
        if !metadata.file_type().is_socket() {
            return Err(format!(
                "refusing to remove non-socket path at {socket_path}"
            ));
        }
        if UnixStream::connect(socket_path).is_ok() {
            return Err(format!("socket {socket_path} is already in use"));
        }
        std::fs::remove_file(socket_path)
            .map_err(|e| format!("cannot remove stale socket: {e}"))?;
    }
    let listener =
        UnixListener::bind(socket_path).map_err(|e| format!("cannot bind {socket_path}: {e}"))?;
    let _ = listener.set_nonblocking(true);
    eprintln!("elitesql serve: listening on {socket_path}");
    accept_loop(&listener, db, Auth::Trusted, options, live);
    drop(listener);
    let _ = std::fs::remove_file(socket_path);
    Ok(())
}

fn serve_tcp(
    db: Arc<Db>,
    addr: &str,
    options: &ServeOptions,
    live: Arc<AtomicUsize>,
) -> Result<(), String> {
    // A reachable port with no credential would publish the database to
    // everyone who can route to it, so this is refused rather than warned about.
    let Some(token) = options.token.clone() else {
        return Err(
            "--tcp requires a token: set ELITESQL_TOKEN or pass --token-file <path>".into(),
        );
    };
    if token.trim().is_empty() {
        return Err("the token is empty; refusing to serve TCP without a credential".into());
    }
    let listener = TcpListener::bind(addr).map_err(|e| format!("cannot bind {addr}: {e}"))?;
    let _ = listener.set_nonblocking(true);
    let local = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| addr.to_string());
    eprintln!("elitesql serve: listening on tcp://{local}");
    if !is_loopback(&listener) {
        eprintln!(
            "warning: {local} is not loopback and the protocol is not encrypted. \
             Put it behind an SSH tunnel, a VPN or a private network."
        );
    }
    accept_loop(&listener, db, Auth::Token(Arc::new(token)), options, live);
    Ok(())
}

fn is_loopback(listener: &TcpListener) -> bool {
    listener
        .local_addr()
        .map(|addr| addr.ip().is_loopback())
        .unwrap_or(false)
}

fn accept_loop<L: Listener>(
    listener: &L,
    db: Arc<Db>,
    auth: Auth,
    options: &ServeOptions,
    live: Arc<AtomicUsize>,
) {
    let max = options.max_connections.max(1);
    let config = ConnConfig::from_options(options);
    let mut last_accept_error: Option<Instant> = None;
    while !shutdown_requested() {
        // Also with no traffic: background maintenance can fence writes too.
        if config.exit_on_fence {
            if let Some(reason) = db.write_fence() {
                request_failure_shutdown(format!("database writes are fenced: {reason}"));
                break;
            }
        }
        match listener.poll_accept(ACCEPT_POLL_MS) {
            Ok(None) => continue,
            Ok(Some(stream)) => {
                // On BSD/macOS an accepted socket may inherit O_NONBLOCK from
                // the non-blocking listener; switch back to blocking I/O.
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                // Each connection costs a thread, so an unbounded accept loop
                // would let anyone who can reach the port exhaust the process.
                if live.load(Ordering::Relaxed) >= max {
                    refuse_busy(stream, &format!("too many connections (limit {max})"));
                    continue;
                }
                let slot = LiveSlot::take(&live);
                let db = db.clone();
                let auth = auth.clone();
                let config = config.clone();
                let spawned = std::thread::Builder::new()
                    .name("elitesql-conn".into())
                    .spawn(move || {
                        let _slot = slot;
                        let outcome =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                handle_connection_with(db.clone(), stream, auth, config.clone())
                            }));
                        if let Err(panic) = outcome {
                            contain_handler_panic(&db, &config, panic.as_ref());
                        }
                    });
                if let Err(error) = spawned {
                    // The closure (and its slot and stream) were dropped.
                    eprintln!("cannot start a connection thread: {error}");
                }
            }
            Err(error) => {
                // EMFILE/ENFILE leave the pending connection queued, so the
                // listener stays readable: back off instead of spinning, and
                // log at most once a second.
                if last_accept_error.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                    eprintln!("accept error: {error}");
                    last_accept_error = Some(Instant::now());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    eprintln!("elitesql serve: shutdown requested, draining connections");
}

/// A panicking handler loses only its own connection (its stream, and any
/// transaction or cursor it held, were dropped while unwinding). The engine
/// fences writes when the panic interrupted an operation holding one of its
/// locks; `--exit-on-fence` then stops the server so a supervisor reopens it.
fn contain_handler_panic(db: &Db, config: &ConnConfig, panic: &(dyn std::any::Any + Send)) {
    let message = panic
        .downcast_ref::<&str>()
        .map(|m| (*m).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".into());
    let total = HANDLER_PANICS.fetch_add(1, Ordering::AcqRel) + 1;
    let fence = db.write_fence();
    eprintln!(
        "elitesql serve: a connection handler panicked ({total} since start), \
         closing that connection: {message}{}",
        match &fence {
            Some(reason) => format!("; database writes are fenced: {reason}"),
            None => String::new(),
        }
    );
    if config.exit_on_fence {
        if let Some(reason) = fence {
            request_failure_shutdown(format!("database writes are fenced: {reason}"));
        }
    }
}

/// Counts one live connection for as long as it is held, even if its
/// handler panics.
struct LiveSlot(Arc<AtomicUsize>);

impl LiveSlot {
    fn take(live: &Arc<AtomicUsize>) -> Self {
        live.fetch_add(1, Ordering::AcqRel);
        LiveSlot(live.clone())
    }
}

impl Drop for LiveSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

const REFUSAL_DRAIN: Duration = Duration::from_millis(200);

/// Tells a client the server is busy, without an `id`: it is not an answer
/// to any request. Runs on the accept thread, so its total time is bounded.
fn refuse_busy<S: Stream>(mut stream: S, message: &str) {
    let refusal = json!({
        "ok": false,
        "code": SERVER_BUSY_ERROR_CODE,
        "error": message,
    });
    let _ = stream.set_timeouts(Some(REFUSAL_DRAIN));
    let _ = writeln!(stream, "{refusal}");
    let _ = stream.flush();
    eprintln!("refused {}: {message}", stream.peer());
    // Closing a TCP socket with unread input makes the kernel send RST, and a
    // client that already wrote its first request would then see "connection
    // reset" instead of this refusal. Announce the close and drain what the
    // client sent, for a bounded total time (a client trickling bytes must
    // not hold the accept loop).
    let _ = stream.shutdown_write();
    let deadline = Instant::now() + REFUSAL_DRAIN;
    let mut sink = [0u8; 4096];
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stream.set_timeouts(Some(remaining)).is_err() {
            break;
        }
        match stream.read(&mut sink) {
            Ok(n) if n > 0 => {}
            _ => break,
        }
    }
}

#[cfg(test)]
fn handle_connection<S: Stream>(db: Arc<Db>, stream: S, auth: Auth) {
    handle_connection_with_timeouts(db, stream, auth, SIDECAR_TXN_TIMEOUT, SIDECAR_AUTH_TIMEOUT)
}

#[cfg(test)]
fn handle_connection_with_timeout<S: Stream>(
    db: Arc<Db>,
    stream: S,
    auth: Auth,
    idle_timeout: Duration,
) {
    handle_connection_with_timeouts(db, stream, auth, idle_timeout, SIDECAR_AUTH_TIMEOUT)
}

#[cfg(test)]
fn handle_connection_with_timeouts<S: Stream>(
    db: Arc<Db>,
    stream: S,
    auth: Auth,
    txn_timeout: Duration,
    auth_timeout: Duration,
) {
    handle_connection_with(
        db,
        stream,
        auth,
        ConnConfig {
            txn_timeout,
            auth_timeout,
            idle_timeout: None,
            exit_on_fence: false,
            backup_dir: None,
        },
    )
}

/// The ops that belong to an open transaction or cursor: after the server
/// rolled one back for inactivity, the next of these is answered with 21.
fn is_session_op(op: &str) -> bool {
    matches!(
        op,
        "query_in_txn"
            | "txn_insert"
            | "txn_get"
            | "txn_update"
            | "txn_delete"
            | "commit"
            | "rollback"
            | "query_next"
            | "query_close"
    )
}

fn expired_response(line: &str, what: &str) -> J {
    let id = serde_json::from_str::<J>(line)
        .ok()
        .and_then(|request| request.get("id").cloned());
    let mut response = json!({
        "ok": false,
        "code": TXN_EXPIRED_ERROR_CODE,
        "error": format!("the {what} waited too long for its next request and was rolled back; nothing it staged was published"),
    });
    if let (Some(id), Some(object)) = (id, response.as_object_mut()) {
        object.insert("id".into(), id);
    }
    response
}

fn handle_connection_with<S: Stream>(db: Arc<Db>, stream: S, auth: Auth, config: ConnConfig) {
    let idle_timeout = config.txn_timeout;
    let auth_timeout = config.auth_timeout;
    if stream.set_timeouts(None).is_err() {
        return;
    }
    let mut reader = BufReader::new(match stream.duplicate() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut writer = BufWriter::new(stream);
    let mut authenticated = matches!(auth, Auth::Trusted);
    let auth_deadline = (!authenticated).then(|| Instant::now() + auth_timeout);
    let mut txn = None;
    let mut cursor = None;
    // The socket timeouts in force, `None` when unknown. The read and write
    // halves share one socket, so these are its two options; each is set only
    // when the wanted value changes instead of twice per request (four
    // `setsockopt` calls that were about as costly as decoding the rows).
    let mut read_timeout: Option<Option<Duration>> = Some(None);
    let mut write_timeout: Option<Option<Duration>> = Some(None);
    // Set when an idle transaction or cursor was rolled back: the next
    // request that belongs to it is answered with code 21.
    let mut expired: Option<&'static str> = None;
    loop {
        if shutdown_requested() && txn.is_none() && cursor.is_none() {
            return;
        }
        let in_session = txn.is_some() || cursor.is_some();
        let active_timeout = if in_session {
            Some(idle_timeout)
        } else {
            config.idle_timeout.filter(|_| authenticated)
        };
        let wanted = Some(match active_timeout {
            Some(limit) => limit.min(SHUTDOWN_POLL_INTERVAL),
            None => SHUTDOWN_POLL_INTERVAL,
        });
        if read_timeout != Some(wanted) {
            if reader.get_ref().set_read_timeout_only(wanted).is_err() {
                return;
            }
            read_timeout = Some(wanted);
        }
        let deadline = auth_deadline.filter(|_| !authenticated);
        let txn_deadline = active_timeout.map(|limit| Instant::now() + limit);
        if deadline.is_some() {
            // The deadline path sets both options as it reads.
            read_timeout = None;
            write_timeout = None;
        }
        let (read, line) = match read_request_line(&mut reader, deadline, txn_deadline) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut && in_session => {
                // Roll back by drop and keep the connection: closing it made
                // the client lose its connection and hid the retryable 21.
                expired = Some(if txn.is_some() {
                    "transaction"
                } else {
                    "cursor"
                });
                cursor.take();
                txn.take();
                continue;
            }
            Err(_) => return, // idle/disconnect; a transaction rolls back by drop
        };
        if read == 0 {
            return;
        }
        if read as u64 > MAX_REQUEST_BYTES || !line.ends_with('\n') {
            let response = json!({
                "ok": false,
                "code": 8,
                "error": format!("request exceeds the {MAX_REQUEST_BYTES}-byte line limit"),
            });
            let _ = writeln!(writer, "{response}");
            let _ = writer.flush();
            return;
        }
        if line.trim().is_empty() {
            continue;
        }
        let response = match expired.take() {
            Some(what)
                if serde_json::from_str::<J>(&line)
                    .ok()
                    .is_some_and(|request| {
                        request
                            .get("op")
                            .and_then(|op| op.as_str())
                            .is_some_and(is_session_op)
                    }) =>
            {
                expired_response(&line, what)
            }
            _ => dispatch_with_txn(
                &db,
                &line,
                &auth,
                &mut authenticated,
                &mut txn,
                &mut cursor,
                config.backup_dir.as_deref(),
            ),
        };
        if authenticated && write_timeout != Some(Some(idle_timeout)) {
            if writer
                .get_ref()
                .set_write_timeout_only(Some(idle_timeout))
                .is_err()
            {
                return;
            }
            write_timeout = Some(Some(idle_timeout));
        }
        let mut response = bounded_response_bytes(&response);
        // One write: a separate newline segment would wait for the peer's
        // delayed ACK under Nagle.
        response.push(b'\n');
        if writer.write_all(&response).is_err() || writer.flush().is_err() {
            return;
        }
        if config.exit_on_fence {
            if let Some(reason) = db.write_fence() {
                request_failure_shutdown(format!("database writes are fenced: {reason}"));
            }
        }
    }
}

fn bounded_response_bytes(response: &J) -> Vec<u8> {
    let mut encoded = ResponseBuffer::new();
    match serde_json::to_writer(&mut encoded, response) {
        Ok(()) => return encoded.bytes,
        Err(error) if !encoded.overflowed => {
            return serde_json::to_vec(&json!({
                "ok": false,
                "code": 8,
                "error": format!("cannot encode response: {error}"),
            }))
            .expect("static error response is valid JSON");
        }
        Err(_) => {}
    }
    let mut replacement = json!({
        "ok": false,
        "code": 8,
        "error": format!(
            "response exceeds the {MAX_RESPONSE_BYTES}-byte limit; use query_open/query_next"
        ),
    });
    if let (Some(id), Some(object)) = (response.get("id"), replacement.as_object_mut()) {
        object.insert("id".into(), id.clone());
    }
    serde_json::to_vec(&replacement).expect("static error response is valid JSON")
}

fn open_query_cursor<'db>(
    db: &'db Db,
    sql: &str,
    params: Option<&J>,
) -> Result<QueryCursor<'db>, Error> {
    match params {
        None | Some(J::Null) => db.query_cursor(sql),
        Some(J::Array(values)) => {
            let values = values
                .iter()
                .map(jsonio::json_to_value)
                .collect::<Result<Vec<_>, _>>()?;
            db.query_cursor_params(sql, &values)
        }
        Some(J::Object(values)) => {
            let values = values
                .iter()
                .map(|(name, value)| Ok((name.clone(), jsonio::json_to_value(value)?)))
                .collect::<Result<Record, Error>>()?;
            db.query_cursor_named_params(sql, &values)
        }
        Some(_) => Err(Error::InvalidArgument(
            "SQL parameters must be a JSON array, object, or null".into(),
        )),
    }
}

/// Keep the compatibility `query` operation bounded for the naturally
/// streaming SELECT subset. Complex SELECTs still use the spill-capable core
/// executor, but their final caller-owned result is rejected before JSON
/// duplication when it exceeds the sidecar row budget.
fn sidecar_query(db: &Db, sql: &str, params: Option<&J>) -> Result<QueryOutput, Error> {
    if let Ok(mut cursor) = open_query_cursor(db, sql, params) {
        let columns = cursor.columns().to_vec();
        let rows = cursor.next_batch(MAX_BUFFERED_ROWS + 1)?;
        if rows.len() > MAX_BUFFERED_ROWS {
            return Err(Error::MemoryLimit(format!(
                "buffered query exceeds {MAX_BUFFERED_ROWS} rows; use query_open/query_next"
            )));
        }
        return Ok(QueryOutput::Rows { columns, rows });
    }

    let output = jsonio::query_with_params_json_bounded(db, sql, params, MAX_BUFFERED_ROWS + 1)?;
    if matches!(&output, QueryOutput::Rows { rows, .. } if rows.len() > MAX_BUFFERED_ROWS) {
        return Err(Error::MemoryLimit(format!(
            "buffered query exceeds {MAX_BUFFERED_ROWS} rows; add LIMIT or use query_open/query_next"
        )));
    }
    Ok(output)
}

fn sidecar_cursor_next(
    active: &mut SidecarCursor<'_>,
    max_rows: usize,
    byte_budget: usize,
) -> Result<(Vec<Vec<Value>>, bool), Error> {
    let mut rows = Vec::with_capacity(max_rows);
    let mut bytes = 2usize; // outer row array
    loop {
        let next = active
            .pending
            .take()
            .map(Ok)
            .or_else(|| active.cursor.next());
        match next {
            Some(Ok(row)) => {
                let encoded = rows_to_json(std::slice::from_ref(&row), active.encoding);
                let row_bytes = serde_json::to_vec(&encoded[0])
                    .expect("JSON values serialize")
                    .len();
                let next_bytes = bytes
                    .saturating_add(row_bytes)
                    .saturating_add(usize::from(!rows.is_empty()));
                if rows.len() == max_rows || next_bytes > byte_budget {
                    active.pending = Some(row);
                    if rows.is_empty() {
                        return Err(Error::MemoryLimit("one cursor row exceeds the response byte limit; row retained until close or retry".into()));
                    }
                    return Ok((rows, false));
                }
                bytes = next_bytes;
                rows.push(row);
            }
            Some(Err(error)) => return Err(error),
            None => return Ok((rows, true)),
        }
    }
}

fn rows_to_json(rows: &[Vec<Value>], encoding: VectorEncoding) -> Vec<Vec<J>> {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|v| jsonio::value_to_json_with(v, encoding))
                .collect()
        })
        .collect()
}

/// Read one protocol line while enforcing both the frame size and an optional
/// absolute deadline. Recomputing the socket timeout after every buffered
/// chunk prevents a peer from keeping an unauthenticated slot alive by
/// sending one byte just before each ordinary read timeout.
/// A deadline that passes with nothing read is a plain timeout: the caller
/// expires the transaction and keeps the connection. Mid-line, the rest of
/// that line would later be parsed as a request of its own, so the error
/// then ends the connection instead.
fn partial_line_or(bytes: &[u8], idle: &str) -> std::io::Error {
    if bytes.is_empty() {
        std::io::Error::new(std::io::ErrorKind::TimedOut, idle.to_owned())
    } else {
        std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "request line not completed before the deadline",
        )
    }
}

fn read_request_line<S: Stream>(
    reader: &mut BufReader<S>,
    deadline: Option<Instant>,
    txn_deadline: Option<Instant>,
) -> std::io::Result<(usize, String)> {
    let mut bytes = Vec::new();
    loop {
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "authentication deadline expired",
                ));
            }
            reader
                .get_ref()
                .set_timeouts(Some(remaining.min(SHUTDOWN_POLL_INTERVAL)))?;
        }
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                if let Some(limit) = txn_deadline {
                    if Instant::now() >= limit {
                        return Err(partial_line_or(&bytes, "transaction idle timeout expired"));
                    }
                }
                if shutdown_requested() && bytes.is_empty() {
                    return Ok((0, String::new()));
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            break;
        }
        let through_newline = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|position| position + 1);
        let wanted = through_newline.unwrap_or(available.len());
        let capacity = (MAX_REQUEST_BYTES as usize + 1).saturating_sub(bytes.len());
        let consumed = wanted.min(capacity);
        bytes.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        // A peer trickling a line byte by byte never hits a read timeout;
        // hold it to the same deadline as an idle one.
        if txn_deadline.is_some_and(|limit| Instant::now() >= limit) && through_newline.is_none() {
            return Err(partial_line_or(&bytes, "transaction idle timeout expired"));
        }
        if through_newline.is_some_and(|wanted| consumed == wanted)
            || bytes.len() > MAX_REQUEST_BYTES as usize
        {
            break;
        }
    }
    let read = bytes.len();
    let line = String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok((read, line))
}

/// Applies the connection's auth state, then runs the request. Everything
/// before a successful `auth` on an untrusted transport is refused, so no
/// unauthenticated caller reaches the engine — not even `ping`.
#[cfg(test)]
fn dispatch(db: &Db, line: &str, auth: &Auth, authenticated: &mut bool) -> J {
    let mut txn = None;
    let mut cursor = None;
    dispatch_with_txn(db, line, auth, authenticated, &mut txn, &mut cursor, None)
}

fn dispatch_with_txn<'db>(
    db: &'db Db,
    line: &str,
    auth: &Auth,
    authenticated: &mut bool,
    txn: &mut Option<Txn>,
    cursor: &mut Option<SidecarCursor<'db>>,
    backup_dir: Option<&Path>,
) -> J {
    let request: J = match serde_json::from_str(line) {
        Ok(j) => j,
        Err(e) => return json!({"ok": false, "code": 8, "error": format!("bad request json: {e}")}),
    };
    let id = request.get("id").cloned();
    let op = request
        .get("op")
        .and_then(|o| o.as_str())
        .unwrap_or_default();

    let auth_response = |ok: bool, message: &str| {
        let mut response = if ok {
            json!({"ok": true, "result": true})
        } else {
            json!({"ok": false, "code": AUTH_ERROR_CODE, "error": message})
        };
        if let (Some(id), Some(obj)) = (id.clone(), response.as_object_mut()) {
            obj.insert("id".into(), id);
        }
        response
    };

    if op == "auth" {
        let Auth::Token(expected) = auth else {
            // Answering "ok" would let a client believe it authenticated
            // against something. Say plainly that this transport has no token.
            return auth_response(false, "this connection does not use token auth");
        };
        let supplied = request.get("token").and_then(|t| t.as_str()).unwrap_or("");
        if token_matches(expected, supplied) {
            *authenticated = true;
            return auth_response(true, "");
        }
        // Do not distinguish "missing" from "wrong": both are one message.
        return auth_response(false, "invalid token");
    }

    if !*authenticated {
        return auth_response(
            false,
            "authentication required: send {\"op\":\"auth\",\"token\":...} first",
        );
    }
    handle_request(db, request, id, txn, cursor, backup_dir)
}

fn handle_request<'db>(
    db: &'db Db,
    request: J,
    id: Option<J>,
    txn: &mut Option<Txn>,
    cursor: &mut Option<SidecarCursor<'db>>,
    backup_dir: Option<&Path>,
) -> J {
    let op = request
        .get("op")
        .and_then(|o| o.as_str())
        .unwrap_or_default();
    let required_string = |key: &str| {
        request
            .get(key)
            .and_then(|value| value.as_str())
            .ok_or_else(|| Error::InvalidArgument(format!("missing '{key}'")))
    };
    if txn
        .as_ref()
        .is_some_and(|transaction| transaction.elapsed() > SIDECAR_TXN_TIMEOUT)
    {
        // Dropping Txn is rollback: no WAL entry has been published.
        txn.take();
        let mut response = json!({
            "ok": false,
            "code": TXN_EXPIRED_ERROR_CODE,
            "error": "transaction exceeded the 30 second sidecar deadline and was rolled back; nothing it staged was published"
        });
        if let (Some(id), Some(object)) = (id, response.as_object_mut()) {
            object.insert("id".into(), id);
        }
        return response;
    }
    let mut execute = || match op {
        "ping" => Ok(json!("pong")),
        // For supervisors: `ping` only proves the process answers. A fenced
        // database still answers reads but refuses every write until reopen.
        "health" => {
            let fence = db.write_fence();
            Ok(json!({
                "writable": fence.is_none(),
                "fenced": fence,
                "last_maintenance_error": db.last_maintenance_error(),
                "handler_panics": HANDLER_PANICS.load(Ordering::Acquire),
                "version": env!("CARGO_PKG_VERSION"),
            }))
        }
        #[cfg(feature = "fault-injection")]
        "__test_panic" => panic!("injected sidecar handler panic"),
        // Engine counters since open: commit-phase timings (microseconds) and
        // query-memory admission, for load tests and operators.
        "stats" => Ok(stats_json(db)),
        "query" if txn.is_some() => Err(Error::InvalidArgument(
            "an explicit transaction is active; use query_in_txn or commit/rollback".into(),
        )),
        "query" => match request.get("sql").and_then(|s| s.as_str()) {
            Some(sql) => VectorEncoding::from_request(&request).and_then(|encoding| {
                sidecar_query(db, sql, request.get("params"))
                    .map(|out| jsonio::output_to_json_with(&out, encoding))
            }),
            None => Err(elitesql_core::Error::InvalidArgument(
                "missing 'sql'".into(),
            )),
        },
        "query_open" if txn.is_some() => Err(Error::InvalidArgument(
            "query_open is not available inside an explicit transaction".into(),
        )),
        "query_open" if cursor.is_some() => Err(Error::InvalidArgument(
            "a streaming cursor is already active; close it before opening another".into(),
        )),
        "query_open" => (|| {
            let sql = required_string("sql")?;
            let encoding = VectorEncoding::from_request(&request)?;
            let opened = open_query_cursor(db, sql, request.get("params"))?;
            let columns = opened.columns().to_vec();
            *cursor = Some(SidecarCursor {
                cursor: opened,
                pending: None,
                encoding,
            });
            Ok(json!({"columns": columns}))
        })(),
        "query_next" => (|| {
            let requested = request
                .get("max_rows")
                .map(|value| {
                    value
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                        .ok_or_else(|| {
                            Error::InvalidArgument("max_rows must be a positive integer".into())
                        })
                })
                .transpose()?
                .unwrap_or(DEFAULT_CURSOR_ROWS);
            if requested == 0 || requested > MAX_CURSOR_ROWS {
                return Err(Error::InvalidArgument(format!(
                    "max_rows must be between 1 and {MAX_CURSOR_ROWS}"
                )));
            }
            let active = cursor
                .as_mut()
                .ok_or_else(|| Error::InvalidArgument("no active streaming cursor".into()))?;
            let mut envelope = json!({"ok": true, "result": {"rows": [], "done": false}});
            if let Some(id) = &id {
                envelope
                    .as_object_mut()
                    .unwrap()
                    .insert("id".into(), id.clone());
            }
            let overhead = serde_json::to_vec(&envelope)
                .expect("JSON envelope")
                .len()
                .saturating_sub(2);
            let (rows, done) = sidecar_cursor_next(
                active,
                requested,
                MAX_RESPONSE_BYTES.saturating_sub(overhead),
            )?;
            let encoding = active.encoding;
            if done {
                cursor.take();
            }
            Ok(json!({"rows": rows_to_json(&rows, encoding), "done": done}))
        })(),
        "query_close" => {
            let existed = cursor.take().is_some();
            Ok(json!(existed))
        }
        "search_vector" => jsonio::search_vector_json(db, &request),
        "create_vector_index" => jsonio::create_vector_index_json(db, &request),
        "search_text" => jsonio::search_text_json(db, &request),
        "create_text_index" => jsonio::create_text_index_json(db, &request),
        "search_hybrid" => jsonio::search_hybrid_json(db, &request),
        "begin" => {
            if cursor.is_some() {
                Err(Error::InvalidArgument(
                    "close the active streaming cursor before beginning a transaction".into(),
                ))
            } else if txn.is_some() {
                Err(Error::InvalidArgument(
                    "a transaction is already active on this connection".into(),
                ))
            } else {
                *txn = Some(db.begin());
                Ok(json!(true))
            }
        }
        "query_in_txn" => (|| {
            let sql = required_string("sql")?;
            let encoding = VectorEncoding::from_request(&request)?;
            let transaction = txn
                .as_mut()
                .ok_or_else(|| Error::InvalidArgument("no active transaction".into()))?;
            let output = jsonio::query_txn_with_params_json_bounded(
                transaction,
                sql,
                request.get("params"),
                MAX_BUFFERED_ROWS + 1,
            )?;
            if matches!(&output, QueryOutput::Rows { rows, .. } if rows.len() > MAX_BUFFERED_ROWS) {
                return Err(Error::MemoryLimit(format!(
                    "buffered transaction query exceeds {MAX_BUFFERED_ROWS} rows; add LIMIT"
                )));
            }
            Ok(jsonio::output_to_json_with(&output, encoding))
        })(),
        "txn_insert" => (|| {
            let table = required_string("table")?;
            let record = request
                .get("record")
                .ok_or_else(|| Error::InvalidArgument("missing 'record'".into()))?;
            let transaction = txn
                .as_mut()
                .ok_or_else(|| Error::InvalidArgument("no active transaction".into()))?;
            let id = transaction.insert(table, jsonio::json_to_record(record)?)?;
            let inserted = transaction
                .get(table, &id)?
                .expect("staged insert is visible in its transaction");
            let encoding = VectorEncoding::from_request(&request)?;
            Ok(json!({"id": id, "record": jsonio::record_to_json_with(&inserted, encoding)}))
        })(),
        "txn_get" => (|| {
            let transaction = txn
                .as_mut()
                .ok_or_else(|| Error::InvalidArgument("no active transaction".into()))?;
            let encoding = VectorEncoding::from_request(&request)?;
            let record = transaction.get(required_string("table")?, required_string("id")?)?;
            Ok(json!({"record": record.as_ref().map(|r| jsonio::record_to_json_with(r, encoding))}))
        })(),
        "txn_update" => (|| {
            let patch = request
                .get("patch")
                .ok_or_else(|| Error::InvalidArgument("missing 'patch'".into()))?;
            txn.as_mut()
                .ok_or_else(|| Error::InvalidArgument("no active transaction".into()))?
                .update(
                    required_string("table")?,
                    required_string("id")?,
                    jsonio::json_to_record(patch)?,
                )?;
            Ok(json!(true))
        })(),
        "txn_delete" => (|| {
            let deleted = txn
                .as_mut()
                .ok_or_else(|| Error::InvalidArgument("no active transaction".into()))?
                .delete(required_string("table")?, required_string("id")?)?;
            Ok(json!(deleted))
        })(),
        "commit" => match txn.take() {
            Some(transaction) => transaction.commit().map(|version| json!(version)),
            None => Err(Error::InvalidArgument("no active transaction".into())),
        },
        "rollback" => match txn.take() {
            Some(transaction) => {
                transaction.rollback();
                Ok(json!(true))
            }
            None => Err(Error::InvalidArgument("no active transaction".into())),
        },
        "checkpoint" => db.checkpoint().map(|()| json!(true)),
        "compact" => db.compact().map(|()| json!(true)),
        "backup" if txn.is_some() || cursor.is_some() => Err(Error::InvalidArgument(
            "finish the open transaction or cursor before a backup".into(),
        )),
        "backup" => sidecar_backup(db, &request, backup_dir),
        other => Err(elitesql_core::Error::InvalidArgument(format!(
            "unknown op '{other}'"
        ))),
    };
    let result = if matches!(op, "query" | "query_open") {
        request
            .get("timeout_ms")
            .map(|value| {
                value.as_u64().ok_or_else(|| {
                    Error::InvalidArgument("timeout_ms must be an unsigned integer".into())
                })
            })
            .transpose()
            .and_then(|timeout| {
                elitesql_core::QueryControl::with_timeout(Duration::from_millis(
                    timeout.unwrap_or(30_000),
                ))
            })
            .and_then(|control| control.run(execute))
    } else {
        execute()
    };
    let mut response = match result {
        Ok(value) => json!({"ok": true, "result": value}),
        Err(e) => json!({"ok": false, "code": e.code(), "error": e.to_string()}),
    };
    if let (Some(id), Some(obj)) = (id, response.as_object_mut()) {
        obj.insert("id".into(), id);
    }
    response
}

/// Longest backup name accepted, well under every filesystem's limit even
/// with the `.<ulid>.partial` suffix the engine writes first.
const MAX_BACKUP_NAME: usize = 128;

/// `{"op":"backup","name":"...","verify"?:true}`: online backup of the served
/// database into `<--backup-dir>/<name>`, which must not exist. It is the
/// same snapshot-consistent copy as `Db::backup`, taken by the process that
/// owns the database, so it needs no downtime: other connections keep
/// reading and writing, only DDL waits until the copy ends. With `verify`
/// (default) the finished copy gets the offline check of `elitesql backup`;
/// a failed check answers CORRUPT and leaves the copy for inspection.
///
/// The client names the backup, never its path: the server writes only
/// inside the directory its operator chose with `--backup-dir`.
fn sidecar_backup(db: &Db, request: &J, backup_dir: Option<&Path>) -> Result<J, Error> {
    let dir = backup_dir.ok_or_else(|| {
        Error::InvalidArgument(
            "backups are disabled on this server; start it with --backup-dir <dir>".into(),
        )
    })?;
    let name = request
        .get("name")
        .and_then(|value| value.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'name'".into()))?;
    let plain = !name.is_empty()
        && name.len() <= MAX_BACKUP_NAME
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !plain {
        return Err(Error::InvalidArgument(format!(
            "backup name must be 1-{MAX_BACKUP_NAME} letters, digits, '-', '_' or '.', \
             not starting with '.'"
        )));
    }
    let verify = match request.get("verify") {
        None | Some(J::Null) => true,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| Error::InvalidArgument("verify must be true or false".into()))?,
    };
    let dst = dir.join(name);
    let report = db.backup(&dst)?;
    let warnings = if verify {
        let check = elitesql_core::check(&dst)?;
        if !check.is_ok() {
            return Err(Error::Corrupt(format!(
                "backup written to {} but failed verification: {}",
                dst.display(),
                check.errors.join("; ")
            )));
        }
        check.warnings
    } else {
        Vec::new()
    };
    Ok(json!({
        "path": dst.to_string_lossy(),
        "tables": report.tables,
        "records": report.records,
        "verified": verify,
        "warnings": warnings,
    }))
}

/// Cumulative engine counters as JSON (`{"op":"stats"}`). Durations are
/// reported in microseconds so clients can diff two snapshots.
fn stats_json(db: &Db) -> J {
    let m = db.maintenance_stats();
    let q = db.global_memory_stats();
    let us = |d: std::time::Duration| d.as_micros() as u64;
    let fence = db.write_fence();
    json!({
        "writable": fence.is_none(),
        "fenced": fence,
        "checkpoint_failures": m.checkpoint_failures,
        "maintenance_panics": m.maintenance_panics,
        "handler_panics": HANDLER_PANICS.load(Ordering::Acquire),
        "blob_gc_aborted": m.blob_gc_aborted,
        "commits": m.commits,
        "commit_time_us": us(m.commit_time),
        "commit_lock_wait_us": us(m.commit_lock_wait_time),
        "commit_lock_hold_us": us(m.commit_lock_hold_time),
        "commit_prepare_us": us(m.commit_prepare_time),
        "commit_locked_prepare_us": us(m.commit_locked_prepare_time),
        "commit_validation_us": us(m.commit_phase_validation_time),
        "commit_wal_append_us": us(m.commit_wal_append_time),
        "commit_sync_wait_us": us(m.commit_phase_sync_wait_time),
        "commit_apply_us": us(m.commit_apply_time),
        "commit_state_write_wait_us": us(m.commit_state_write_wait_time),
        "commit_maintenance_wait_us": us(m.commit_phase_maintenance_wait_time),
        "wal_syncs": m.wal_syncs,
        "wal_sync_time_us": us(m.wal_sync_time),
        "wal_appended_bytes": m.wal_appended_bytes,
        "grouped_commits": m.grouped_commits,
        "coordinated_batches": m.coordinated_batches,
        "coordinated_commits": m.coordinated_commits,
        "coordinator_handoffs": m.coordinator_handoffs,
        "coordinator_handoff_us": us(m.coordinator_handoff_time),
        "delta_rebased_rows": m.delta_rebased_rows,
        "point_read_throttles": m.point_read_throttles,
        "checkpoints": m.checkpoints,
        "query_in_use_bytes": q.query_in_use_bytes,
        "query_peak_bytes": q.query_peak_bytes,
        "query_waits": q.query_waits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectors_travel_as_base64_when_asked_in_query_cursor_and_search() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("vec.esql")).unwrap();
        db.query("CREATE TABLE docs (n int, emb vector(4))")
            .unwrap();
        for n in 0..5 {
            db.query_params(
                "INSERT INTO docs (n, emb) VALUES (?, ?)",
                &[
                    Value::Int64(n),
                    Value::Vector(vec![n as f32, 0.5, -0.25, 1.0]),
                ],
            )
            .unwrap();
        }
        fn run<'a>(
            db: &'a Db,
            request: J,
            txn: &mut Option<Txn>,
            cursor: &mut Option<SidecarCursor<'a>>,
        ) -> J {
            let mut authenticated = true;
            dispatch_with_txn(
                db,
                &request.to_string(),
                &Auth::Trusted,
                &mut authenticated,
                txn,
                cursor,
                None,
            )
        }
        let (mut txn, mut cursor) = (None, None);
        let plain = run(
            &db,
            json!({"op": "query", "sql": "SELECT emb FROM docs WHERE n = 1"}),
            &mut txn,
            &mut cursor,
        );
        assert_eq!(
            plain["result"]["rows"][0][0]["v"],
            json!([1.0, 0.5, -0.25, 1.0])
        );
        let f16 = run(
            &db,
            json!({"op": "query", "sql": "SELECT emb FROM docs WHERE n = 1", "vector_encoding": "f16"}),
            &mut txn,
            &mut cursor,
        );
        let cell = &f16["result"]["rows"][0][0];
        assert_eq!(cell["$t"], "vector");
        assert_eq!(
            jsonio::json_to_value(cell).unwrap(),
            Value::Vector(vec![1.0, 0.5, -0.25, 1.0])
        );

        let opened = run(
            &db,
            json!({"op": "query_open", "sql": "SELECT n, emb FROM docs", "vector_encoding": "f32"}),
            &mut txn,
            &mut cursor,
        );
        assert_eq!(opened["ok"], true, "{opened}");
        let batch = run(
            &db,
            json!({"op": "query_next", "max_rows": 10}),
            &mut txn,
            &mut cursor,
        );
        let rows = batch["result"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 5);
        assert!(
            rows.iter().all(|row| row[1].get("f32").is_some()),
            "{batch}"
        );

        let bad = run(
            &db,
            json!({"op": "query", "sql": "SELECT emb FROM docs", "vector_encoding": "f8"}),
            &mut txn,
            &mut cursor,
        );
        assert_eq!(bad["ok"], false);
        assert!(
            bad["error"].as_str().unwrap().contains("vector_encoding"),
            "{bad}"
        );
    }

    fn backup_request(db: &Db, request: J, backup_dir: Option<&Path>) -> J {
        let mut authenticated = true;
        let (mut txn, mut cursor) = (None, None);
        dispatch_with_txn(
            db,
            &request.to_string(),
            &Auth::Trusted,
            &mut authenticated,
            &mut txn,
            &mut cursor,
            backup_dir,
        )
    }

    #[test]
    fn backup_op_copies_the_served_database_while_it_stays_open() {
        let dir = tempfile::tempdir().unwrap();
        let backups = dir.path().join("backups");
        std::fs::create_dir(&backups).unwrap();
        let db = Db::create(dir.path().join("live.esql")).unwrap();
        db.query("CREATE TABLE t(n int)").unwrap();
        db.query("INSERT INTO t (n) VALUES (1), (2), (3)").unwrap();

        let response = backup_request(
            &db,
            json!({"op": "backup", "name": "day-1"}),
            Some(&backups),
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["result"]["records"], 3);
        assert_eq!(response["result"]["verified"], true);
        assert_eq!(
            response["result"]["path"],
            backups.join("day-1").to_string_lossy().as_ref()
        );

        // The served database keeps accepting writes after the copy.
        db.query("INSERT INTO t (n) VALUES (4)").unwrap();
        let copy = Db::open(backups.join("day-1")).unwrap();
        let out = copy.query("SELECT n FROM t").unwrap();
        assert_eq!(
            jsonio::output_to_json(&out)["rows"]
                .as_array()
                .unwrap()
                .len(),
            3
        );

        // An existing destination is refused, never overwritten.
        let again = backup_request(
            &db,
            json!({"op": "backup", "name": "day-1"}),
            Some(&backups),
        );
        assert_eq!(again["ok"], false, "{again}");
        assert!(
            again["error"].as_str().unwrap().contains("already exists"),
            "{again}"
        );
    }

    #[test]
    fn backup_op_needs_a_backup_dir_and_a_plain_name() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("live.esql")).unwrap();
        let disabled = backup_request(&db, json!({"op": "backup", "name": "b"}), None);
        assert_eq!(disabled["ok"], false);
        assert!(
            disabled["error"].as_str().unwrap().contains("--backup-dir"),
            "{disabled}"
        );

        for name in ["", "../escape", "a/b", ".hidden", "..", "/abs", "sp ace"] {
            let response =
                backup_request(&db, json!({"op": "backup", "name": name}), Some(dir.path()));
            assert_eq!(response["ok"], false, "accepted {name:?}");
            assert!(
                response["error"].as_str().unwrap().contains("backup name"),
                "{response}"
            );
        }
        let response = backup_request(&db, json!({"op": "backup"}), Some(dir.path()));
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("missing 'name'"),
            "{response}"
        );
        assert!(!dir.path().parent().unwrap().join("escape").exists());
    }

    #[test]
    fn backup_dir_must_exist_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("live.esql")).unwrap();
        let err = serve(
            db,
            ServeOptions {
                socket_path: Some(dir.path().join("s.sock").to_string_lossy().into_owned()),
                backup_dir: Some(dir.path().join("missing")),
                ..ServeOptions::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("--backup-dir"), "{err}");
    }

    #[test]
    fn cursor_batches_fit_serialized_bytes_without_skipping_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("db")).unwrap();
        db.query("CREATE TABLE docs(body text)").unwrap();
        for id in ["a", "b", "c"] {
            let mut row = Record::new();
            row.insert("id", Value::Text(id.into()));
            row.insert("body", Value::Text("\\".repeat(2 * 1024 * 1024)));
            db.insert("docs", row).unwrap();
        }
        let mut active = SidecarCursor {
            cursor: db.query_cursor("SELECT id,body FROM docs").unwrap(),
            pending: None,
            encoding: VectorEncoding::List,
        };
        let mut ids = Vec::new();
        loop {
            let (rows, done) =
                sidecar_cursor_next(&mut active, 512, MAX_RESPONSE_BYTES - 128).unwrap();
            assert_eq!(rows.len(), 1);
            let envelope = json!({"ok":true,"result":{"rows":rows_to_json(&rows, VectorEncoding::List),"done":done}});
            assert!(serde_json::to_vec(&envelope).unwrap().len() <= MAX_RESPONSE_BYTES);
            ids.push(rows[0][0].clone());
            if done {
                break;
            }
        }
        assert_eq!(
            ids,
            [
                Value::Text("a".into()),
                Value::Text("b".into()),
                Value::Text("c".into())
            ]
        );
    }

    #[test]
    fn oversized_cursor_row_is_retained_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("db")).unwrap();
        db.query("CREATE TABLE docs(body text)").unwrap();
        let mut row = Record::new();
        row.insert("body", Value::Text("x".repeat(2048)));
        db.insert("docs", row).unwrap();
        let mut active = SidecarCursor {
            cursor: db.query_cursor("SELECT body FROM docs").unwrap(),
            pending: None,
            encoding: VectorEncoding::List,
        };
        assert!(sidecar_cursor_next(&mut active, 1, 1024).is_err());
        assert!(active.pending.is_some());
        let (rows, done) = sidecar_cursor_next(&mut active, 1, 4096).unwrap();
        assert_eq!(rows, vec![vec![Value::Text("x".repeat(2048))]]);
        assert!(done);
    }

    fn socket_call(writer: &mut UnixStream, reader: &mut BufReader<UnixStream>, request: J) -> J {
        writeln!(writer, "{request}").unwrap();
        writer.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// A request on a Unix-socket-style connection, which starts trusted.
    fn trusted(db: &Db, request: J) -> J {
        let mut authenticated = true;
        dispatch(db, &request.to_string(), &Auth::Trusted, &mut authenticated)
    }

    #[test]
    fn sidecar_query_binds_positional_and_named_parameters() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("sidecar-params.esql")).unwrap();
        db.query("CREATE TABLE docs (name text NOT NULL, payload blob NOT NULL)")
            .unwrap();

        let inserted = trusted(
            &db,
            json!({
                "op": "query",
                "sql": "INSERT INTO docs (name, payload) VALUES (%s, %s)",
                "params": ["x' OR TRUE --", {"$t": "blob", "hex": "00ff"}]
            }),
        );
        assert_eq!(inserted["ok"], true);

        let selected = trusted(
            &db,
            json!({
                "op": "query",
                "sql": "SELECT name, payload FROM docs WHERE name = %(name)s LIMIT %(limit)s",
                "params": {"name": "x' OR TRUE --", "limit": 1}
            }),
        );
        assert_eq!(selected["ok"], true);
        assert_eq!(selected["result"]["rows"][0][0], "x' OR TRUE --");
        assert_eq!(selected["result"]["rows"][0][1]["$t"], "blob");
    }

    #[test]
    fn sidecar_streaming_cursor_returns_bounded_ordered_batches() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("sidecar-cursor.esql")).unwrap();
        db.query("CREATE TABLE docs (n int64 NOT NULL)").unwrap();
        db.bulk_insert_sorted(
            "docs",
            (0..1_200).map(|n| {
                let mut record = Record::new();
                record.insert("id", Value::Text(format!("row-{n:05}")));
                record.insert("n", Value::Int64(n));
                record
            }),
        )
        .unwrap();

        let mut authenticated = true;
        let mut transaction = None;
        let mut cursor = None;
        let opened = dispatch_with_txn(
            &db,
            &json!({"op": "query_open", "sql": "SELECT id, n FROM docs"}).to_string(),
            &Auth::Trusted,
            &mut authenticated,
            &mut transaction,
            &mut cursor,
            None,
        );
        assert_eq!(opened["result"]["columns"], json!(["id", "n"]));

        let mut rows = Vec::new();
        loop {
            let batch = dispatch_with_txn(
                &db,
                &json!({"op": "query_next", "max_rows": 127}).to_string(),
                &Auth::Trusted,
                &mut authenticated,
                &mut transaction,
                &mut cursor,
                None,
            );
            assert_eq!(batch["ok"], true, "{batch}");
            let returned = batch["result"]["rows"].as_array().unwrap();
            assert!(returned.len() <= 127);
            rows.extend(returned.iter().cloned());
            if batch["result"]["done"] == true {
                break;
            }
        }
        assert_eq!(rows.len(), 1_200);
        assert_eq!(rows.first().unwrap(), &json!(["row-00000", 0]));
        assert_eq!(rows.last().unwrap(), &json!(["row-01199", 1199]));
        assert!(
            cursor.is_none(),
            "exhaustion must release the server cursor"
        );
    }

    #[test]
    fn sidecar_replaces_an_oversized_response_and_preserves_request_id() {
        let response = json!({
            "ok": true,
            "id": 42,
            "result": "x".repeat(MAX_RESPONSE_BYTES),
        });
        let encoded = bounded_response_bytes(&response);
        assert!(encoded.len() < 1024);
        let decoded: J = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded["ok"], false);
        assert_eq!(decoded["id"], 42);
        assert!(decoded["error"].as_str().unwrap().contains("query_open"));
    }

    #[test]
    fn sidecar_caps_a_blocking_select_before_returning_its_result() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("sidecar-bounded-select.esql")).unwrap();
        db.query("CREATE TABLE docs (n int64 NOT NULL)").unwrap();
        db.bulk_insert_sorted(
            "docs",
            (0..MAX_BUFFERED_ROWS + 1).map(|n| {
                let mut record = Record::new();
                record.insert("id", Value::Text(format!("row-{n:05}")));
                record.insert("n", Value::Int64(n as i64));
                record
            }),
        )
        .unwrap();

        let response = trusted(
            &db,
            json!({"op": "query", "sql": "SELECT n FROM docs ORDER BY n DESC"}),
        );
        assert_eq!(response["ok"], false);
        assert!(response["error"].as_str().unwrap().contains("10000 rows"));
    }

    #[test]
    fn sidecar_connection_transaction_is_atomic_and_returns_identity() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("sidecar-txn.esql")).unwrap();
        db.query(
            "CREATE TABLE docs (doc_id int AUTO_INCREMENT, title text NOT NULL, done bool NOT NULL)",
        )
        .unwrap();
        let mut authenticated = true;
        let mut txn = None;
        let mut cursor = None;
        let mut call = |request: J, authenticated: &mut bool, txn: &mut Option<Txn>| {
            dispatch_with_txn(
                &db,
                &request.to_string(),
                &Auth::Trusted,
                authenticated,
                txn,
                &mut cursor,
                None,
            )
        };

        assert_eq!(
            call(json!({"op": "begin"}), &mut authenticated, &mut txn)["ok"],
            true
        );
        let inserted = call(
            json!({
                "op": "query_in_txn",
                "sql": "INSERT INTO docs (title, done) VALUES (%s, %s) RETURNING id, doc_id",
                "params": ["contract", false]
            }),
            &mut authenticated,
            &mut txn,
        );
        assert_eq!(inserted["result"]["rows"][0][1], 1);
        let id = inserted["result"]["rows"][0][0]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            call(
                json!({
                    "op": "txn_update", "table": "docs", "id": id,
                    "patch": {"done": true}
                }),
                &mut authenticated,
                &mut txn,
            )["ok"],
            true
        );
        assert!(
            db.scan("docs").unwrap().is_empty(),
            "uncommitted row leaked"
        );
        assert_eq!(
            call(json!({"op": "commit"}), &mut authenticated, &mut txn)["ok"],
            true
        );
        let selected = db.query("SELECT doc_id, done FROM docs").unwrap();
        assert_eq!(
            jsonio::output_to_json(&selected)["rows"][0],
            json!([1, true])
        );

        call(json!({"op": "begin"}), &mut authenticated, &mut txn);
        call(
            json!({
                "op": "txn_insert", "table": "docs",
                "record": {"title": "rollback", "done": false}
            }),
            &mut authenticated,
            &mut txn,
        );
        call(json!({"op": "rollback"}), &mut authenticated, &mut txn);
        assert_eq!(db.scan("docs").unwrap().len(), 1);
    }

    #[test]
    fn sidecar_disconnect_rolls_back_active_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("disconnect.esql")).unwrap());
        db.query("CREATE TABLE docs (title text NOT NULL)").unwrap();
        let (server, mut client) = UnixStream::pair().unwrap();
        let served = db.clone();
        let worker = std::thread::spawn(move || handle_connection(served, server, Auth::Trusted));
        let mut responses = BufReader::new(client.try_clone().unwrap());

        writeln!(client, "{}", json!({"op": "begin"})).unwrap();
        client.flush().unwrap();
        let mut line = String::new();
        responses.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<J>(&line).unwrap()["ok"], true);

        writeln!(
            client,
            "{}",
            json!({
                "op": "query_in_txn",
                "sql": "INSERT INTO docs (title) VALUES ('must rollback')"
            })
        )
        .unwrap();
        client.flush().unwrap();
        line.clear();
        responses.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<J>(&line).unwrap()["ok"], true);
        drop(responses);
        drop(client);
        worker.join().unwrap();
        assert!(db.scan("docs").unwrap().is_empty());
    }

    #[test]
    fn sidecar_idle_timeout_rolls_back_active_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("idle-timeout.esql")).unwrap());
        db.query("CREATE TABLE docs (title text NOT NULL)").unwrap();
        let (server, mut client) = UnixStream::pair().unwrap();
        let served = db.clone();
        let worker = std::thread::spawn(move || {
            handle_connection_with_timeout(served, server, Auth::Trusted, Duration::from_millis(50))
        });
        let mut responses = BufReader::new(client.try_clone().unwrap());

        assert_eq!(
            socket_call(&mut client, &mut responses, json!({"op": "begin"}))["ok"],
            true
        );
        assert_eq!(
            socket_call(
                &mut client,
                &mut responses,
                json!({
                    "op": "query_in_txn",
                    "sql": "INSERT INTO docs (title) VALUES ('must timeout')"
                })
            )["ok"],
            true
        );
        std::thread::sleep(Duration::from_millis(200));
        // Rolled back by the server; the connection stays open and the next
        // request of the transaction learns why, with the retryable 21.
        let expired = socket_call(&mut client, &mut responses, json!({"op": "commit"}));
        assert_eq!(expired["code"], TXN_EXPIRED_ERROR_CODE, "{expired}");
        assert!(db.scan("docs").unwrap().is_empty());
        let ping = socket_call(&mut client, &mut responses, json!({"op": "ping"}));
        assert_eq!(ping["result"], "pong");
        drop(responses);
        drop(client);
        worker.join().unwrap();
    }

    #[test]
    fn sidecar_idle_timeout_releases_a_cursor_and_its_memory() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("idle-cursor")).unwrap());
        db.query("CREATE TABLE docs(n int)").unwrap();
        db.query("INSERT INTO docs(n) VALUES(1),(2),(3)").unwrap();
        let (server, mut client) = UnixStream::pair().unwrap();
        let served = db.clone();
        let worker = std::thread::spawn(move || {
            handle_connection_with_timeout(served, server, Auth::Trusted, Duration::from_millis(50))
        });
        let mut reader = BufReader::new(client.try_clone().unwrap());
        assert_eq!(
            socket_call(
                &mut client,
                &mut reader,
                json!({"op":"query_open","sql":"SELECT n FROM docs"})
            )["ok"],
            true
        );
        assert_eq!(
            socket_call(
                &mut client,
                &mut reader,
                json!({"op":"query_next","max_rows":1})
            )["ok"],
            true
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while db.global_memory_stats().query_in_use_bytes != 0 {
            assert!(Instant::now() < deadline, "idle cursor kept its memory");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(db.query("SELECT n FROM docs").is_ok());
        let expired = socket_call(
            &mut client,
            &mut reader,
            json!({"op":"query_next","max_rows":1}),
        );
        assert_eq!(expired["code"], TXN_EXPIRED_ERROR_CODE, "{expired}");
        drop(reader);
        drop(client);
        worker.join().unwrap();
    }

    #[test]
    fn idle_connection_without_a_transaction_remains_usable() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("idle-client.esql")).unwrap());
        let (server, mut client) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            handle_connection_with_timeout(db, server, Auth::Trusted, Duration::from_millis(30))
        });
        let mut responses = BufReader::new(client.try_clone().unwrap());

        std::thread::sleep(Duration::from_millis(90));
        let response = socket_call(&mut client, &mut responses, json!({"op": "ping"}));
        assert_eq!(response["result"], "pong");
        drop(responses);
        drop(client);
        worker.join().unwrap();
    }

    #[test]
    fn unauthenticated_connection_expires_even_with_a_partial_request() {
        let (_dir, db, auth) = token_db();
        let (server, mut client) = UnixStream::pair().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            handle_connection_with_timeouts(
                Arc::new(db),
                server,
                auth,
                Duration::from_secs(1),
                Duration::from_millis(30),
            );
            done_tx.send(()).unwrap();
        });

        client.write_all(b"{").unwrap();
        client.flush().unwrap();
        let finished = done_rx.recv_timeout(Duration::from_millis(250)).is_ok();
        drop(client);
        worker.join().unwrap();
        assert!(
            finished,
            "partial unauthenticated input held a connection slot"
        );
    }

    #[test]
    fn sidecar_rejects_an_oversized_request_without_parsing_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("oversized.esql")).unwrap());
        let (server, mut client) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || handle_connection(db, server, Auth::Trusted));
        client
            .write_all(&vec![b' '; MAX_REQUEST_BYTES as usize + 1])
            .unwrap();
        client.flush().unwrap();

        let mut response = String::new();
        BufReader::new(client).read_line(&mut response).unwrap();
        let response: J = serde_json::from_str(&response).unwrap();
        assert_eq!(response["ok"], false);
        assert_eq!(response["code"], 8);
        worker.join().unwrap();
    }

    #[test]
    fn four_sidecar_workers_keep_credit_and_document_commits_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            Db::create_with(
                dir.path().join("workers.esql"),
                elitesql_core::DbOptions {
                    durability: elitesql_core::Durability::Fast,
                    ..elitesql_core::DbOptions::default()
                },
            )
            .unwrap(),
        );
        db.query("CREATE TABLE users (user_id int AUTO_INCREMENT, credits int NOT NULL)")
            .unwrap();
        db.query("CREATE TABLE docs (owner_id int REFERENCES users(user_id), worker int NOT NULL)")
            .unwrap();
        db.query("INSERT INTO users (credits) VALUES (1000)")
            .unwrap();

        let mut app_workers = Vec::new();
        let mut server_workers = Vec::new();
        for worker_id in 0..4 {
            let (server, mut client) = UnixStream::pair().unwrap();
            let served = db.clone();
            server_workers.push(std::thread::spawn(move || {
                handle_connection(served, server, Auth::Trusted)
            }));
            app_workers.push(std::thread::spawn(move || {
                let mut reader = BufReader::new(client.try_clone().unwrap());
                let mut committed = 0usize;
                while committed < 250 {
                    assert_eq!(
                        socket_call(&mut client, &mut reader, json!({"op": "begin"}))["ok"],
                        true
                    );
                    let charged = socket_call(
                        &mut client,
                        &mut reader,
                        json!({
                            "op": "query_in_txn",
                            "sql": "UPDATE users SET credits = credits - 1 WHERE user_id = 1 AND credits >= 1"
                        }),
                    );
                    assert_eq!(charged["result"]["affected"], 1);
                    let inserted = socket_call(
                        &mut client,
                        &mut reader,
                        json!({
                            "op": "query_in_txn",
                            "sql": "INSERT INTO docs (owner_id, worker) VALUES (1, %s)",
                            "params": [worker_id]
                        }),
                    );
                    assert_eq!(inserted["ok"], true);
                    let commit = socket_call(
                        &mut client,
                        &mut reader,
                        json!({"op": "commit"}),
                    );
                    if commit["ok"] == true {
                        committed += 1;
                    } else {
                        assert_eq!(commit["code"], 9, "unexpected commit error: {commit}");
                    }
                }
            }));
        }
        for worker in app_workers {
            worker.join().unwrap();
        }
        for worker in server_workers {
            worker.join().unwrap();
        }

        assert_eq!(db.scan("docs").unwrap().len(), 1000);
        assert_eq!(
            db.scan("users").unwrap()[0].1["credits"],
            elitesql_core::Value::Int64(0)
        );
    }

    fn token_db() -> (tempfile::TempDir, Db, Auth) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("sidecar-auth.esql")).unwrap();
        db.query("CREATE TABLE t (n int64)").unwrap();
        (dir, db, Auth::Token(Arc::new("s3cr3t".to_string())))
    }

    /// Nothing reaches the engine before a successful `auth` — not even `ping`,
    /// which would otherwise confirm a live database to an unauthenticated peer.
    #[test]
    fn every_op_is_refused_before_authentication() {
        let (_d, db, auth) = token_db();
        let mut authenticated = false;
        for request in [
            json!({"op": "ping"}),
            json!({"op": "query", "sql": "SELECT n FROM t"}),
            json!({"op": "checkpoint"}),
            json!({"op": "compact"}),
            json!({"op": "backup", "name": "b"}),
        ] {
            let response = dispatch(&db, &request.to_string(), &auth, &mut authenticated);
            assert_eq!(response["ok"], false, "for {request}");
            assert_eq!(response["code"], AUTH_ERROR_CODE, "for {request}");
        }
        assert!(!authenticated);
    }

    #[test]
    fn a_wrong_token_neither_authenticates_nor_leaks_which_part_was_wrong() {
        let (_d, db, auth) = token_db();
        let mut authenticated = false;
        for supplied in [
            json!({"op": "auth"}),
            json!({"op": "auth", "token": "nope"}),
        ] {
            let response = dispatch(&db, &supplied.to_string(), &auth, &mut authenticated);
            assert_eq!(response["ok"], false);
            assert_eq!(response["error"], "invalid token");
            assert!(!authenticated, "a failed auth must not open the connection");
        }
    }

    #[test]
    fn the_right_token_opens_the_connection_for_later_requests() {
        let (_d, db, auth) = token_db();
        let mut authenticated = false;
        let ok = dispatch(
            &db,
            &json!({"op": "auth", "token": "s3cr3t"}).to_string(),
            &auth,
            &mut authenticated,
        );
        assert_eq!(ok["ok"], true);
        assert!(authenticated);
        let pong = dispatch(
            &db,
            &json!({"op": "ping"}).to_string(),
            &auth,
            &mut authenticated,
        );
        assert_eq!(pong["result"], "pong");
    }

    /// A Unix socket has no token to check, so `auth` there is an error rather
    /// than a success that would imply a credential was verified.
    #[test]
    fn auth_on_a_trusted_transport_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("sidecar-trusted.esql")).unwrap();
        let response = trusted(&db, json!({"op": "auth", "token": "anything"}));
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "this connection does not use token auth");
    }

    #[test]
    fn the_request_id_is_echoed_on_auth_responses_too() {
        let (_d, db, auth) = token_db();
        let mut authenticated = false;
        let denied = dispatch(
            &db,
            &json!({"op": "ping", "id": 7}).to_string(),
            &auth,
            &mut authenticated,
        );
        assert_eq!(denied["id"], 7, "a client must match errors to requests");
    }

    #[test]
    fn token_comparison_accepts_only_the_exact_value() {
        assert!(token_matches("s3cr3t", "s3cr3t"));
        assert!(!token_matches("s3cr3t", "s3cr3"));
        assert!(!token_matches("s3cr3t", "s3cr3t "));
        assert!(!token_matches("s3cr3t", ""));
        assert!(!token_matches("", "x"));
        assert!(token_matches("", ""));
        let two_hundred_fifty_six_nuls = String::from_utf8(vec![0; 256]).unwrap();
        assert!(!token_matches("", &two_hundred_fifty_six_nuls));
    }

    #[test]
    fn unix_listener_refuses_to_delete_a_regular_file_at_the_socket_path() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("socket-file.esql")).unwrap());
        let socket_path = dir.path().join("app.sock");
        std::fs::write(&socket_path, b"must survive").unwrap();
        let options = ServeOptions {
            socket_path: Some(socket_path.to_string_lossy().into_owned()),
            ..ServeOptions::default()
        };

        let error = serve_unix(
            db,
            options.socket_path.as_deref().unwrap(),
            &options,
            Arc::new(AtomicUsize::new(0)),
        )
        .unwrap_err();
        assert!(error.contains("non-socket"), "{error}");
        assert_eq!(std::fs::read(socket_path).unwrap(), b"must survive");
    }

    #[test]
    fn tcp_without_a_token_refuses_to_start() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("sidecar-notoken.esql")).unwrap();
        let err = serve(
            db,
            ServeOptions {
                tcp: Some("127.0.0.1:0".into()),
                ..ServeOptions::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("requires a token"), "{err}");
    }

    #[test]
    fn a_transport_must_be_chosen_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("sidecar-transport.esql")).unwrap();
        let err = serve(db, ServeOptions::default()).unwrap_err();
        assert!(err.contains("needs a socket path or --tcp"), "{err}");

        let db = Db::open_or_create(dir.path().join("sidecar-transport.esql")).unwrap();
        let err = serve(
            db,
            ServeOptions {
                socket_path: Some("/tmp/x.sock".into()),
                tcp: Some("127.0.0.1:0".into()),
                token: Some("t".into()),
                ..ServeOptions::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("one transport"), "{err}");
    }
}
