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
//! consumed by the next request. Codes 1..=19 are the engine's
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
//!
//! Each token carries a [`Role`]; a request beyond it is refused with code 23.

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

use crate::allocator::Lifetime;
use elitesql_core::jsonio::VectorEncoding;
use elitesql_core::{
    jsonio, statement_kind, Db, Error, QueryCursor, QueryOutput, Record, StatementKind, Txn, Value,
};
use serde_json::{json, Value as J};

/// Protocol-level error code for authentication, outside the engine's range
/// (`Error::code()` currently returns 1..=19) so clients can tell them apart.
const AUTH_ERROR_CODE: u32 = 20;
/// Protocol-level code for a transaction that outlived the sidecar deadline:
/// it was rolled back and nothing it staged is published. Distinct from the
/// engine's `InvalidArgument` (8) so a client can retry the whole unit.
pub(crate) const TXN_EXPIRED_ERROR_CODE: u32 = 21;
/// The connection limit is reached; nothing was executed, so retrying later
/// is safe.
const SERVER_BUSY_ERROR_CODE: u32 = 22;
/// The connection's token does not allow the request; nothing was executed.
const PERMISSION_ERROR_CODE: u32 = 23;
const SIDECAR_TXN_TIMEOUT: Duration = Duration::from_secs(30);
const SIDECAR_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Wrong tokens accepted on one connection before it is closed.
const MAX_AUTH_FAILURES: u32 = 3;
/// Wait before answering a wrong token. With [`MAX_AUTH_FAILURES`] and the
/// connection cap it bounds how fast a peer can guess.
const AUTH_FAILURE_DELAY: Duration = Duration::from_millis(250);
/// A shorter token is accepted with a warning: it may be guessable.
const RECOMMENDED_TOKEN_BYTES: usize = 32;
/// Time to complete a request line once its first byte arrived, extended by
/// one second per [`LINE_BYTES_PER_SECOND`] received: a large request over a
/// slow link gets through, a peer trickling bytes does not.
const LINE_TIMEOUT: Duration = Duration::from_secs(30);
const LINE_BYTES_PER_SECOND: u64 = 16 * 1024;
/// Deadline of `query` and `query_open` when the request names none.
const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
/// A request line longer than this needs one of the places of
/// [`LargeRequests`] to be received and executed.
const LARGE_REQUEST_BYTES: usize = 256 * 1024;
/// Refusals explained at the same time; past it, connections are dropped
/// without an answer, so a flood cannot cost a thread each.
const MAX_REFUSALS: usize = 16;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(250);
const ACCEPT_POLL_MS: i32 = 100;
const MAX_REQUEST_BYTES: u64 = 8 * 1024 * 1024;
/// Line limit before authentication, when only an `auth` request is useful:
/// whoever can reach the port could otherwise make every connection buffer
/// [`MAX_REQUEST_BYTES`].
const MAX_UNAUTHENTICATED_REQUEST_BYTES: u64 = 4 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_BUFFERED_ROWS: usize = 10_000;
const DEFAULT_CURSOR_ROWS: usize = 512;
const MAX_CURSOR_ROWS: usize = 4_096;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Connection handlers that panicked since startup (`health` and `stats`).
/// A panic closes only its own connection; the engine fences writes if it
/// interrupted an operation holding an engine lock.
static HANDLER_PANICS: AtomicU64 = AtomicU64::new(0);
/// Wrong tokens received since startup (`stats`).
static AUTH_FAILURES: AtomicU64 = AtomicU64::new(0);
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

/// Counts the bytes written, keeping none.
struct ByteCount(usize);

impl Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The result of an operation. Rows stay as engine values until they are
/// written: as a JSON tree they would be a second copy of the whole result,
/// several times larger than its text and outside every memory budget.
enum OpOutput {
    Json(J),
    Rows(RowsOutput),
}

struct RowsOutput {
    head: RowsHead,
    rows: Vec<Vec<Value>>,
    encoding: VectorEncoding,
}

/// What travels with the rows.
enum RowsHead {
    /// `query` and `query_in_txn`.
    Columns(Vec<String>),
    /// `query_next`: whether the cursor is exhausted.
    Done(bool),
}

impl OpOutput {
    fn from_query(output: QueryOutput, encoding: VectorEncoding) -> Self {
        match output {
            QueryOutput::Rows { columns, rows } => Self::Rows(RowsOutput {
                head: RowsHead::Columns(columns),
                rows,
                encoding,
            }),
            other => Self::Json(jsonio::output_to_json_with(&other, encoding)),
        }
    }
}

/// The answer to one request, not yet encoded.
enum Response {
    /// The complete envelope.
    Json(J),
    Rows {
        id: Option<J>,
        output: RowsOutput,
    },
}

impl Response {
    fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Json(response) => bounded_response_bytes(&response),
            Self::Rows { id, output } => {
                let mut encoded = ResponseBuffer::new();
                match write_rows_response(&mut encoded, id.as_ref(), output) {
                    Ok(()) => encoded.bytes,
                    Err(error) => {
                        let overflowed = encoded.overflowed;
                        drop(encoded);
                        unencodable_response(id.as_ref(), overflowed, &error)
                    }
                }
            }
        }
    }
}

/// Same bytes as serializing the envelope as a `serde_json::Value`, whose keys
/// are sorted. Each row is released as soon as it is written.
fn write_rows_response(
    out: &mut impl Write,
    id: Option<&J>,
    output: RowsOutput,
) -> std::io::Result<()> {
    out.write_all(b"{")?;
    if let Some(id) = id {
        out.write_all(b"\"id\":")?;
        serde_json::to_writer(&mut *out, id)?;
        out.write_all(b",")?;
    }
    out.write_all(b"\"ok\":true,\"result\":{")?;
    match &output.head {
        RowsHead::Columns(columns) => {
            out.write_all(b"\"columns\":")?;
            serde_json::to_writer(&mut *out, columns)?;
        }
        RowsHead::Done(done) => write!(out, "\"done\":{done}")?,
    }
    out.write_all(b",\"rows\":[")?;
    for (i, row) in output.rows.into_iter().enumerate() {
        if i > 0 {
            out.write_all(b",")?;
        }
        write_row(out, &row, output.encoding)?;
    }
    out.write_all(b"]}}")
}

fn write_row(out: &mut impl Write, row: &[Value], encoding: VectorEncoding) -> std::io::Result<()> {
    out.write_all(b"[")?;
    for (i, value) in row.iter().enumerate() {
        if i > 0 {
            out.write_all(b",")?;
        }
        match value {
            // Most of the bytes of a result: no copy at all.
            Value::Text(text) => serde_json::to_writer(&mut *out, text)?,
            value => {
                serde_json::to_writer(&mut *out, &jsonio::value_to_json_with(value, encoding))?
            }
        }
    }
    out.write_all(b"]")
}

pub struct ServeOptions {
    /// Unix socket path to bind, when serving locally.
    pub socket_path: Option<String>,
    /// `host:port` to bind, when serving over the network.
    pub tcp: Option<String>,
    /// Shared secret with the `admin` role. TCP needs at least one token of
    /// any role; a Unix socket ignores this one.
    pub token: Option<String>,
    /// Secret that only allows reading and writing rows (TCP only).
    pub write_token: Option<String>,
    /// Secret that only allows reading (TCP only).
    pub read_token: Option<String>,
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
    /// Longest a statement or search may run, whatever its `timeout_ms`
    /// asks for. `None` lets the client choose.
    pub max_statement_timeout: Option<Duration>,
    /// How long a transaction or cursor may wait for its next request
    /// before it is rolled back (the connection stays open and the next
    /// request is answered with code 21).
    pub txn_timeout: Duration,
    /// Directory where the `backup` op may write. `None` disables the op:
    /// a client must never choose an arbitrary path for the server to write.
    pub backup_dir: Option<PathBuf>,
    /// Refuse a new backup once `backup_dir` holds this many entries. The
    /// server never deletes a backup. `None` sets no maximum.
    pub max_backups: Option<usize>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        ServeOptions {
            socket_path: None,
            tcp: None,
            token: None,
            write_token: None,
            read_token: None,
            max_connections: 128,
            exit_on_fence: false,
            idle_timeout: None,
            max_statement_timeout: None,
            txn_timeout: SIDECAR_TXN_TIMEOUT,
            backup_dir: None,
            max_backups: None,
        }
    }
}

