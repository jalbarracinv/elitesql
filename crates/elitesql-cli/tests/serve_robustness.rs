//! E13 (plan 2026-12-13): the sidecar under failures and hostile clients.
//!
//! Tests marked `fault-injection` need the binary built with that feature
//! (`cargo test -p elitesql-cli --features fault-injection`); the others run
//! in the regular suite.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const DEADLINE: Duration = Duration::from_secs(20);

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_elitesql")
}

struct Server {
    child: Child,
    socket: PathBuf,
    // Only the fault-injection tests check the database afterwards.
    #[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
    db: PathBuf,
}

impl Server {
    fn start(dir: &Path, extra: &[&str], env: &[(&str, &str)]) -> Server {
        Self::start_shell(dir, extra, env, None)
    }

    /// `ulimit_n`: run under that descriptor limit.
    fn start_shell(
        dir: &Path,
        extra: &[&str],
        env: &[(&str, &str)],
        ulimit_n: Option<u32>,
    ) -> Server {
        let db = dir.join("robust.esql");
        let socket = dir.join("robust.sock");
        // A previous server killed with SIGKILL leaves its socket file.
        let _ = std::fs::remove_file(&socket);
        let mut args: Vec<String> = Vec::new();
        if !db.exists() {
            args.push("--create".into());
        }
        args.push("serve".into());
        args.push(db.to_string_lossy().into_owned());
        args.push(socket.to_string_lossy().into_owned());
        args.extend(extra.iter().map(|arg| (*arg).to_owned()));
        let mut command = match ulimit_n {
            Some(limit) => {
                let mut command = Command::new("/bin/sh");
                command
                    .arg("-c")
                    .arg(format!("ulimit -n {limit} && exec \"$0\" \"$@\""))
                    .arg(binary())
                    .args(&args);
                command
            }
            None => {
                let mut command = Command::new(binary());
                command.args(&args);
                command
            }
        };
        for (key, value) in env {
            command.env(key, value);
        }
        let child = command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn elitesql serve");
        let server = Server { child, socket, db };
        let deadline = Instant::now() + DEADLINE;
        // Bind and listen happen together, so the socket file means ready.
        // (Probing with a connection would take a slot from tests that run
        // with a connection limit of one.)
        while Instant::now() < deadline {
            if server.socket.exists() {
                return server;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("sidecar did not start");
    }

    #[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
    fn wait_exit(&mut self, within: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    fn connect(server: &Server) -> Client {
        // The socket file appears at bind(), a moment before listen(); a
        // connect in between is refused. Retry briefly instead of failing.
        let deadline = Instant::now() + DEADLINE;
        let stream = loop {
            match UnixStream::connect(&server.socket) {
                Ok(stream) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::ConnectionRefused
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("connect to the sidecar: {error}"),
            }
        };
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        Client {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
            next_id: 0,
        }
    }

    fn call(&mut self, request: Value) -> Value {
        self.next_id += 1;
        let mut request = request;
        request["id"] = json!(self.next_id);
        writeln!(self.writer, "{request}").unwrap();
        self.read()
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or(Value::Null)
    }
}

#[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
fn check_ok(db: &Path) {
    let status = Command::new(binary())
        .arg("check")
        .arg(db)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "elitesql check failed after the test");
}

#[test]
fn health_reports_a_writable_database() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &[], &[]);
    let mut client = Client::connect(&server);
    let health = client.call(json!({"op": "health"}));
    assert_eq!(health["ok"], true, "{health}");
    assert_eq!(health["result"]["writable"], true, "{health}");
    assert!(health["result"]["fenced"].is_null(), "{health}");
    let stats = client.call(json!({"op": "stats"}));
    assert_eq!(stats["result"]["writable"], true, "{stats}");
    let memory = &stats["result"]["memory"];
    assert!(
        memory["index_delta_capacity_bytes"].as_u64() > Some(0),
        "{stats}"
    );
    assert!(memory["maintenance_in_use_bytes"].is_u64(), "{stats}");
}

