//! `elitesql serve --tcp` over a real socket.
//!
//! The unit tests in `serve.rs` cover the auth decision; this one covers the
//! wiring around it — that the process binds, that a client on the other end of
//! a TCP connection gets through the handshake, and that the connection cap
//! actually refuses rather than queues.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Server {
    child: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_elitesql")
}

/// Starts the sidecar on a port the server picks itself and waits until it
/// listens.
///
/// Choosing a free port in the test and handing it to the server raced: the
/// port was released before the server bound it, and under parallel tests the
/// OS could hand it to another socket meanwhile. The server then failed with
/// "address already in use" while the readiness probe connected to whatever
/// held the port, and the test failed later with a refused or reset
/// connection. Binding port 0 leaves no gap; the server reports the port it
/// got on stderr once the socket is listening, so no probe connection is
/// needed either.
fn start(dir: &std::path::Path, token: &str, extra: &[&str]) -> Server {
    let db = dir.join("serve.esql");
    let mut command = Command::new(binary());
    command
        .arg("--create")
        .arg("serve")
        .arg(&db)
        .arg("--tcp")
        .arg("127.0.0.1:0")
        .args(extra)
        .env("ELITESQL_TOKEN", token)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn elitesql serve");
    let stderr = child.stderr.take().unwrap();
    // Built before waiting, so a failed startup still kills the process.
    let mut server = Server { child, port: 0 };

    // Read stderr on a thread: the wait below needs a deadline, and after
    // startup the pipe must keep draining (the server logs refusals there)
    // or a full pipe would block it.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            let _ = tx.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                if let Some(address) = line.strip_prefix("elitesql serve: listening on tcp://") {
                    server.port = address
                        .rsplit(':')
                        .next()
                        .and_then(|port| port.parse().ok())
                        .unwrap_or_else(|| panic!("unexpected listening line: {line}"));
                    return server;
                }
                seen.push(line);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("sidecar did not start listening within 10 s; stderr: {seen:?}")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("sidecar exited before listening; stderr: {seen:?}")
            }
        }
    }
}

struct Client {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Client {
    fn connect(port: u16) -> Client {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Client {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
        }
    }

    fn call(&mut self, request: serde_json::Value) -> serde_json::Value {
        writeln!(self.writer, "{request}").unwrap();
        self.writer.flush().unwrap();
        self.read()
    }

    /// Reads one response without sending anything. The server pushes a
    /// refusal on accept when the connection cap is reached, so a test that
    /// wrote first would race the close that follows it.
    fn read(&mut self) -> serde_json::Value {
        self.try_read().unwrap()
    }

    /// Like `read`, but a transport error (the server closed a refused
    /// connection while our request was still in flight) is returned so a
    /// retry loop can treat it as "not admitted yet".
    fn try_read(&mut self) -> std::io::Result<serde_json::Value> {
        let mut line = String::new();
        self.reader.read_line(&mut line)?;
        Ok(serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad response {line:?}: {e}")))
    }

    fn try_call(&mut self, request: serde_json::Value) -> std::io::Result<serde_json::Value> {
        writeln!(self.writer, "{request}")?;
        self.writer.flush()?;
        self.try_read()
    }
}

#[test]
fn a_tcp_client_authenticates_then_queries() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path(), "s3cr3t", &[]);
    let mut client = Client::connect(server.port);

    // Refused before the handshake.
    assert_eq!(client.call(serde_json::json!({"op": "ping"}))["ok"], false);

    let authed = client.call(serde_json::json!({"op": "auth", "token": "s3cr3t"}));
    assert_eq!(authed["ok"], true, "{authed}");

    let created = client.call(serde_json::json!({
        "op": "query",
        "sql": "CREATE TABLE t (name text, n int64)"
    }));
    assert_eq!(created["ok"], true, "{created}");

    let inserted = client.call(serde_json::json!({
        "op": "query",
        "sql": "INSERT INTO t (name, n) VALUES (%s, %s)",
        "params": ["ana", 42]
    }));
    assert_eq!(inserted["ok"], true, "{inserted}");