/// What one connection needs to know about the server's limits.
#[derive(Clone)]
struct ConnConfig {
    txn_timeout: Duration,
    auth_timeout: Duration,
    line_timeout: Duration,
    idle_timeout: Option<Duration>,
    exit_on_fence: bool,
    max_statement_timeout: Option<Duration>,
    backup_dir: Option<Arc<Path>>,
    max_backups: Option<usize>,
    shared: Arc<ServerLimits>,
}

/// Limits that all the connections of a server share.
#[derive(Default)]
struct ServerLimits {
    large_requests: LargeRequests,
    /// Held by the running `compact` or `backup`: each reads or rewrites the
    /// whole database, so a second one only adds load.
    heavy_maintenance: std::sync::Mutex<()>,
}

/// How many large requests may be in memory at once. A request can be 8 MiB,
/// and several times that once parsed, on every connection. Past the limit a
/// sender waits, unread, instead of failing: bulk loads only slow down.
struct LargeRequests {
    free: std::sync::Mutex<usize>,
    available: std::sync::Condvar,
}

impl Default for LargeRequests {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
        LargeRequests::new(cores.max(8))
    }
}

impl LargeRequests {
    fn new(places: usize) -> Self {
        LargeRequests {
            free: std::sync::Mutex::new(places),
            available: std::sync::Condvar::new(),
        }
    }

    /// `None` when no place was freed in time.
    fn take(&self, timeout: Duration) -> Option<LargeRequest<'_>> {
        let free = self
            .free
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (mut free, _) = self
            .available
            .wait_timeout_while(free, timeout, |free| *free == 0 && !shutdown_requested())
            .unwrap_or_else(|poison| poison.into_inner());
        if *free == 0 {
            return None;
        }
        *free -= 1;
        Some(LargeRequest(self))
    }
}

struct LargeRequest<'a>(&'a LargeRequests);

impl Drop for LargeRequest<'_> {
    fn drop(&mut self) {
        *self
            .0
            .free
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) += 1;
        self.0.available.notify_one();
    }
}

/// The server settings a request handler needs.
#[derive(Clone, Copy, Default)]
struct OpSettings<'a> {
    backup_dir: Option<&'a Path>,
    max_backups: Option<usize>,
    heavy_maintenance: Option<&'a std::sync::Mutex<()>>,
    max_statement_timeout: Option<Duration>,
}

impl ConnConfig {
    fn from_options(options: &ServeOptions) -> Self {
        ConnConfig {
            txn_timeout: options.txn_timeout,
            auth_timeout: SIDECAR_AUTH_TIMEOUT,
            line_timeout: LINE_TIMEOUT,
            idle_timeout: options.idle_timeout,
            exit_on_fence: options.exit_on_fence,
            max_statement_timeout: options.max_statement_timeout,
            backup_dir: options.backup_dir.as_deref().map(Arc::from),
            max_backups: options.max_backups,
            shared: Arc::default(),
        }
    }
}

/// What a connection may do. Each role includes the ones before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Role {
    /// Queries and searches.
    Read,
    /// Also INSERT, UPDATE and DELETE.
    Write,
    /// Also tables, indexes, maintenance and backups.
    Admin,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Read => "read",
            Role::Write => "write",
            Role::Admin => "admin",
        }
    }
}

/// The role a request needs. An op missing here needs `admin`, so a new one
/// is closed to the limited roles until someone decides otherwise.
fn required_role(op: &str, request: &J) -> Result<Role, Error> {
    Ok(match op {
        "query" | "query_open" | "query_in_txn" => {
            match request.get("sql").and_then(|sql| sql.as_str()) {
                Some(sql) => match statement_kind(sql)? {
                    StatementKind::Read => Role::Read,
                    StatementKind::Write => Role::Write,
                    StatementKind::Schema => Role::Admin,
                },
                // Runs nothing: the op itself reports the missing field.
                None => Role::Read,
            }
        }
        "ping" | "health" | "stats" | "query_next" | "query_close" | "search_vector"
        | "search_text" | "search_hybrid" | "begin" | "txn_get" | "commit" | "rollback" => {
            Role::Read
        }
        "txn_insert" | "txn_update" | "txn_delete" => Role::Write,
        _ => Role::Admin,
    })
}

/// The accepted tokens and what each one allows.
struct Tokens(Vec<(Role, String)>);

impl Tokens {
    fn from_options(options: &ServeOptions) -> Result<Self, String> {
        let tokens: Vec<_> = [
            (Role::Admin, &options.token),
            (Role::Write, &options.write_token),
            (Role::Read, &options.read_token),
        ]
        .into_iter()
        .filter_map(|(role, token)| Some((role, token.clone()?)))
        .collect();
        // A reachable port with no credential would publish the database to
        // everyone who can route to it, so this is refused, not warned about.
        if tokens.is_empty() {
            return Err(
                "--tcp requires a token: set ELITESQL_TOKEN or pass --token-file <path>".into(),
            );
        }
        for (index, (role, token)) in tokens.iter().enumerate() {
            let role = role.name();
            if token.trim().is_empty() {
                return Err(format!(
                    "the {role} token is empty; refusing to serve TCP without a credential"
                ));
            }
            if let Some((other, _)) = tokens[..index].iter().find(|(_, t)| t == token) {
                return Err(format!(
                    "the {role} and {} tokens are the same; each role needs its own",
                    other.name()
                ));
            }
            if token.len() < RECOMMENDED_TOKEN_BYTES {
                eprintln!(
                    "warning: the {role} token is shorter than {RECOMMENDED_TOKEN_BYTES} \
                     characters and may be guessable. Generate one with `openssl rand -hex 32`."
                );
            }
        }
        Ok(Tokens(tokens))
    }

    /// Compares with every token, so the time taken does not tell which one
    /// came close.
    fn role_of(&self, supplied: &str) -> Option<Role> {
        self.0.iter().fold(None, |found, (role, token)| {
            if token_matches(token, supplied) {
                Some(*role)
            } else {
                found
            }
        })
    }
}

/// Whether a connection still has to prove who it is.
#[derive(Clone)]
enum Auth {
    /// Unix socket: the filesystem already decided who may connect.
    Trusted,
    Token(Arc<Tokens>),
}

impl Auth {
    /// Longest line an unauthenticated peer may send. A configured token
    /// longer than usual still has to fit, even with every byte escaped.
    fn unauthenticated_line_limit(&self) -> u64 {
        match self {
            Auth::Trusted => MAX_REQUEST_BYTES,
            Auth::Token(tokens) => (tokens.0.iter().map(|(_, t)| t.len()).max().unwrap_or(0)
                as u64)
                .saturating_mul(6)
                .saturating_add(1024)
                .clamp(MAX_UNAUTHENTICATED_REQUEST_BYTES, MAX_REQUEST_BYTES),
        }
    }
}

/// Counts a wrong token and reports it, at most once a second: a flood of
/// attempts must not fill the log too.
fn record_auth_failure(peer: &str) {
    static LAST_LOGGED: LogLimiter = LogLimiter::new();
    let total = AUTH_FAILURES.fetch_add(1, Ordering::AcqRel) + 1;
    if LAST_LOGGED.allow() {
        eprintln!("elitesql serve: wrong token from {peer} ({total} since start)");
    }
}