/// Large results on many connections used to leave their peak in one glibc
/// arena per thread: 150 to 190 MiB resident for this workload, almost all of
/// it already freed. The cap is for one CPU, so the server gets only one.
#[test]
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn large_results_on_many_connections_do_not_stay_resident() {
    const LIMIT_MIB: u64 = 80;
    // SAFETY: plain syscalls on a local, zero-initialized CPU set. It applies
    // to this test's thread and to the server it starts.
    unsafe {
        let size = std::mem::size_of::<libc::cpu_set_t>();
        let mut cpus: libc::cpu_set_t = std::mem::zeroed();
        assert_eq!(libc::sched_getaffinity(0, size, &mut cpus), 0);
        let first = (0..libc::CPU_SETSIZE as usize)
            .find(|cpu| libc::CPU_ISSET(*cpu, &cpus))
            .unwrap();
        libc::CPU_ZERO(&mut cpus);
        libc::CPU_SET(first, &mut cpus);
        assert_eq!(libc::sched_setaffinity(0, size, &cpus), 0);
    }
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &["--memory-mib", "256"], &[]);
    let mut client = Client::connect(&server);
    let sql = |client: &mut Client, sql: &str, params: Value| {
        let answer = client.call(json!({"op": "query", "sql": sql, "params": params}));
        assert_eq!(answer["ok"], true, "{answer}");
        answer
    };
    sql(
        &mut client,
        "CREATE TABLE seg (n int, body text)",
        json!([]),
    );
    let body = "palabra ".repeat(65);
    let insert = format!(
        "INSERT INTO seg (n, body) VALUES {}",
        vec!["(?, ?)"; 500].join(", ")
    );
    for batch in 0..18 {
        let params: Vec<Value> = (0..500)
            .flat_map(|i| [json!(batch * 500 + i), json!(body)])
            .collect();
        sql(&mut client, &insert, json!(params));
    }
    let mut clients: Vec<_> = (0..10).map(|_| Client::connect(&server)).collect();
    for _ in 0..3 {
        for client in &mut clients {
            let answer = sql(client, "SELECT n, body FROM seg ORDER BY n", json!([]));
            assert_eq!(answer["result"]["rows"].as_array().unwrap().len(), 9000);
        }
    }
    let stats = client.call(json!({"op": "stats"}));
    let status = std::fs::read_to_string(format!("/proc/{}/status", server.child.id())).unwrap();
    let resident_mib = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"))
        .and_then(|value| value.trim().strip_suffix(" kB"))
        .and_then(|kib| kib.trim().parse::<u64>().ok())
        .unwrap()
        / 1024;
    println!("{resident_mib} MiB resident; {}", stats["result"]["memory"]);
    assert!(resident_mib < LIMIT_MIB, "{resident_mib} MiB: {stats}");
}

#[test]
fn too_many_connections_has_its_own_retryable_code() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &["--max-connections", "1"], &[]);
    let mut held = Client::connect(&server);
    assert_eq!(held.call(json!({"op": "ping"}))["result"], "pong");
    let mut extra = Client::connect(&server);
    let refusal = extra.read();
    assert_eq!(refusal["ok"], false, "{refusal}");
    assert_eq!(refusal["code"], 22, "{refusal}");
    assert!(refusal.get("id").is_none(), "a refusal answers no request");
}

#[test]
fn a_trickling_refused_client_does_not_hold_the_accept_loop() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &["--max-connections", "1"], &[]);
    let mut held = Client::connect(&server);
    assert_eq!(held.call(json!({"op": "ping"}))["result"], "pong");

    // Refused, then keeps sending one byte at a time.
    let trickle = UnixStream::connect(&server.socket).unwrap();
    let mut trickle_writer = trickle.try_clone().unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let trickling = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if trickle_writer.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    std::thread::sleep(Duration::from_millis(50));

    let started = Instant::now();
    let mut next = Client::connect(&server);
    let refusal = next.read();
    assert_eq!(refusal["code"], 22, "{refusal}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the accept loop was held for {:?}",
        started.elapsed()
    );
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    trickling.join().unwrap();
    drop(trickle);
}