    let selected = client.call(serde_json::json!({
        "op": "query",
        "sql": "SELECT name, n FROM t WHERE n = 42"
    }));
    assert_eq!(selected["result"]["rows"][0][0], "ana");
    assert_eq!(selected["result"]["rows"][0][1], 42);

    // An engine error crosses the wire with its own code, not the auth code.
    let missing = client.call(serde_json::json!({
        "op": "query",
        "sql": "SELECT * FROM no_such_table"
    }));
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["code"], 4);
}

/// Authentication is per connection: a second client must do its own handshake.
#[test]
fn authentication_does_not_carry_across_connections() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path(), "s3cr3t", &[]);

    let mut first = Client::connect(server.port);
    assert_eq!(
        first.call(serde_json::json!({"op": "auth", "token": "s3cr3t"}))["ok"],
        true
    );

    let mut second = Client::connect(server.port);
    let response = second.call(serde_json::json!({"op": "ping"}));
    assert_eq!(response["ok"], false);
    assert_eq!(response["code"], 20);
}

#[test]
fn a_wrong_token_leaves_the_connection_closed_for_business() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path(), "s3cr3t", &[]);
    let mut client = Client::connect(server.port);

    let denied = client.call(serde_json::json!({"op": "auth", "token": "guess"}));
    assert_eq!(denied["ok"], false);
    assert_eq!(denied["error"], "invalid token");

    // Still refused afterwards, and a retry with the right token is allowed:
    // a failed attempt must not lock the connection out permanently either.
    assert_eq!(client.call(serde_json::json!({"op": "ping"}))["ok"], false);
    assert_eq!(
        client.call(serde_json::json!({"op": "auth", "token": "s3cr3t"}))["ok"],
        true
    );
    assert_eq!(
        client.call(serde_json::json!({"op": "ping"}))["result"],
        "pong"
    );
}

/// Unlimited attempts on one connection let a peer try tens of thousands of
/// tokens per second: the third failure ends the connection.
#[test]
fn repeated_wrong_tokens_close_the_connection_and_are_counted() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path(), "s3cr3t", &[]);
    let mut client = Client::connect(server.port);
    for attempt in 0..3 {
        let denied = client.call(serde_json::json!({"op": "auth", "token": "guess"}));
        assert_eq!(denied["code"], 20, "attempt {attempt}: {denied}");
    }
    // Even the right token gets no answer now. Sending it is what tells this
    // limit apart from the authentication deadline, which also closes.
    let _ = writeln!(
        client.writer,
        "{}",
        serde_json::json!({"op": "auth", "token": "s3cr3t"})
    );
    assert_closed(&mut client);

    // Only that connection is affected, and the operator can see it happened.
    let mut good = admit(server.port, "s3cr3t");
    let stats = good.call(serde_json::json!({"op": "stats"}));
    assert_eq!(stats["result"]["auth_failures"], 3, "{stats}");
}

/// The three token files end to end, and the way around them: guessing a
/// stronger token from a connection that already has a weaker one.
#[test]
fn token_files_give_each_client_its_own_role() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, format!("{name}-secret\n")).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let (write, read) = (file("writer"), file("reader"));
    let server = start(
        dir.path(),
        "admin-secret",
        &["--write-token-file", &write, "--read-token-file", &read],
    );
    let sql = |sql: &str| serde_json::json!({"op": "query", "sql": sql});

    let mut admin = admit(server.port, "admin-secret");
    assert_eq!(admin.call(sql("CREATE TABLE t (n int)"))["ok"], true);

    let mut writer = admit(server.port, "writer-secret");
    assert_eq!(writer.call(sql("DROP TABLE t"))["code"], 23);
    // A refusal inside a transaction does not lose what it staged.
    assert_eq!(writer.call(serde_json::json!({"op": "begin"}))["ok"], true);
    let insert = serde_json::json!({"op": "query_in_txn", "sql": "INSERT INTO t (n) VALUES (1)"});
    assert_eq!(writer.call(insert)["ok"], true);
    assert_eq!(
        writer.call(serde_json::json!({"op": "compact"}))["code"],
        23
    );
    assert_eq!(writer.call(serde_json::json!({"op": "commit"}))["ok"], true);

    let mut reader = admit(server.port, "reader-secret");
    assert_eq!(reader.call(sql("DELETE FROM t"))["code"], 23);
    let rows = reader.call(sql("SELECT n FROM t"));
    assert_eq!(rows["result"]["rows"], serde_json::json!([[1]]), "{rows}");

    for _ in 0..3 {
        let denied = reader.call(serde_json::json!({"op": "auth", "token": "guess"}));
        assert_eq!(denied["code"], 20, "{denied}");
    }
    let _ = writeln!(reader.writer, "{}", serde_json::json!({"op": "ping"}));
    assert_closed(&mut reader);
}