/// Lets one message through per second, for events a peer can repeat at will.
struct LogLimiter(std::sync::Mutex<Option<Instant>>);

impl LogLimiter {
    const fn new() -> Self {
        LogLimiter(std::sync::Mutex::new(None))
    }

    fn allow(&self) -> bool {
        let mut last = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        let allowed = last.is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
        if allowed {
            *last = Some(Instant::now());
        }
        allowed
    }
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
/// otherwise lower it, because running out of descriptors makes accept fail
/// for everyone. Returns how many connections fit, at most `max`.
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
    AUTH_FAILURES.store(0, Ordering::Release);
    let mut options = options;
    let requested = options.max_connections.max(1);
    // Over TCP, connections that have not authenticated get places of their
    // own, as many again, so they cannot use up the clients'.
    let waiting = if options.tcp.is_some() { requested } else { 0 };
    let fit = descriptor_capped_connections(requested.saturating_add(waiting));
    options.max_connections = requested.min(fit);
    if fit < requested {
        eprintln!(
            "warning: the descriptor limit is too low for {requested} connections; \
             serving at most {fit}. Raise `ulimit -n` to allow more."
        );
    }
    let max_unauthenticated = (fit - options.max_connections).max(requested.min(8));
    if let Some(dir) = options.backup_dir.take() {
        options.backup_dir = Some(checked_backup_dir(&dir)?);
    }
    let db = Arc::new(db);
    let live = Arc::new(Connections {
        serving: AtomicUsize::new(0),
        max_serving: options.max_connections,
        unauthenticated: AtomicUsize::new(0),
        max_unauthenticated,
    });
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

fn drain_and_close(db: Arc<Db>, live: &Connections) {
    let deadline = Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    while live.total() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let remaining = live.total();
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
    live: Arc<Connections>,
) -> Result<(), String> {
    // Ignoring these would leave an operator believing the socket is limited.
    if options.write_token.is_some() || options.read_token.is_some() {
        return Err(
            "read and write tokens need --tcp: a Unix socket has no tokens and gives full access"
                .into(),
        );
    }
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
    live: Arc<Connections>,
) -> Result<(), String> {
    let tokens = Tokens::from_options(options)?;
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
    accept_loop(&listener, db, Auth::Token(Arc::new(tokens)), options, live);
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
    live: Arc<Connections>,
) {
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
                let admission = match Admission::enter(&live, &auth) {
                    Ok(admission) => admission,
                    Err(message) => {
                        refuse_in_background(stream, message);
                        continue;
                    }
                };
                let db = db.clone();
                let auth = auth.clone();
                let config = config.clone();
                let spawned = std::thread::Builder::new()
                    .name("elitesql-conn".into())
                    .spawn(move || {
                        let outcome =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                handle_connection_with(
                                    db.clone(),
                                    stream,
                                    auth,
                                    config.clone(),
                                    admission,
                                )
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

/// The connections being served. Those still to authenticate are counted
/// apart: whoever can reach the port can open them, without any token.
struct Connections {
    serving: AtomicUsize,
    max_serving: usize,
    unauthenticated: AtomicUsize,
    max_unauthenticated: usize,
}

impl Connections {
    fn total(&self) -> usize {
        self.serving.load(Ordering::Acquire) + self.unauthenticated.load(Ordering::Acquire)
    }

    fn counter(&self, kind: Place) -> (&AtomicUsize, usize) {
        match kind {
            Place::Serving => (&self.serving, self.max_serving),
            Place::Unauthenticated => (&self.unauthenticated, self.max_unauthenticated),
        }
    }

    fn take(&self, kind: Place) -> Result<(), String> {
        let (counter, max) = self.counter(kind);
        let mut used = counter.load(Ordering::Acquire);
        while used < max {
            match counter.compare_exchange_weak(used, used + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Ok(()),
                Err(current) => used = current,
            }
        }
        Err(match kind {
            Place::Serving => format!("too many connections (limit {max})"),
            Place::Unauthenticated => {
                format!("too many connections waiting to authenticate (limit {max})")
            }
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Serving,
    Unauthenticated,
}

/// One connection's place in [`Connections`], given back on drop even if its
/// handler panics.
struct Admission(Option<(Arc<Connections>, Place)>);

impl Admission {
    #[cfg(test)]
    fn untracked() -> Self {
        Admission(None)
    }

    fn enter(connections: &Arc<Connections>, auth: &Auth) -> Result<Self, String> {
        let place = match auth {
            Auth::Trusted => Place::Serving,
            Auth::Token(_) => {
                // Say so at once instead of after the client authenticates.
                let (serving, max) = connections.counter(Place::Serving);
                if serving.load(Ordering::Acquire) >= max {
                    return Err(format!("too many connections (limit {max})"));
                }
                Place::Unauthenticated
            }
        };
        connections.take(place)?;
        Ok(Admission(Some((connections.clone(), place))))
    }

    /// Moves an authenticated connection to the places of the clients.
    fn promote(&mut self) -> Result<(), String> {
        let Some((connections, place)) = &mut self.0 else {
            return Ok(());
        };
        if *place == Place::Unauthenticated {
            connections.take(Place::Serving)?;
            connections.unauthenticated.fetch_sub(1, Ordering::AcqRel);
            *place = Place::Serving;
        }
        Ok(())
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        if let Some((connections, place)) = &self.0 {
            connections.counter(*place).0.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Answers the request in `line` with "server busy".
fn stream_refusal(writer: &mut impl Write, line: &str, message: &str) -> std::io::Result<()> {
    let mut refusal = json!({"ok": false, "code": SERVER_BUSY_ERROR_CODE, "error": message});
    let id = serde_json::from_str::<J>(line)
        .ok()
        .and_then(|request| request.get("id").cloned());
    if let Some(id) = id {
        refusal["id"] = id;
    }
    writeln!(writer, "{refusal}")?;
    writer.flush()
}

/// Refuses off the accept thread: explaining it to a peer that does not read
/// takes hundreds of milliseconds, during which nobody else could connect.
fn refuse_in_background<S: Stream>(stream: S, message: String) {
    static REFUSING: AtomicUsize = AtomicUsize::new(0);
    struct Refusing;
    impl Drop for Refusing {
        fn drop(&mut self) {
            REFUSING.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let refusing = REFUSING.fetch_add(1, Ordering::AcqRel);
    let guard = Refusing;
    if refusing >= MAX_REFUSALS {
        return; // dropping the stream closes it
    }
    let _ = std::thread::Builder::new()
        .name("elitesql-refuse".into())
        .spawn(move || {
            let _guard = guard;
            refuse_busy(stream, &message);
        });
}

const REFUSAL_DRAIN: Duration = Duration::from_millis(200);

/// Tells a client the server is busy, without an `id`: it is not an answer
/// to any request. Its total time is bounded.
fn refuse_busy<S: Stream>(mut stream: S, message: &str) {
    let refusal = json!({
        "ok": false,
        "code": SERVER_BUSY_ERROR_CODE,
        "error": message,
    });
    let _ = stream.set_timeouts(Some(REFUSAL_DRAIN));
    let _ = writeln!(stream, "{refusal}");
    let _ = stream.flush();
    static LAST_LOGGED: LogLimiter = LogLimiter::new();
    if LAST_LOGGED.allow() {
        eprintln!("refused {}: {message}", stream.peer());
    }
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
            line_timeout: LINE_TIMEOUT,
            idle_timeout: None,
            exit_on_fence: false,
            max_statement_timeout: None,
            backup_dir: None,
            max_backups: None,
            shared: Arc::default(),
        },
        Admission::untracked(),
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

fn handle_connection_with<S: Stream>(
    db: Arc<Db>,
    stream: S,
    auth: Auth,
    config: ConnConfig,
    mut admission: Admission,
) {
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
    let mut role = matches!(auth, Auth::Trusted).then_some(Role::Admin);
    let mut auth_failures = 0u32;
    let auth_deadline = role.is_none().then(|| Instant::now() + auth_timeout);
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
        let authenticated = role.is_some();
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
        let max_bytes = if authenticated {
            MAX_REQUEST_BYTES
        } else {
            auth.unauthenticated_line_limit()
        };
        let limits = LineLimits {
            max_bytes,
            auth_deadline: deadline,
            idle_deadline: txn_deadline,
            line_timeout: config.line_timeout,
            large_requests: &config.shared.large_requests,
        };
        // `_large` lives until the request is answered.
        let (read, line, _large) = match read_request_line(&mut reader, &limits) {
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
            Err(error) if error.kind() == std::io::ErrorKind::ResourceBusy => {
                let _ = stream_refusal(&mut writer, "", &error.to_string());
                return;
            }
            Err(_) => return, // idle/disconnect; a transaction rolls back by drop
        };
        if read == 0 {
            return;
        }
        if read as u64 > max_bytes || !line.ends_with('\n') {
            let response = json!({
                "ok": false,
                "code": 8,
                "error": format!("request exceeds the {max_bytes}-byte line limit"),
            });
            let _ = writeln!(writer, "{response}");
            let _ = writer.flush();
            return;
        }
        if line.trim().is_empty() {
            continue;
        }
        let failures_before = auth_failures;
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
                Response::Json(expired_response(&line, what))
            }
            _ => respond(
                &db,
                &line,
                &auth,
                &mut AuthState {
                    role: &mut role,
                    failures: &mut auth_failures,
                },
                &mut txn,
                &mut cursor,
                OpSettings {
                    backup_dir: config.backup_dir.as_deref(),
                    max_backups: config.max_backups,
                    heavy_maintenance: Some(&config.shared.heavy_maintenance),
                    max_statement_timeout: config.max_statement_timeout,
                },
            ),
        };
        if !authenticated && role.is_some() {
            if let Err(message) = admission.promote() {
                let _ = stream_refusal(&mut writer, &line, &message);
                return;
            }
        }
        if auth_failures > failures_before {
            record_auth_failure(&writer.get_ref().peer());
            std::thread::sleep(AUTH_FAILURE_DELAY);
        }
        if role.is_some() && write_timeout != Some(Some(idle_timeout)) {
            if writer
                .get_ref()
                .set_write_timeout_only(Some(idle_timeout))
                .is_err()
            {
                return;
            }
            write_timeout = Some(Some(idle_timeout));
        }
        let mut response = response.into_bytes();
        // One write: a separate newline segment would wait for the peer's
        // delayed ACK under Nagle.
        response.push(b'\n');
        if writer.write_all(&response).is_err() || writer.flush().is_err() {
            return;
        }
        if auth_failures >= MAX_AUTH_FAILURES {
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
        Ok(()) => encoded.bytes,
        Err(error) => unencodable_response(response.get("id"), encoded.overflowed, &error),
    }
}

/// What the client gets instead of a response that could not be written.
fn unencodable_response(
    id: Option<&J>,
    overflowed: bool,
    error: &dyn std::fmt::Display,
) -> Vec<u8> {
    let message = if overflowed {
        format!("response exceeds the {MAX_RESPONSE_BYTES}-byte limit; use query_open/query_next")
    } else {
        format!("cannot encode response: {error}")
    };
    let mut replacement = json!({"ok": false, "code": 8, "error": message});
    if let (Some(id), Some(object)) = (id, replacement.as_object_mut()) {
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
                let mut size = ByteCount(0);
                write_row(&mut size, &row, active.encoding).expect("JSON values serialize");
                let row_bytes = size.0;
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

#[cfg(test)]
fn rows_to_json(rows: &[Vec<Value>], encoding: VectorEncoding) -> Vec<Vec<J>> {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|v| jsonio::value_to_json_with(v, encoding))
                .collect()
        })
        .collect()
}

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

/// What bounds the reading of one request line.
struct LineLimits<'a> {
    max_bytes: u64,
    /// Absolute deadline of a connection that has not authenticated.
    auth_deadline: Option<Instant>,
    /// When a transaction, cursor or idle connection expires.
    idle_deadline: Option<Instant>,
    /// Time to complete a line that has started; see [`LINE_TIMEOUT`].
    line_timeout: Duration,
    large_requests: &'a LargeRequests,
}

impl LineLimits<'_> {
    /// Whether a line whose first bytes arrived at `started` ran out of time
    /// with `received` bytes and no end yet.
    fn line_expired(&self, started: Option<Instant>, received: usize) -> bool {
        let earned = Duration::from_secs(received as u64 / LINE_BYTES_PER_SECOND);
        started.is_some_and(|at| at.elapsed() >= self.line_timeout.saturating_add(earned))
    }
}

/// Read one protocol line while enforcing the frame size and the deadlines in
/// `limits`. They are checked after every buffered chunk and not only on a
/// socket timeout, which a peer avoids by sending one byte just before it.
fn read_request_line<'a, S: Stream>(
    reader: &mut BufReader<S>,
    limits: &LineLimits<'a>,
) -> std::io::Result<(usize, String, Option<LargeRequest<'a>>)> {
    let mut txn_deadline = limits.idle_deadline;
    let mut large: Option<LargeRequest<'a>> = None;
    let mut bytes = Vec::new();
    let mut started: Option<Instant> = None;
    loop {
        if let Some(deadline) = limits.auth_deadline {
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
                if limits.line_expired(started, bytes.len()) {
                    return Err(partial_line_or(&bytes, "request line timeout expired"));
                }
                if shutdown_requested() && bytes.is_empty() {
                    return Ok((0, String::new(), None));
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            break;
        }
        started.get_or_insert_with(Instant::now);
        let through_newline = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|position| position + 1);
        let wanted = through_newline.unwrap_or(available.len());
        let capacity = (limits.max_bytes as usize + 1).saturating_sub(bytes.len());
        let consumed = wanted.min(capacity);
        bytes.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if large.is_none() && bytes.len() > LARGE_REQUEST_BYTES {
            // The wait is the server's doing: it does not count as time the
            // peer took to send the line, nor as a transaction left idle.
            let waiting = Instant::now();
            large = limits.large_requests.take(limits.line_timeout);
            if large.is_none() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ResourceBusy,
                    "too many large requests in progress; nothing was executed",
                ));
            }
            let waited = waiting.elapsed();
            started = started.map(|at| at + waited);
            txn_deadline = txn_deadline.map(|at| at + waited);
        }
        // A peer trickling a line byte by byte never hits a read timeout;
        // hold it to the same deadline as an idle one.
        if through_newline.is_none()
            && (txn_deadline.is_some_and(|limit| Instant::now() >= limit)
                || limits.line_expired(started, bytes.len()))
        {
            return Err(partial_line_or(&bytes, "transaction idle timeout expired"));
        }
        if through_newline.is_some_and(|wanted| consumed == wanted)
            || bytes.len() > limits.max_bytes as usize
        {
            break;
        }
    }
    let read = bytes.len();
    let line = String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok((read, line, large))
}

/// Applies the connection's auth state, then runs the request. Everything
/// before a successful `auth` on an untrusted transport is refused, so no
/// unauthenticated caller reaches the engine — not even `ping`.
#[cfg(test)]
fn dispatch(db: &Db, line: &str, auth: &Auth, authenticated: &mut bool) -> J {
    let mut txn = None;
    let mut cursor = None;
    let mut role = authenticated.then_some(Role::Admin);
    let mut state = AuthState {
        role: &mut role,
        failures: &mut 0,
    };
    let response = dispatch_with_txn(
        db,
        line,
        auth,
        &mut state,
        &mut txn,
        &mut cursor,
        OpSettings::default(),
    );
    *authenticated = role.is_some();
    response
}

/// One connection's progress through authentication.
struct AuthState<'a> {
    /// `None` until a token is accepted.
    role: &'a mut Option<Role>,
    /// Wrong tokens sent, also after authenticating: a connection with a
    /// limited token must not be a place to guess a stronger one.
    failures: &'a mut u32,
}

/// [`respond`], decoded from the bytes a client would receive.
#[cfg(test)]
fn dispatch_with_txn<'db>(
    db: &'db Db,
    line: &str,
    auth: &Auth,
    state: &mut AuthState<'_>,
    txn: &mut Option<Txn>,
    cursor: &mut Option<SidecarCursor<'db>>,
    settings: OpSettings<'_>,
) -> J {
    let response = respond(db, line, auth, state, txn, cursor, settings);
    serde_json::from_slice(&response.into_bytes()).expect("a response is valid JSON")
}

fn respond<'db>(
    db: &'db Db,
    line: &str,
    auth: &Auth,
    state: &mut AuthState<'_>,
    txn: &mut Option<Txn>,
    cursor: &mut Option<SidecarCursor<'db>>,
    settings: OpSettings<'_>,
) -> Response {
    let request: J = match serde_json::from_str(line) {
        Ok(j) => j,
        Err(e) => {
            return Response::Json(
                json!({"ok": false, "code": 8, "error": format!("bad request json: {e}")}),
            )
        }
    };
    let id = request.get("id").cloned();
    let op = request
        .get("op")
        .and_then(|o| o.as_str())
        .unwrap_or_default();

    let refusal = |code: u32, message: String| {
        let mut response = json!({"ok": false, "code": code, "error": message});
        if let (Some(id), Some(object)) = (id.clone(), response.as_object_mut()) {
            object.insert("id".into(), id);
        }
        Response::Json(response)
    };
    let auth_response = |ok: bool, message: &str| {
        let mut response = if ok {
            json!({"ok": true, "result": true})
        } else {
            json!({"ok": false, "code": AUTH_ERROR_CODE, "error": message})
        };
        if let (Some(id), Some(obj)) = (id.clone(), response.as_object_mut()) {
            obj.insert("id".into(), id);
        }
        Response::Json(response)
    };

    if op == "auth" {
        let Auth::Token(expected) = auth else {
            // Answering "ok" would let a client believe it authenticated
            // against something. Say plainly that this transport has no token.
            return auth_response(false, "this connection does not use token auth");
        };
        let supplied = request.get("token").and_then(|t| t.as_str()).unwrap_or("");
        if let Some(role) = expected.role_of(supplied) {
            *state.role = Some(role);
            return auth_response(true, "");
        }
        *state.failures += 1;
        // Do not distinguish "missing" from "wrong": both are one message.
        return auth_response(false, "invalid token");
    }

    let Some(role) = *state.role else {
        return auth_response(
            false,
            "authentication required: send {\"op\":\"auth\",\"token\":...} first",
        );
    };
    // `admin` may do everything: skip classifying, and parsing, its SQL.
    if role < Role::Admin {
        match required_role(op, &request) {
            Ok(needed) if role < needed => {
                return refusal(
                    PERMISSION_ERROR_CODE,
                    format!(
                        "permission denied: this needs a token with the '{}' role, and this \
                         connection has '{}'",
                        needed.name(),
                        role.name()
                    ),
                );
            }
            Ok(_) => {}
            Err(error) => return refusal(error.code(), error.to_string()),
        }
    }
    handle_request(db, request, id, txn, cursor, settings)
}