#[test]
fn an_idle_transaction_is_rolled_back_and_the_connection_kept() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &["--txn-timeout", "0.3"], &[]);
    let mut client = Client::connect(&server);
    client.call(json!({"op": "query", "sql": "CREATE TABLE t (n int64)"}));
    assert_eq!(client.call(json!({"op": "begin"}))["ok"], true);
    let staged = client.call(json!({"op": "query_in_txn", "sql": "INSERT INTO t (n) VALUES (1)"}));
    assert_eq!(staged["ok"], true, "{staged}");
    std::thread::sleep(Duration::from_millis(800));
    let expired = client.call(json!({"op": "commit"}));
    assert_eq!(expired["code"], 21, "{expired}");
    let count = client.call(json!({"op": "query", "sql": "SELECT count(*) FROM t"}));
    assert_eq!(count["result"]["rows"][0][0], json!(0), "{count}");
}

#[test]
fn a_request_cut_at_the_transaction_deadline_closes_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &["--txn-timeout", "0.3"], &[]);
    let mut client = Client::connect(&server);
    client.call(json!({"op": "query", "sql": "CREATE TABLE t (n int64)"}));
    assert_eq!(client.call(json!({"op": "begin"}))["ok"], true);
    let line =
        json!({"op": "query_in_txn", "sql": "INSERT INTO t (n) VALUES (1)", "id": 50}).to_string();
    let (head, tail) = line.split_at(line.len() / 2);
    client.writer.write_all(head.as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(800));
    // The tail must not be parsed as a request of its own.
    let _ = client.writer.write_all(format!("{tail}\n").as_bytes());
    let mut answer = String::new();
    let read = client.reader.read_line(&mut answer).unwrap_or(0);
    assert_eq!(read, 0, "expected the connection to close, got {answer:?}");
    let mut fresh = Client::connect(&server);
    let count = fresh.call(json!({"op": "query", "sql": "SELECT count(*) FROM t"}));
    assert_eq!(count["result"]["rows"][0][0], json!(0), "{count}");
}

#[test]
fn idle_connections_close_with_idle_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &["--idle-timeout", "0.3"], &[]);
    let mut client = Client::connect(&server);
    assert_eq!(client.call(json!({"op": "ping"}))["result"], "pong");
    std::thread::sleep(Duration::from_millis(900));
    let mut buffer = [0u8; 16];
    let read = client.reader.get_mut().read(&mut buffer).unwrap_or(0);
    assert_eq!(read, 0, "the idle connection should have been closed");
}

#[test]
fn a_low_descriptor_limit_caps_connections_instead_of_spinning() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start_shell(dir.path(), &["--max-connections", "1000"], &[], Some(300));
    let mut clients = Vec::new();
    let mut refused = 0;
    for _ in 0..40 {
        let mut client = Client::connect(&server);
        let response = client.call(json!({"op": "ping"}));
        if response["result"] == "pong" {
            clients.push(client);
        } else {
            assert_eq!(response["code"], 22, "{response}");
            refused += 1;
        }
    }
    assert!(refused > 0, "the descriptor limit should cap connections");
    assert!(!clients.is_empty());
    // Still serving.
    assert_eq!(clients[0].call(json!({"op": "ping"}))["result"], "pong");
}

#[cfg(feature = "fault-injection")]
mod with_faults {
    use super::*;