/// Before authenticating, a peer may only make the server buffer a small line.
#[test]
fn an_unauthenticated_line_is_limited_to_a_few_kib() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path(), "s3cr3t", &[]);
    let mut client = Client::connect(server.port);
    // No newline: the server must refuse on size, not wait for the line.
    client.writer.write_all(&[b'x'; 4097]).unwrap();
    let refused = client.read();
    assert_eq!(refused["code"], 8, "{refused}");
    assert_closed(&mut client);

    // The full request limit applies once authenticated.
    let mut good = admit(server.port, "s3cr3t");
    let pong = good.call(serde_json::json!({"op": "ping", "pad": "x".repeat(1024 * 1024)}));
    assert_eq!(pong["result"], "pong", "{pong}");
}

/// A configured token longer than the usual limit must still be usable.
#[test]
fn a_very_long_token_still_authenticates() {
    let dir = tempfile::tempdir().unwrap();
    let token = "t".repeat(10_000);
    let server = start(dir.path(), &token, &[]);
    admit(server.port, &token);
}

fn assert_closed(client: &mut Client) {
    let mut rest = String::new();
    match client.reader.read_line(&mut rest) {
        Ok(read) => assert_eq!(read, 0, "still open: {rest}"),
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset, "{error}"),
    }
}

/// The cap exists so a reachable port cannot exhaust the process's threads.
#[test]
fn the_connection_cap_refuses_instead_of_queueing() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path(), "s3cr3t", &["--max-connections", "2"]);

    // Hold the cap open with two live connections.
    let mut held = Vec::new();
    for _ in 0..2 {
        held.push(admit(server.port, "s3cr3t"));
    }

    // The third is answered with a refusal rather than left hanging. Both held
    // connections completed a round trip, so the server has counted them.
    let mut extra = Client::connect(server.port);
    let refusal = extra.read();
    assert_eq!(refusal["ok"], false, "{refusal}");
    assert!(
        refusal["error"]
            .as_str()
            .unwrap_or_default()
            .contains("too many connections"),
        "{refusal}"
    );

    // Freeing a slot lets a new client in again.
    drop(held.pop());
    admit(server.port, "s3cr3t");
}

/// Anyone who can reach the port can open connections, with no token: they
/// must not take the places of the clients, nor stall the accept loop.
#[test]
fn unauthenticated_connections_do_not_take_the_clients_places() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path(), "s3cr3t", &["--max-connections", "4"]);
    let mut working = admit(server.port, "s3cr3t");

    // More than every place there is. Each is answered or left waiting.
    let idle: Vec<_> = (0..40)
        .map(|_| TcpStream::connect(("127.0.0.1", server.port)).unwrap())
        .collect();
    assert_eq!(
        working.call(serde_json::json!({"op": "ping"}))["result"],
        "pong"
    );
    drop(idle);
    // All four places are still for clients: three more fit beside `working`.
    let _clients: Vec<_> = (0..3).map(|_| admit(server.port, "s3cr3t")).collect();
    let refused = Client::connect(server.port).read();
    assert_eq!(refused["code"], 22, "{refused}");
}