/// The deadline of a request, if it has one. `query_next` is not here: a
/// cursor keeps the deadline it was opened with. Neither are writes that are
/// already bounded by one row, nor maintenance.
fn statement_control(
    op: &str,
    request: &J,
    max: Option<Duration>,
) -> Result<Option<elitesql_core::QueryControl>, Error> {
    let default = match op {
        "query" | "query_open" => Some(DEFAULT_STATEMENT_TIMEOUT),
        "query_in_txn" | "search_vector" | "search_text" | "search_hybrid" => None,
        _ => return Ok(None),
    };
    let requested = request
        .get("timeout_ms")
        .map(|value| {
            value.as_u64().map(Duration::from_millis).ok_or_else(|| {
                Error::InvalidArgument("timeout_ms must be an unsigned integer".into())
            })
        })
        .transpose()?
        .or(default);
    let timeout = match (requested, max) {
        (Some(requested), Some(max)) => Some(requested.min(max)),
        (requested, max) => requested.or(max),
    };
    timeout
        .map(elitesql_core::QueryControl::with_timeout)
        .transpose()
}

/// Whether what this request allocates outlives it. By its first word: parsing
/// the statement would cost more than an occasional wrong guess.
fn lifetime_of(op: &str, request: &J) -> Lifetime {
    let writes =
        match op {
            "query" | "query_in_txn" => request
                .get("sql")
                .and_then(|sql| sql.as_str())
                .is_some_and(|sql| {
                    let word = sql.trim_start().split(|c: char| !c.is_ascii_alphabetic());
                    !word.take(1).any(|w| {
                        w.eq_ignore_ascii_case("select") || w.eq_ignore_ascii_case("explain")
                    })
                }),
            "txn_insert"
            | "txn_update"
            | "txn_delete"
            | "commit"
            | "checkpoint"
            | "compact"
            | "create_vector_index"
            | "create_text_index" => true,
            _ => false,
        };
    if writes {
        Lifetime::Kept
    } else {
        Lifetime::Passing
    }
}