    #[test]
    fn a_handler_panic_closes_only_its_connection() {
        let dir = tempfile::tempdir().unwrap();
        // Even with --exit-on-fence: a panic that leaves the engine writable
        // must not take the server down.
        let mut server = Server::start(dir.path(), &["--exit-on-fence"], &[]);
        let mut bystander = Client::connect(&server);
        bystander.call(json!({"op": "query", "sql": "CREATE TABLE t (n int64)"}));
        bystander.call(json!({"op": "query", "sql": "INSERT INTO t (n) VALUES (1)"}));
        let mut victim = Client::connect(&server);
        writeln!(victim.writer, "{}", json!({"op": "__test_panic", "id": 99})).unwrap();
        let mut line = String::new();
        let read = victim.reader.read_line(&mut line).unwrap_or(0);
        assert_eq!(
            read, 0,
            "the panicking connection should close, got {line:?}"
        );

        assert!(
            server.wait_exit(Duration::from_millis(300)).is_none(),
            "server stopped"
        );
        let health = bystander.call(json!({"op": "health"}));
        assert_eq!(health["result"]["writable"], true, "{health}");
        assert_eq!(health["result"]["handler_panics"], 1, "{health}");
        let write = bystander.call(json!({"op": "query", "sql": "INSERT INTO t (n) VALUES (2)"}));
        assert_eq!(write["ok"], true, "{write}");
        let mut fresh = Client::connect(&server);
        let stats = fresh.call(json!({"op": "stats"}));
        assert_eq!(stats["result"]["handler_panics"], 1, "{stats}");
        drop((bystander, fresh));
        drop(server);
        check_ok(&dir.path().join("robust.esql"));
    }

    #[test]
    fn a_panic_holding_an_engine_lock_fences_and_exits_with_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        let fault = [("ELITESQL_FAULT", "ddl_locked:panic")];
        {
            // Without --exit-on-fence: the panic fences writes, reads go on.
            let server = Server::start(dir.path(), &[], &fault);
            let mut setup = Client::connect(&server);
            let mut victim = Client::connect(&server);
            writeln!(
                victim.writer,
                "{}",
                json!({"op": "query", "sql": "CREATE TABLE t (n int64)", "id": 1})
            )
            .unwrap();
            let mut line = String::new();
            assert_eq!(
                victim.reader.read_line(&mut line).unwrap_or(0),
                0,
                "{line:?}"
            );
            let health = setup.call(json!({"op": "health"}));
            assert_eq!(health["result"]["writable"], false, "{health}");
            assert!(
                health["result"]["fenced"]
                    .as_str()
                    .unwrap_or("")
                    .contains("ddl"),
                "{health}"
            );
            assert_eq!(health["result"]["handler_panics"], 1, "{health}");
            assert_eq!(setup.call(json!({"op": "ping"}))["result"], "pong");
        }
        let mut server = Server::start(dir.path(), &["--exit-on-fence"], &fault);
        let mut victim = Client::connect(&server);
        writeln!(
            victim.writer,
            "{}",
            json!({"op": "query", "sql": "CREATE TABLE t (n int64)", "id": 1})
        )
        .unwrap();
        let status = server
            .wait_exit(DEADLINE)
            .expect("--exit-on-fence kept the server running after a fencing panic");
        assert!(!status.success(), "exit status {status}");
        assert!(!server.socket.exists(), "socket left behind");
        check_ok(&server.db);
    }

    #[test]
    fn a_fenced_database_reports_unhealthy_and_exits_with_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        {
            // Without --exit-on-fence: keeps serving reads, reports unhealthy.
            let server = Server::start(dir.path(), &[], &[("ELITESQL_FAULT", "wal_sync:always")]);
            let mut client = Client::connect(&server);
            client.call(json!({"op": "query", "sql": "CREATE TABLE t (n int64)"}));
            let write = client.call(json!({"op": "query", "sql": "INSERT INTO t (n) VALUES (1)"}));
            assert_eq!(write["ok"], false, "{write}");
            let health = client.call(json!({"op": "health"}));
            assert_eq!(health["result"]["writable"], false, "{health}");
            assert!(health["result"]["fenced"].is_string(), "{health}");
            assert_eq!(client.call(json!({"op": "ping"}))["result"], "pong");
        }
        let mut server = Server::start(
            dir.path(),
            &["--exit-on-fence"],
            &[("ELITESQL_FAULT", "wal_sync:always")],
        );
        let mut client = Client::connect(&server);
        client.call(json!({"op": "query", "sql": "INSERT INTO t (n) VALUES (2)"}));
        let status = server
            .wait_exit(DEADLINE)
            .expect("--exit-on-fence kept the server running");
        assert!(!status.success(), "exit status {status}");
        drop(server);
        check_ok(&dir.path().join("robust.esql"));
    }
}