/// Connects and authenticates, retrying while the server is at its cap: until
/// a closed connection's thread has released its slot, the server still
/// refuses; if our auth line raced that refusal's close, the read reports a
/// reset instead. Both mean "try again".
fn admit(port: u16, token: &str) -> Client {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut c = Client::connect(port);
        match c.try_call(serde_json::json!({"op": "auth", "token": token})) {
            Ok(response) if response["ok"] == true => return c,
            Ok(response) => assert!(Instant::now() < deadline, "slot never freed: {response}"),
            Err(error) => assert!(Instant::now() < deadline, "slot never freed: {error}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// --- transport parity ---------------------------------------------------------

/// Owns the Unix-socket sidecar process, so a failed startup wait does not
/// leave it running behind the test.
struct UnixServer {
    child: Child,
}

impl Drop for UnixServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Starts the sidecar on a Unix socket. The path lives in the short-lived
/// temp dir because AF_UNIX paths are capped around 104 bytes.
fn start_unix(socket: &std::path::Path, db: &std::path::Path) -> UnixServer {
    let child = Command::new(binary())
        .arg("--create")
        .arg("serve")
        .arg(db)
        .arg(socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn elitesql serve");
    let server = UnixServer { child };
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            return server;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("sidecar did not start listening on {socket:?}");
}

/// Every generated id differs between two runs, so compare shapes rather than
/// values: a ULID becomes "<id>" wherever one appears.
fn normalize(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) if s.len() == 26 && s.chars().all(|c| c.is_alphanumeric()) => {
            serde_json::json!("<id>")
        }
        serde_json::Value::Array(items) => items.iter().map(normalize).collect(),
        serde_json::Value::Object(fields) => fields
            .iter()
            .map(|(k, v)| (k.clone(), normalize(v)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// The operations a client would actually perform, covering DDL, writes,
/// parameters, reads, aggregates, planning and both kinds of failure.
fn parity_script() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({"op": "ping"}),
        serde_json::json!({"op": "query", "sql": "CREATE TABLE users (name text NOT NULL, email text, age int64)"}),
        serde_json::json!({"op": "query", "sql": "CREATE UNIQUE INDEX ON users (email)"}),
        serde_json::json!({"op": "query", "sql": "INSERT INTO users (name, email, age) VALUES (%s, %s, %s)", "params": ["ana", "ana@x.com", 30]}),
        serde_json::json!({"op": "query", "sql": "INSERT INTO users (name, email, age) VALUES (%(n)s, %(e)s, %(a)s)", "params": {"n": "bob", "e": "bob@x.com", "a": 25}}),
        serde_json::json!({"op": "query", "sql": "SELECT name, age FROM users ORDER BY age DESC"}),
        serde_json::json!({"op": "query", "sql": "SELECT name FROM users WHERE email = %s", "params": ["ana@x.com"]}),
        serde_json::json!({"op": "query", "sql": "SELECT count(*), sum(age) FROM users"}),
        // Three-valued logic must not depend on the transport either.
        serde_json::json!({"op": "query", "sql": "SELECT name FROM users WHERE NOT age = 30"}),
        serde_json::json!({"op": "query", "sql": "EXPLAIN SELECT name FROM users WHERE email = %s", "params": ["ana@x.com"]}),
        serde_json::json!({"op": "query", "sql": "UPDATE users SET age = 31 WHERE name = 'ana'"}),
        serde_json::json!({"op": "query", "sql": "DELETE FROM users WHERE name = 'bob'"}),
        // Both failure kinds: an engine error and a rejected statement.
        serde_json::json!({"op": "query", "sql": "SELECT * FROM missing"}),
        serde_json::json!({"op": "query", "sql": "SELECT name FROM users LIMIT 10, 20"}),
        serde_json::json!({"op": "query", "sql": "INSERT INTO users (name, email) VALUES ('eva', 'ana@x.com')"}),
        serde_json::json!({"op": "checkpoint"}),
    ]
}

/// The promise the documentation makes: the transport carries the protocol and
/// nothing else. Same requests, same responses — only latency and the auth
/// handshake differ.
#[test]
fn tcp_and_unix_answer_identically() {
    let dir = tempfile::tempdir().unwrap();

    let tcp_server = start(dir.path(), "s3cr3t", &[]);
    let mut tcp = Client::connect(tcp_server.port);
    assert_eq!(
        tcp.call(serde_json::json!({"op": "auth", "token": "s3cr3t"}))["ok"],
        true
    );
    let over_tcp: Vec<serde_json::Value> = parity_script()
        .iter()
        .map(|r| normalize(&tcp.call(r.clone())))
        .collect();

    // A separate directory: one process owns a database, so the two servers
    // cannot share one. Identical schema and statements, identical answers.
    let unix_dir = tempfile::tempdir().unwrap();
    let socket = unix_dir.path().join("s");
    let unix_server = start_unix(&socket, &unix_dir.path().join("serve.esql"));
    let stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    let over_unix: Vec<serde_json::Value> = parity_script()
        .iter()
        .map(|request| {
            writeln!(writer, "{request}").unwrap();
            writer.flush().unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            normalize(&serde_json::from_str(&line).unwrap())
        })
        .collect();
    drop(unix_server);

    for ((request, tcp), unix) in parity_script().iter().zip(&over_tcp).zip(&over_unix) {
        assert_eq!(
            tcp, unix,
            "transports disagree on {request}:\n  tcp:  {tcp}\n  unix: {unix}"
        );
    }

    // Two identical lists of failures would also compare equal, so check the
    // script actually exercised the engine before believing the comparison.
    let script = parity_script();
    assert_eq!(over_tcp.len(), script.len());
    let succeeded = over_tcp.iter().filter(|r| r["ok"] == true).count();
    let failed = over_tcp.iter().filter(|r| r["ok"] == false).count();
    assert!(
        succeeded >= 12,
        "expected real work, got {succeeded} successes"
    );
    assert!(failed >= 3, "expected the error paths to run, got {failed}");
    // And that reads returned data rather than empty result sets.
    let ordered = &over_tcp[5];
    assert_eq!(ordered["result"]["rows"][0][0], "ana");
    assert_eq!(ordered["result"]["rows"][1][0], "bob");
    let plan = &over_tcp[9]["result"]["rows"][0][0];
    assert_eq!(plan, "INDEX LOOKUP users.email = 'ana@x.com'", "{plan}");
}

#[cfg(unix)]
#[test]
fn sigterm_shuts_down_cleanly_and_consolidates_derived_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graceful.esql");
    let socket = dir.path().join("s.sock");
    let mut server = start_unix(&socket, &db);

    let stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;

    let mut send = |req: serde_json::Value| -> serde_json::Value {
        writeln!(writer, "{req}").unwrap();
        writer.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    assert_eq!(
        send(serde_json::json!({
            "op": "query",
            "sql": "CREATE TABLE docs (id int AUTO_INCREMENT PRIMARY KEY, tag text NOT NULL, body text NOT NULL)"
        }))["ok"],
        true
    );
    assert_eq!(
        send(serde_json::json!({
            "op": "query",
            "sql": "CREATE INDEX ON docs (tag)"
        }))["ok"],
        true
    );
    assert_eq!(
        send(serde_json::json!({
            "op": "create_text_index",
            "table": "docs",
            "column": "body"
        }))["ok"],
        true
    );
    for i in 0..50 {
        let resp = send(serde_json::json!({
            "op": "query",
            "sql": "INSERT INTO docs (tag, body) VALUES (?, ?)",
            "params": [format!("t{}", i % 5), format!("hello world document {i}")]
        }));
        assert_eq!(resp["ok"], true, "{resp}");
    }

    // Keep the idle client connected while sending SIGTERM to verify the
    // server drains idle sockets, unlinks the Unix socket, and flushes cleanly.
    let pid = server.child.id() as libc::pid_t;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "sidecar did not exit cleanly after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(status.success(), "expected clean exit 0, got {status}");
    assert!(
        !socket.exists(),
        "expected Unix socket to be removed on clean shutdown"
    );

    // Offline integrity check must pass with exit code 0 and zero warnings
    // (no stale derived indexes left to rebuild).
    let check = Command::new(binary())
        .arg("check")
        .arg(&db)
        .output()
        .expect("run elitesql check");
    assert!(
        check.status.success(),
        "elitesql check failed after SIGTERM: status={} stdout={} stderr={}",
        check.status,
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert!(
        !stdout.contains("warning"),
        "expected zero warnings after graceful SIGTERM, got: {stdout}"
    );
}