fn handle_request<'db>(
    db: &'db Db,
    request: J,
    id: Option<J>,
    txn: &mut Option<Txn>,
    cursor: &mut Option<SidecarCursor<'db>>,
    settings: OpSettings<'_>,
) -> Response {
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
        return Response::Json(response);
    }
    crate::allocator::allocate_for(lifetime_of(op, &request));
    let _heavy = match settings.heavy_maintenance {
        Some(gate) if matches!(op, "compact" | "backup") => match gate.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(poison)) => Some(poison.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                let mut response = json!({
                    "ok": false,
                    "code": SERVER_BUSY_ERROR_CODE,
                    "error": "a compact or backup is already running; retry when it ends",
                });
                if let Some(id) = id {
                    response["id"] = id;
                }
                return Response::Json(response);
            }
        },
        _ => None,
    };
    let mut execute = || {
        let value: Result<J, Error> = match op {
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
                Some(sql) => {
                    return VectorEncoding::from_request(&request).and_then(|encoding| {
                        sidecar_query(db, sql, request.get("params"))
                            .map(|out| OpOutput::from_query(out, encoding))
                    })
                }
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
            "query_next" => {
                return (|| {
                    let requested = request
                        .get("max_rows")
                        .map(|value| {
                            value
                                .as_u64()
                                .and_then(|value| usize::try_from(value).ok())
                                .ok_or_else(|| {
                                    Error::InvalidArgument(
                                        "max_rows must be a positive integer".into(),
                                    )
                                })
                        })
                        .transpose()?
                        .unwrap_or(DEFAULT_CURSOR_ROWS);
                    if requested == 0 || requested > MAX_CURSOR_ROWS {
                        return Err(Error::InvalidArgument(format!(
                            "max_rows must be between 1 and {MAX_CURSOR_ROWS}"
                        )));
                    }
                    let active = cursor.as_mut().ok_or_else(|| {
                        Error::InvalidArgument("no active streaming cursor".into())
                    })?;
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
                    let next = sidecar_cursor_next(
                        active,
                        requested,
                        MAX_RESPONSE_BYTES.saturating_sub(overhead),
                    );
                    // A failed cursor is over, and must say so: kept, it would answer
                    // the next request with "done", as if its rows were complete. Only
                    // a row too large for the response leaves it usable.
                    if next.is_err() && active.pending.is_none() {
                        cursor.take();
                    }
                    let (rows, done) = next?;
                    let active = cursor.as_mut().expect("the cursor is still open");
                    let encoding = active.encoding;
                    if done {
                        cursor.take();
                    }
                    Ok(OpOutput::Rows(RowsOutput {
                        head: RowsHead::Done(done),
                        rows,
                        encoding,
                    }))
                })();
            }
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
            "query_in_txn" => {
                return (|| {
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
                    if matches!(&output, QueryOutput::Rows { rows, .. } if rows.len() > MAX_BUFFERED_ROWS)
                    {
                        return Err(Error::MemoryLimit(format!(
                    "buffered transaction query exceeds {MAX_BUFFERED_ROWS} rows; add LIMIT"
                )));
                    }
                    Ok(OpOutput::from_query(output, encoding))
                })()
            }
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
                Ok(
                    json!({"record": record.as_ref().map(|r| jsonio::record_to_json_with(r, encoding))}),
                )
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
            "backup" => sidecar_backup(db, &request, settings),
            other => Err(elitesql_core::Error::InvalidArgument(format!(
                "unknown op '{other}'"
            ))),
        };
        value.map(OpOutput::Json)
    };
    let result =
        statement_control(op, &request, settings.max_statement_timeout).and_then(|control| {
            match control {
                Some(control) => control.run(execute),
                None => execute(),
            }
        });
    let mut response = match result {
        Ok(OpOutput::Json(value)) => json!({"ok": true, "result": value}),
        Ok(OpOutput::Rows(output)) => return Response::Rows { id, output },
        Err(e) => json!({"ok": false, "code": e.code(), "error": e.to_string()}),
    };
    if let (Some(id), Some(obj)) = (id, response.as_object_mut()) {
        obj.insert("id".into(), id);
    }
    Response::Json(response)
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
fn sidecar_backup(db: &Db, request: &J, settings: OpSettings<'_>) -> Result<J, Error> {
    let dir = settings.backup_dir.ok_or_else(|| {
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
    let search_indexes = match request.get("search_indexes") {
        None | Some(J::Null) => true,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| Error::InvalidArgument("search_indexes must be true or false".into()))?,
    };
    if let Some(max) = settings.max_backups {
        let entries = std::fs::read_dir(dir)?.count();
        if entries >= max {
            return Err(Error::InvalidArgument(format!(
                "the backup directory already holds {entries} entries (--max-backups {max}); \
                 move or delete old backups first"
            )));
        }
    }
    let dst = dir.join(name);
    let report = db.backup_with(&dst, &elitesql_core::BackupOptions { search_indexes })?;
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
    let heap = crate::allocator::heap_bytes();
    // Where the memory is. The pools are the engine's own estimates; the
    // allocator figures cover the whole process, responses included, and are
    // null where they cannot be asked. Much retained and little in use is
    // memory the engine already freed.
    let memory = json!({
        "query_capacity_bytes": q.query_capacity_bytes,
        "index_delta_bytes": q.index_delta_bytes,
        "index_delta_peak_bytes": q.index_delta_peak_bytes,
        "index_delta_capacity_bytes": q.index_delta_capacity_bytes,
        "maintenance_in_use_bytes": q.maintenance_in_use_bytes,
        "maintenance_peak_bytes": q.maintenance_peak_bytes,
        "maintenance_capacity_bytes": q.maintenance_capacity_bytes,
        "vector_run_metadata_bytes": m.vector_run_metadata_bytes,
        "allocator_in_use_bytes": heap.map(|(in_use, _)| in_use),
        "allocator_retained_bytes": heap.map(|(_, retained)| retained),
    });
    let us = |d: std::time::Duration| d.as_micros() as u64;
    let fence = db.write_fence();
    json!({
        "writable": fence.is_none(),
        "fenced": fence,
        "checkpoint_failures": m.checkpoint_failures,
        "maintenance_panics": m.maintenance_panics,
        "handler_panics": HANDLER_PANICS.load(Ordering::Acquire),
        "auth_failures": AUTH_FAILURES.load(Ordering::Acquire),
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
        "memory": memory,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_allocate_to_keep_and_reads_to_free() {
        let of = |op: &str, sql: &str| lifetime_of(op, &json!({"op": op, "sql": sql}));
        for sql in ["SELECT 1", "  select(1)", "\nExplain SELECT 1"] {
            assert_eq!(of("query", sql), Lifetime::Passing, "{sql}");
        }
        for sql in ["INSERT INTO t VALUES (1)", "update t SET a = 1", "selected"] {
            assert_eq!(of("query_in_txn", sql), Lifetime::Kept, "{sql}");
        }
        assert_eq!(of("commit", ""), Lifetime::Kept);
        assert_eq!(of("query_open", "SELECT 1"), Lifetime::Passing);
        assert_eq!(of("backup", ""), Lifetime::Passing);
    }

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
            dispatch_with_txn(
                db,
                &request.to_string(),
                &Auth::Trusted,
                &mut AuthState {
                    role: &mut Some(Role::Admin),
                    failures: &mut 0,
                },
                txn,
                cursor,
                OpSettings::default(),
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
        let (mut txn, mut cursor) = (None, None);
        dispatch_with_txn(
            db,
            &request.to_string(),
            &Auth::Trusted,
            &mut AuthState {
                role: &mut Some(Role::Admin),
                failures: &mut 0,
            },
            &mut txn,
            &mut cursor,
            OpSettings {
                backup_dir,
                ..OpSettings::default()
            },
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
        let mut transaction = None;
        let mut cursor = None;
        let opened = dispatch_with_txn(
            &db,
            &json!({"op": "query_open", "sql": "SELECT id, n FROM docs"}).to_string(),
            &Auth::Trusted,
            &mut AuthState {
                role: &mut Some(Role::Admin),
                failures: &mut 0,
            },
            &mut transaction,
            &mut cursor,
            OpSettings::default(),
        );
        assert_eq!(opened["result"]["columns"], json!(["id", "n"]));

        let mut rows = Vec::new();
        loop {
            let batch = dispatch_with_txn(
                &db,
                &json!({"op": "query_next", "max_rows": 127}).to_string(),
                &Auth::Trusted,
                &mut AuthState {
                    role: &mut Some(Role::Admin),
                    failures: &mut 0,
                },
                &mut transaction,
                &mut cursor,
                OpSettings::default(),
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
    fn rows_are_written_with_the_same_bytes_as_a_json_tree() {
        let rows = vec![
            vec![
                Value::Null,
                Value::Bool(true),
                Value::Int64(-7),
                Value::Int64(i64::MAX),
                Value::Float64(1.0),
                Value::Float64(f64::NAN),
            ],
            vec![
                Value::Text("ñ \"quoted\" \\ \n \u{1} 😀".into()),
                Value::Blob(vec![0, 255]),
                Value::Timestamp(1_766_000_000_000_000),
                Value::Json(json!({"b": [1, null], "a": 9_007_199_254_740_993_i64})),
                Value::Json(json!({"b": 1, "a": "x"})),
                Value::Vector(vec![0.1, -2.5]),
            ],
            vec![],
        ];
        for encoding in [
            VectorEncoding::List,
            VectorEncoding::F32,
            VectorEncoding::F16,
        ] {
            for rows in [rows.clone(), Vec::new()] {
                for id in [None, Some(json!("a\"b")), Some(J::Null)] {
                    let cells = rows_to_json(&rows, encoding);
                    let columns = vec!["n".to_owned(), "a \"b\"".to_owned()];
                    for (head, mut tree) in [
                        (
                            RowsHead::Columns(columns.clone()),
                            json!({"ok": true, "result": {"columns": columns, "rows": cells}}),
                        ),
                        (
                            RowsHead::Done(false),
                            json!({"ok": true, "result": {"rows": cells, "done": false}}),
                        ),
                    ] {
                        if let Some(id) = &id {
                            tree["id"] = id.clone();
                        }
                        let response = Response::Rows {
                            id: id.clone(),
                            output: RowsOutput {
                                head,
                                rows: rows.clone(),
                                encoding,
                            },
                        };
                        assert_eq!(
                            String::from_utf8(response.into_bytes()).unwrap(),
                            tree.to_string()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn oversized_rows_are_replaced_by_an_error_with_the_request_id() {
        let response = Response::Rows {
            id: Some(json!(42)),
            output: RowsOutput {
                head: RowsHead::Columns(vec!["body".into()]),
                rows: vec![vec![Value::Text("x".repeat(MAX_RESPONSE_BYTES / 2))]; 3],
                encoding: VectorEncoding::List,
            },
        };
        let decoded: J = serde_json::from_slice(&response.into_bytes()).unwrap();
        assert_eq!(decoded["ok"], false);
        assert_eq!(decoded["code"], 8);
        assert_eq!(decoded["id"], 42);
        assert!(decoded["error"].as_str().unwrap().contains("query_open"));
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
        let mut txn = None;
        let mut cursor = None;
        let mut call = |request: J, txn: &mut Option<Txn>| {
            dispatch_with_txn(
                &db,
                &request.to_string(),
                &Auth::Trusted,
                &mut AuthState {
                    role: &mut Some(Role::Admin),
                    failures: &mut 0,
                },
                txn,
                &mut cursor,
                OpSettings::default(),
            )
        };

        assert_eq!(call(json!({"op": "begin"}), &mut txn)["ok"], true);
        let inserted = call(
            json!({
                "op": "query_in_txn",
                "sql": "INSERT INTO docs (title, done) VALUES (%s, %s) RETURNING id, doc_id",
                "params": ["contract", false]
            }),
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
                &mut txn,
            )["ok"],
            true
        );
        assert!(
            db.scan("docs").unwrap().is_empty(),
            "uncommitted row leaked"
        );
        assert_eq!(call(json!({"op": "commit"}), &mut txn)["ok"], true);
        let selected = db.query("SELECT doc_id, done FROM docs").unwrap();
        assert_eq!(
            jsonio::output_to_json(&selected)["rows"][0],
            json!([1, true])
        );

        call(json!({"op": "begin"}), &mut txn);
        call(
            json!({
                "op": "txn_insert", "table": "docs",
                "record": {"title": "rollback", "done": false}
            }),
            &mut txn,
        );
        call(json!({"op": "rollback"}), &mut txn);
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

    /// A peer that keeps sending bytes never hits a socket timeout, so only a
    /// deadline for the whole line can release its connection.
    #[test]
    fn an_authenticated_line_that_never_ends_is_cut_off() {
        for trickle in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = Arc::new(Db::create(dir.path().join("partial-line.esql")).unwrap());
            let (server, mut client) = UnixStream::pair().unwrap();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let config = ConnConfig {
                    line_timeout: Duration::from_millis(100),
                    ..ConnConfig::from_options(&ServeOptions::default())
                };
                handle_connection_with(db, server, Auth::Trusted, config, Admission::untracked());
                done_tx.send(()).unwrap();
            });
            client.write_all(b"{").unwrap();
            let give_up = Instant::now() + Duration::from_secs(10);
            let mut finished = false;
            while !finished && Instant::now() < give_up {
                if trickle {
                    let _ = client.write_all(b" ");
                }
                finished = done_rx.recv_timeout(Duration::from_millis(20)).is_ok();
            }
            drop(client);
            worker.join().unwrap();
            assert!(
                finished,
                "a partial line held its connection (trickle: {trickle})"
            );
        }
    }

    #[test]
    fn a_large_line_earns_time_as_it_arrives() {
        let limits = LineLimits {
            max_bytes: MAX_REQUEST_BYTES,
            auth_deadline: None,
            idle_deadline: None,
            line_timeout: Duration::ZERO,
            large_requests: &LargeRequests::default(),
        };
        let started = Some(Instant::now());
        assert!(limits.line_expired(started, 1));
        assert!(!limits.line_expired(started, MAX_REQUEST_BYTES as usize));
        assert!(!limits.line_expired(None, 0), "no line has started");
    }

    #[test]
    fn the_server_maximum_caps_what_a_request_asks_for() {
        let second = Duration::from_secs(1);
        let timeout = |op: &str, asked: Option<u64>, max: Option<Duration>| {
            let mut request = json!({"op": op});
            if let Some(ms) = asked {
                request["timeout_ms"] = json!(ms);
            }
            statement_control(op, &request, max)
                .unwrap()
                .and_then(|control| control.remaining())
        };
        for op in [
            "query",
            "query_open",
            "query_in_txn",
            "search_vector",
            "search_text",
            "search_hybrid",
        ] {
            assert!(
                timeout(op, Some(86_400_000), Some(second)).unwrap() <= second,
                "{op}"
            );
            assert!(timeout(op, None, Some(second)).unwrap() <= second, "{op}");
            let asked = timeout(op, Some(500), Some(second)).unwrap();
            assert!(asked <= Duration::from_millis(500), "{op}");
            assert!(timeout(op, Some(500), None).is_some(), "{op}");
        }
        // Without the option nothing changes for clients that ask for nothing.
        assert!(timeout("query", None, None).unwrap() > Duration::from_secs(20));
        assert!(timeout("search_text", None, None).is_none());
        assert!(timeout("compact", None, Some(second)).is_none());
    }

    /// "done" after an interruption would pass off part of the rows as all.
    #[test]
    fn an_interrupted_cursor_does_not_look_finished() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("cut-cursor.esql")).unwrap();
        db.query("CREATE TABLE t (n int)").unwrap();
        db.query("INSERT INTO t (n) VALUES (1), (2), (3)").unwrap();
        let (mut txn, mut cursor) = (None, None);
        let mut call = |request: J| {
            dispatch_with_txn(
                &db,
                &request.to_string(),
                &Auth::Trusted,
                &mut AuthState {
                    role: &mut Some(Role::Admin),
                    failures: &mut 0,
                },
                &mut txn,
                &mut cursor,
                OpSettings {
                    max_statement_timeout: Some(Duration::from_millis(200)),
                    ..OpSettings::default()
                },
            )
        };
        let opened =
            call(json!({"op": "query_open", "sql": "SELECT n FROM t", "timeout_ms": 60_000}));
        assert_eq!(opened["ok"], true, "{opened}");
        let first = call(json!({"op": "query_next", "max_rows": 1}));
        assert_eq!(first["result"]["done"], false, "{first}");
        std::thread::sleep(Duration::from_millis(250));
        let cut = call(json!({"op": "query_next", "max_rows": 1}));
        assert_eq!(cut["code"], 18, "{cut}");
        let after = call(json!({"op": "query_next", "max_rows": 1}));
        assert_eq!(after["ok"], false, "{after}");
    }

    #[test]
    fn a_large_request_waits_for_a_place_and_small_ones_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("large.esql")).unwrap());
        let limits = Arc::new(ServerLimits {
            large_requests: LargeRequests::new(1),
            ..ServerLimits::default()
        });
        let connect = |line_timeout| {
            let (server, client) = UnixStream::pair().unwrap();
            let config = ConnConfig {
                line_timeout,
                shared: limits.clone(),
                ..ConnConfig::from_options(&ServeOptions::default())
            };
            let db = db.clone();
            std::thread::spawn(move || {
                handle_connection_with(db, server, Auth::Trusted, config, Admission::untracked())
            });
            client
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            (BufReader::new(client.try_clone().unwrap()), client)
        };
        let small = json!({"op": "ping"});
        let large = json!({"op": "ping", "pad": "x".repeat(LARGE_REQUEST_BYTES * 2)});
        let held = limits.large_requests.take(Duration::ZERO).unwrap();

        let (mut responses, mut client) = connect(Duration::from_millis(50));
        assert_eq!(
            socket_call(&mut client, &mut responses, small.clone())["result"],
            "pong"
        );
        // The server refuses part way through the line, so this write may fail.
        let _ = writeln!(client, "{large}");
        let mut refused = String::new();
        if responses.read_line(&mut refused).is_ok() && !refused.is_empty() {
            assert_eq!(serde_json::from_str::<J>(&refused).unwrap()["code"], 22);
        }

        let (mut responses, mut client) = connect(LINE_TIMEOUT);
        let sender = std::thread::spawn(move || socket_call(&mut client, &mut responses, large));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!sender.is_finished(), "it must wait for the place");
        drop(held);
        assert_eq!(sender.join().unwrap()["result"], "pong");
        // The answered request gave its place back.
        assert!(limits
            .large_requests
            .take(Duration::from_secs(10))
            .is_some());
    }

    #[test]
    fn maintenance_is_one_at_a_time_and_backups_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let backups = dir.path().join("backups");
        std::fs::create_dir(&backups).unwrap();
        let db = Db::create(dir.path().join("live.esql")).unwrap();
        let gate = std::sync::Mutex::new(());
        let call = |request: J| {
            dispatch_with_txn(
                &db,
                &request.to_string(),
                &Auth::Trusted,
                &mut AuthState {
                    role: &mut Some(Role::Admin),
                    failures: &mut 0,
                },
                &mut None,
                &mut None,
                OpSettings {
                    backup_dir: Some(&backups),
                    max_backups: Some(1),
                    heavy_maintenance: Some(&gate),
                    ..OpSettings::default()
                },
            )
        };
        let running = gate.lock().unwrap();
        assert_eq!(call(json!({"op": "compact", "id": 4}))["code"], 22);
        assert_eq!(call(json!({"op": "backup", "name": "one"}))["code"], 22);
        assert_eq!(call(json!({"op": "ping"}))["ok"], true);
        drop(running);
        assert_eq!(call(json!({"op": "compact"}))["ok"], true);
        assert_eq!(call(json!({"op": "backup", "name": "one"}))["ok"], true);
        let full = call(json!({"op": "backup", "name": "two"}));
        assert_eq!(full["code"], 8, "{full}");
        assert!(backups.join("one").exists() && !backups.join("two").exists());
    }

    /// Every op of the protocol against every role. Only the refusal is
    /// checked for allowed ops: some then fail for reasons of their own.
    #[test]
    fn each_role_reaches_only_its_own_operations() {
        let sql = |op: &str, sql: &str| json!({"op": op, "sql": sql});
        let mut cases = vec![
            (Role::Admin, sql("query", "CREATE TABLE u (n int)")),
            (Role::Admin, sql("query", "DROP TABLE t")),
            (Role::Admin, sql("query", "/* SELECT */ drop table t")),
            (Role::Admin, sql("query", "ALTER TABLE t ADD COLUMN m int")),
            (Role::Admin, sql("query_in_txn", "DROP TABLE t")),
            (Role::Admin, sql("query_open", "DROP TABLE t")),
            (Role::Write, sql("query", "INSERT INTO t (n) VALUES (1)")),
            (Role::Write, sql("query", "UPDATE t SET n = 2")),
            (Role::Write, sql("query", "DELETE FROM t")),
            (Role::Write, sql("query_in_txn", "DELETE FROM t")),
            (Role::Write, sql("query_open", "DELETE FROM t")),
            (Role::Read, sql("query", "SELECT n FROM t")),
            (Role::Read, sql("query", "EXPLAIN SELECT n FROM t")),
            (Role::Read, sql("query_in_txn", "SELECT n FROM t")),
            (Role::Read, sql("query_open", "SELECT n FROM t")),
        ];
        for (role, ops) in [
            (
                Role::Read,
                &[
                    "ping",
                    "health",
                    "stats",
                    "query_next",
                    "query_close",
                    "search_vector",
                    "search_text",
                    "search_hybrid",
                    "begin",
                    "txn_get",
                    "commit",
                    "rollback",
                ][..],
            ),
            (Role::Write, &["txn_insert", "txn_update", "txn_delete"]),
            (
                Role::Admin,
                &[
                    "checkpoint",
                    "compact",
                    "backup",
                    "create_vector_index",
                    "create_text_index",
                    "an_op_nobody_classified",
                ],
            ),
        ] {
            cases.extend(ops.iter().map(|op| (role, json!({"op": op}))));
        }
        let fresh = || {
            let dir = tempfile::tempdir().unwrap();
            let db = Db::create(dir.path().join("roles.esql")).unwrap();
            db.query("CREATE TABLE t (n int)").unwrap();
            db.query("INSERT INTO t (n) VALUES (1)").unwrap();
            (dir, db)
        };
        // Refused requests and reads must leave this one as it is; only a
        // change that is allowed gets a database of its own.
        let (_dir, unchanged) = fresh();
        for (needed, request) in cases {
            for role in [Role::Read, Role::Write, Role::Admin] {
                let own = (role >= needed && needed > Role::Read).then(fresh);
                let db = own.as_ref().map_or(&unchanged, |(_, db)| db);
                let mut request = request.clone();
                request["id"] = json!(7);
                let response = dispatch_with_txn(
                    db,
                    &request.to_string(),
                    &Auth::Trusted,
                    &mut AuthState {
                        role: &mut Some(role),
                        failures: &mut 0,
                    },
                    &mut None,
                    &mut None,
                    OpSettings::default(),
                );
                assert_eq!(response["id"], 7);
                assert_eq!(
                    response["code"] == PERMISSION_ERROR_CODE,
                    role < needed,
                    "{role:?}: {request} -> {response}"
                );
                if role < needed {
                    let QueryOutput::Rows { rows, .. } = db.query("SELECT n FROM t").unwrap()
                    else {
                        panic!("expected rows");
                    };
                    assert_eq!(rows, vec![vec![Value::Int64(1)]], "{role:?}: {request}");
                }
            }
        }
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
        (
            dir,
            db,
            Auth::Token(Arc::new(Tokens(vec![(Role::Admin, "s3cr3t".into())]))),
        )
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
            Arc::new(Connections {
                serving: AtomicUsize::new(0),
                max_serving: 1,
                unauthenticated: AtomicUsize::new(0),
                max_unauthenticated: 1,
            }),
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
    fn ambiguous_or_useless_role_tokens_refuse_to_start() {
        let start = |options: ServeOptions| {
            let dir = tempfile::tempdir().unwrap();
            let db = Db::create(dir.path().join("tokens.esql")).unwrap();
            serve(db, options).unwrap_err()
        };
        let tcp = || ServeOptions {
            tcp: Some("127.0.0.1:0".into()),
            token: Some("same".into()),
            ..ServeOptions::default()
        };
        let error = start(ServeOptions {
            read_token: Some("same".into()),
            ..tcp()
        });
        assert!(error.contains("are the same"), "{error}");
        let error = start(ServeOptions {
            write_token: Some(" ".into()),
            ..tcp()
        });
        assert!(error.contains("write token is empty"), "{error}");
        let error = start(ServeOptions {
            socket_path: Some("/nonexistent/unused.sock".into()),
            read_token: Some("reader".into()),
            ..ServeOptions::default()
        });
        assert!(error.contains("need --tcp"), "{error}");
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
