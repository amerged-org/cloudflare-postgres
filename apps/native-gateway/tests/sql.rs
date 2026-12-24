// SPDX-License-Identifier: Apache-2.0
//! HTTP SQL over real loopback TCP against a PostgreSQL double on a Unix socket, which the test
//! process serves as the database's unit. The double speaks the frontend/backend protocol with
//! real SCRAM-SHA-256 arithmetic; this is protocol conformance, not SQL acceptance.
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use hmac::{Hmac, KeyInit, Mac};
use pgcf_native_gateway::{
    http,
    sessions::Action,
    transport::{self, Config, Gateway, Limits},
};
use pgcf_native_protocol::{
    agent::{Database, Mode, Writer},
    route::Keyring,
    wake::{self, Outcome, WakeResult},
    wire,
};
use pgcf_test_postgres::Directory;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    os::unix::fs::MetadataExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UnixListener, UnixStream},
    sync::{RwLock, RwLockWriteGuard, Semaphore, watch},
    task::JoinHandle,
    time::timeout,
};
type Failure = Box<dyn std::error::Error + Send + Sync>;
const DATABASE: &str = "aaaaaaaaaaaaaaaaaaaa";
const REGION: &str = "eu-test";
/// The node the gateway serves, which every route names.
const NODE: &str = "nod_aaaaaaaaaaaaaaaaaaaa";
/// The unit's invocation ID, which the routes name.
const INSTANCE: &str = "01234567-89ab-4def-8123-0123456789ab";
const ROUTE_REVISION: u64 = 19;
const PASSWORD: &str = "correct horse battery";
/// The role's password after a reset.
const ROTATED: &str = "staple correct horse";
const SALT: &[u8] = b"pgcf-test-salt";
fn cid(id: usize) -> String {
    format!("01234567-89ab-4def-8123-{id:012x}")
}
fn mac(key: &[u8], bytes: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(bytes);
    mac.finalize().into_bytes().to_vec()
}
fn token(prefix: &str, purpose: &str, claims: Value) -> String {
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
    let signature = mac(&[7; 32], format!("{purpose}{payload}").as_bytes());
    format!("{prefix}.{payload}.{}", URL_SAFE_NO_PAD.encode(signature))
}
/// The admission route Cloudflare signs for the fixture's running generation and unit.
fn route(id: usize) -> String {
    route_at(id, 1, ROUTE_REVISION)
}
/// The admission route for the database at `generation` and `route_revision`.
fn route_at(id: usize, generation: u64, route_revision: u64) -> String {
    route_in(DATABASE, id, generation, route_revision)
}
/// The admission route for `database`, which runs on the fixture's unit like `DATABASE`.
fn route_in(database: &str, id: usize, generation: u64, route_revision: u64) -> String {
    let now = http::now() / 1000;
    token(
        wire("nodeRouteTokenPrefix"),
        wire("nodeRouteSignatureDomain"),
        json!({"v":6,"db":database,"user":"app","cid":cid(id),"rg":REGION,"kid":"test","iat":now,"exp":now+30,"rev":generation,"route_revision":route_revision,"node":NODE,"inst":INSTANCE}),
    )
}
fn wake_operation() -> String {
    format!("op_{}", "w".repeat(20))
}
/// The wake ticket the Edge signs for a database whose Actor snapshot sits at `generation - 1`.
fn wake_token(id: usize, generation: u64) -> String {
    let now = http::now() / 1000;
    token(
        wake::ROUTE_PREFIX,
        wake::ROUTE_DOMAIN,
        json!({"v":5,"db":DATABASE,"user":"app","cid":cid(id),"rg":REGION,"kid":"test","iat":now,"exp":now+30,"op":wake_operation(),"gen":generation,"route_revision":ROUTE_REVISION,"rh":"c0".repeat(32)}),
    )
}
/// The agent's entry for the database: `mode` at `generation`, on `unit` while PostgreSQL runs.
fn entry(mode: Mode, generation: u64, operation: &str, unit: &Writer) -> Database {
    entry_of(DATABASE, mode, generation, operation, unit)
}
fn entry_of(
    database: &str,
    mode: Mode,
    generation: u64,
    operation: &str,
    unit: &Writer,
) -> Database {
    Database {
        database: database.into(),
        generation,
        operation: operation.into(),
        mode,
        route_revision: ROUTE_REVISION,
        replication: None,
        writer: matches!(mode, Mode::Running | Mode::Quiesce).then(|| unit.clone()),
    }
}
fn operation() -> String {
    format!("op_{}", "b".repeat(20))
}

/// What the PostgreSQL double saw, in order: startups, authentication results, every extended
/// query message, simple queries and session ends. It never records the password.
#[derive(Clone, Default)]
struct Journal(Arc<Mutex<Vec<String>>>);
impl Journal {
    fn push(&self, entry: String) {
        self.0.lock().unwrap().push(entry);
    }
    fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
    fn count(&self, entry: &str) -> usize {
        self.entries().iter().filter(|e| *e == entry).count()
    }
}
fn pbkdf2(password: &[u8], salt: &[u8], iterations: u32) -> Vec<u8> {
    let mut block = salt.to_vec();
    block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = mac(password, &block);
    let mut result = u.clone();
    for _ in 1..iterations {
        u = mac(password, &u);
        for (r, v) in result.iter_mut().zip(&u) {
            *r ^= v;
        }
    }
    result
}
async fn send(stream: &mut UnixStream, tag: u8, body: &[u8]) -> std::io::Result<()> {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    bytes.extend_from_slice(body);
    stream.write_all(&bytes).await
}
async fn receive(stream: &mut UnixStream) -> std::io::Result<(u8, Vec<u8>)> {
    let tag = stream.read_u8().await?;
    let length = stream.read_u32().await? as usize;
    let mut body = vec![0; length - 4];
    stream.read_exact(&mut body).await?;
    Ok((tag, body))
}
fn error(severity: &str, code: &str, message: &str, extra: &[(u8, &str)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (field, value) in [
        (b'S', severity),
        (b'V', severity),
        (b'C', code),
        (b'M', message),
    ]
    .into_iter()
    .chain(extra.iter().copied())
    {
        body.push(field);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    body
}
fn complete(tag: &str) -> Vec<u8> {
    let mut body = tag.as_bytes().to_vec();
    body.push(0);
    body
}
fn row_description(columns: &[(&str, u32, i16)]) -> Vec<u8> {
    let mut body = (columns.len() as i16).to_be_bytes().to_vec();
    for (name, oid, size) in columns {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&oid.to_be_bytes());
        body.extend_from_slice(&size.to_be_bytes());
        body.extend_from_slice(&(-1i32).to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
    }
    body
}
fn data_row(values: &[Option<&[u8]>]) -> Vec<u8> {
    let mut body = (values.len() as i16).to_be_bytes().to_vec();
    for value in values {
        match value {
            Some(value) => {
                body.extend_from_slice(&(value.len() as i32).to_be_bytes());
                body.extend_from_slice(value);
            }
            None => body.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    body
}
fn strings(body: &[u8]) -> Vec<String> {
    body.split(|b| *b == 0)
        .map(|part| String::from_utf8(part.to_vec()).unwrap())
        .collect()
}
/// The server side of SCRAM-SHA-256 for `password`; true when the client proved it.
async fn scram(stream: &mut UnixStream, password: &str) -> Result<bool, Failure> {
    let mut mechanisms = 10u32.to_be_bytes().to_vec();
    mechanisms.extend_from_slice(b"SCRAM-SHA-256-PLUS\0SCRAM-SHA-256\0\0");
    send(stream, b'R', &mechanisms).await?;
    let (tag, initial) = receive(stream).await?;
    assert_eq!(tag, b'p');
    let nul = initial.iter().position(|b| *b == 0).unwrap();
    assert_eq!(&initial[..nul], b"SCRAM-SHA-256");
    let first = std::str::from_utf8(&initial[nul + 5..])?.to_string();
    let bare = first.strip_prefix("n,,").expect("no channel binding");
    let client_nonce = bare
        .strip_prefix("n=,r=")
        .expect("client-first-message-bare");
    let nonce = format!("{client_nonce}server");
    let server_first = format!("r={nonce},s={},i=4096", STANDARD.encode(SALT));
    let mut continuing = 11u32.to_be_bytes().to_vec();
    continuing.extend_from_slice(server_first.as_bytes());
    send(stream, b'R', &continuing).await?;
    let (tag, last) = receive(stream).await?;
    assert_eq!(tag, b'p');
    let last = String::from_utf8(last)?;
    let (without_proof, proof) = last.rsplit_once(",p=").unwrap();
    assert_eq!(without_proof, format!("c=biws,r={nonce}"));
    let salted = pbkdf2(password.as_bytes(), SALT, 4096);
    let stored = Sha256::digest(mac(&salted, b"Client Key")).to_vec();
    let message = format!("{bare},{server_first},{without_proof}");
    let signature = mac(&stored, message.as_bytes());
    let recovered: Vec<u8> = STANDARD
        .decode(proof)?
        .iter()
        .zip(&signature)
        .map(|(a, b)| a ^ b)
        .collect();
    if Sha256::digest(&recovered).to_vec() != stored {
        return Ok(false);
    }
    let mut done = 12u32.to_be_bytes().to_vec();
    done.extend_from_slice(
        format!(
            "v={}",
            STANDARD.encode(mac(&mac(&salted, b"Server Key"), message.as_bytes()))
        )
        .as_bytes(),
    );
    send(stream, b'R', &done).await?;
    Ok(true)
}
/// PostgreSQL's connection limit of the role, as the double enforces it: a session that would be
/// the one beyond it logs in and is then refused 53300, as PostgreSQL does.
struct RoleLimit {
    /// The most sessions the role may have; none means no limit.
    limit: AtomicUsize,
    open: AtomicUsize,
    /// The most sessions that were open at once.
    peak: AtomicUsize,
    refused: AtomicUsize,
}
impl RoleLimit {
    fn new() -> Self {
        Self {
            limit: AtomicUsize::new(usize::MAX),
            open: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
        }
    }
    /// The session's place, or none when the role is at its limit.
    fn admit(self: &Arc<Self>) -> Option<Counted> {
        let open = self.open.fetch_add(1, Ordering::SeqCst) + 1;
        if open > self.limit.load(Ordering::SeqCst) {
            self.open.fetch_sub(1, Ordering::SeqCst);
            self.refused.fetch_add(1, Ordering::SeqCst);
            return None;
        }
        self.peak.fetch_max(open, Ordering::SeqCst);
        Some(Counted(self.clone()))
    }
}
struct Counted(Arc<RoleLimit>);
impl Drop for Counted {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::SeqCst);
    }
}
/// How the double authenticates a session.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Authentication {
    /// SCRAM-SHA-256 for `PASSWORD`.
    Scram,
    /// SCRAM-SHA-256 for `ROTATED`: the role's password was reset.
    Rotated,
    /// AuthenticationCleartextPassword; what the gateway answers is journaled.
    Cleartext,
    /// No password: AuthenticationOk at once.
    Trust,
}
/// One PostgreSQL session of the double. It authenticates as `authentication` says. Queries are
/// a small fixed language: `select ...` returns its parameters as one row of text columns (or
/// `1` without parameters), `insert` inserts one row, `fail` raises 42P01 when executed, `copy`
/// starts COPY FROM STDIN, `hang` drops the connection once executed, `big` returns 12 MiB of
/// rows, `nulls` returns 1,700,000 rows of one NULL (6 bytes each on the wire), `stall` sends one
/// row of as many bytes as its parameter says and then neither CommandComplete nor ReadyForQuery.
/// `select sleep` takes 100 ms and `select hold` waits until the test opens `hold`.
async fn postgres_session(
    mut stream: UnixStream,
    journal: Journal,
    authentication: Authentication,
    mut gate: watch::Receiver<bool>,
    mut hold: watch::Receiver<bool>,
    roles: Arc<RoleLimit>,
) -> Result<(), Failure> {
    let length = stream.read_u32().await? as usize;
    let mut startup = vec![0; length - 4];
    stream.read_exact(&mut startup).await?;
    // A CancelRequest comes on a connection of its own; it names the backend by process and secret.
    if startup[..4] == 80_877_102u32.to_be_bytes() {
        let key: Vec<String> = startup[4..]
            .chunks(4)
            .map(|word| u32::from_be_bytes(word.try_into().unwrap()).to_string())
            .collect();
        journal.push(format!("cancel:{}", key.join(":")));
        return Ok(());
    }
    assert_eq!(&startup[..4], &196608u32.to_be_bytes());
    let parameters = strings(&startup[4..]);
    let pairs: Vec<String> = parameters
        .chunks(2)
        .filter(|pair| pair.len() == 2 && !pair[0].is_empty())
        .map(|pair| format!("{}={}", pair[0], pair[1]))
        .collect();
    journal.push(format!("startup:{}", pairs.join(" ")));
    // A PostgreSQL that is slow to log in: the test closes the gate and opens it when it wants
    // the login to go on.
    gate.wait_for(|open| *open).await?;
    let accepted = match authentication {
        Authentication::Scram => scram(&mut stream, PASSWORD).await?,
        Authentication::Rotated => scram(&mut stream, ROTATED).await?,
        Authentication::Cleartext => {
            send(&mut stream, b'R', &3u32.to_be_bytes()).await?;
            let answer = receive(&mut stream).await.map(|(tag, _)| tag as char);
            journal.push(format!("cleartext:{}", answer.unwrap_or('-')));
            return Ok(());
        }
        Authentication::Trust => true,
    };
    if !accepted {
        journal.push("auth:failed".into());
        let body = error(
            "FATAL",
            "28P01",
            "password authentication failed for user \"app\"",
            &[],
        );
        send(&mut stream, b'E', &body).await?;
        return Ok(());
    }
    journal.push("auth:ok".into());
    send(&mut stream, b'R', &0u32.to_be_bytes()).await?;
    // The role's connection limit is checked after the password, as PostgreSQL checks it.
    let Some(_counted) = roles.admit() else {
        journal.push("auth:limit".into());
        let body = error(
            "FATAL",
            "53300",
            "too many connections for role \"app\"",
            &[],
        );
        send(&mut stream, b'E', &body).await?;
        return Ok(());
    };
    send(&mut stream, b'S', b"server_version\x0017.6\0").await?;
    send(&mut stream, b'K', &[0, 0, 0, 1, 0, 0, 0, 2]).await?;
    send(&mut stream, b'Z', b"I").await?;
    let (mut block, mut failed, mut skipping) = (false, false, false);
    let mut query = String::new();
    let mut params: Vec<Option<String>> = Vec::new();
    loop {
        let Ok((tag, body)) = receive(&mut stream).await else {
            journal.push("closed".into());
            return Ok(());
        };
        if tag == b'X' {
            journal.push("terminate".into());
            return Ok(());
        }
        if tag == b'S' {
            skipping = false;
            let status = match (block, failed) {
                (true, true) => b'E',
                (true, false) => b'T',
                _ => {
                    failed = false;
                    b'I'
                }
            };
            send(&mut stream, b'Z', &[status]).await?;
            continue;
        }
        if tag == b'Q' {
            let text = strings(&body).remove(0);
            journal.push(format!("query:{text}"));
            match text.as_str() {
                "ROLLBACK" => {
                    (block, failed) = (false, false);
                    send(&mut stream, b'C', &complete("ROLLBACK")).await?;
                }
                "DISCARD ALL" if !block => {
                    send(&mut stream, b'C', &complete("DISCARD ALL")).await?
                }
                _ => panic!("unexpected simple query"),
            }
            send(&mut stream, b'Z', if block { b"T" } else { b"I" }).await?;
            continue;
        }
        if skipping {
            continue;
        }
        match tag {
            b'P' => {
                let parts = strings(&body);
                assert_eq!(parts[0], "", "unnamed statement");
                query = parts[1].clone();
                journal.push(format!("parse:{query}"));
                send(&mut stream, b'1', &[]).await?;
            }
            b'B' => {
                assert_eq!(&body[..2], &[0, 0], "unnamed portal and statement");
                assert_eq!(&body[2..4], &[0, 0], "all parameters in text");
                let count = i16::from_be_bytes([body[4], body[5]]) as usize;
                let mut offset = 6;
                params.clear();
                for _ in 0..count {
                    let length = i32::from_be_bytes(body[offset..offset + 4].try_into().unwrap());
                    offset += 4;
                    if length < 0 {
                        params.push(None);
                    } else {
                        let value = &body[offset..offset + length as usize];
                        params.push(Some(String::from_utf8(value.to_vec()).unwrap()));
                        offset += length as usize;
                    }
                }
                assert_eq!(&body[offset..], &[0, 0], "all results in text");
                journal.push(format!("bind:{}", json!(params)));
                send(&mut stream, b'2', &[]).await?;
            }
            b'D' => {
                assert_eq!(body, b"P\0");
                if query.starts_with("select") {
                    let columns: Vec<(String, u32, i16)> = if params.is_empty() {
                        vec![("?column?".into(), 23, 4)]
                    } else {
                        (1..=params.len())
                            .map(|n| (format!("c{n}"), 25, -1))
                            .collect()
                    };
                    let columns: Vec<(&str, u32, i16)> = columns
                        .iter()
                        .map(|(n, o, s)| (n.as_str(), *o, *s))
                        .collect();
                    send(&mut stream, b'T', &row_description(&columns)).await?;
                } else if query == "big" || query == "nulls" || query == "stall" {
                    send(&mut stream, b'T', &row_description(&[("x", 25, -1)])).await?;
                } else {
                    send(&mut stream, b'n', &[]).await?;
                }
            }
            b'E' => {
                journal.push(format!("execute:{query}"));
                match query.as_str() {
                    q if q.starts_with("BEGIN") => {
                        block = true;
                        send(&mut stream, b'C', &complete("BEGIN")).await?;
                    }
                    "COMMIT" => {
                        block = false;
                        send(&mut stream, b'C', &complete("COMMIT")).await?;
                    }
                    q if q.starts_with("select") => {
                        if q == "select sleep" {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        if q == "select hold" {
                            hold.wait_for(|open| *open).await?;
                        }
                        let values: Vec<Option<&[u8]>> = if params.is_empty() {
                            vec![Some(b"1")]
                        } else {
                            params
                                .iter()
                                .map(|v| v.as_ref().map(|v| v.as_bytes()))
                                .collect()
                        };
                        send(&mut stream, b'D', &data_row(&values)).await?;
                        send(&mut stream, b'C', &complete("SELECT 1")).await?;
                    }
                    "insert" => send(&mut stream, b'C', &complete("INSERT 0 1")).await?,
                    "fail" => {
                        let body = error(
                            "ERROR",
                            "42P01",
                            "relation \"missing\" does not exist",
                            &[
                                (b'P', "15"),
                                (b'F', "parse_relation.c"),
                                (b'R', "parserOpenTable"),
                            ],
                        );
                        send(&mut stream, b'E', &body).await?;
                        (failed, skipping) = (true, true);
                    }
                    "copy" => send(&mut stream, b'G', &[0, 0, 0]).await?,
                    "hang" => return Ok(()),
                    "big" => {
                        let value = vec![b'x'; 1024 * 1024];
                        for _ in 0..12 {
                            send(&mut stream, b'D', &data_row(&[Some(&value)])).await?;
                        }
                        send(&mut stream, b'C', &complete("SELECT 12")).await?;
                    }
                    "stall" => {
                        let length: usize = params[0].as_ref().unwrap().parse().unwrap();
                        send(&mut stream, b'D', &data_row(&[Some(&vec![b'x'; length])])).await?;
                        journal.push("stalled".into());
                        return std::future::pending().await;
                    }
                    "nulls" => {
                        let mut rows = Vec::new();
                        for _ in 0..1_700_000 {
                            rows.push(b'D');
                            rows.extend_from_slice(&10u32.to_be_bytes());
                            rows.extend_from_slice(&data_row(&[None]));
                        }
                        stream.write_all(&rows).await?;
                        send(&mut stream, b'C', &complete("SELECT 1700000")).await?;
                    }
                    _ => panic!("unexpected query"),
                }
            }
            _ => panic!("unexpected frontend message {tag}"),
        }
    }
}

struct Fixture {
    gateway: Arc<Gateway>,
    port: u16,
    /// The unit the double serves: its socket, this process's uid and PID.
    unit: Writer,
    /// PostgreSQL connections the gateway dialled.
    calls: Arc<AtomicUsize>,
    journal: Journal,
    /// How the double authenticates the sessions it accepts next.
    authentication: Arc<Mutex<Authentication>>,
    /// While it is closed, the double does not answer a StartupMessage.
    gate: watch::Sender<bool>,
    /// While it is closed, `select hold` does not complete.
    hold: watch::Sender<bool>,
    /// The role's connection limit of the double.
    roles: Arc<RoleLimit>,
    stop: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
    _directory: Directory,
}
impl Fixture {
    async fn new() -> Self {
        Self::with(Mode::Running).await
    }
    /// The database `mode` at generation 1; a sleeping one has no unit.
    async fn with(mode: Mode) -> Self {
        Self::sized(mode, [192 << 20, 96 << 20, 96 << 20, 3 << 20]).await
    }
    /// The gateway's byte budgets: the total, one database's, the reserve and the guaranteed share.
    async fn sized(mode: Mode, memory: [usize; 4]) -> Self {
        Self::bounded(mode, memory, pgcf_native_gateway::sql::STATEMENT_BOUND).await
    }
    /// As `sized`, with the statement bound of the gateway given.
    async fn bounded(mode: Mode, memory: [usize; 4], statement_bound: Duration) -> Self {
        Self::configured(mode, memory, statement_bound, Limits::default()).await
    }
    /// As `bounded`, with the caps of the gateway given.
    async fn configured(
        mode: Mode,
        memory: [usize; 4],
        statement_bound: Duration,
        limits: Limits,
    ) -> Self {
        let directory = Directory::new("sql");
        let socket = directory.path().join(".s.PGSQL.5432");
        let upstream = UnixListener::bind(&socket).unwrap();
        let unit = Writer {
            socket: socket.display().to_string(),
            uid: std::fs::metadata(directory.path()).unwrap().uid(),
            pid: std::process::id(),
            instance: INSTANCE.into(),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let gateway = Gateway::new(Arc::new(Config {
            region: REGION.into(),
            node: NODE.into(),
            keyring: Keyring {
                active: "test".into(),
                keys: HashMap::from([("test".into(), vec![7; 32])]),
            },
            maximum_memory: memory[0],
            database_memory: memory[1],
            reserve_memory: memory[2],
            guaranteed_memory: memory[3],
            statement_bound,
            limits,
        }));
        gateway
            .table
            .write()
            .await
            .replace(vec![entry(mode, 1, &operation(), &unit)]);
        let journal = Journal::default();
        let (stop, receiver) = watch::channel(false);
        let recorder = journal.clone();
        let counted = calls.clone();
        let authentication = Arc::new(Mutex::new(Authentication::Scram));
        let asks = authentication.clone();
        let (gate, open) = watch::channel(true);
        let (hold, held) = watch::channel(true);
        let roles = Arc::new(RoleLimit::new());
        let limited = roles.clone();
        let mut shutdown = receiver.clone();
        let upstream_task = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    accepted = upstream.accept() => {
                        let (stream, _) = accepted.unwrap();
                        counted.fetch_add(1, Ordering::SeqCst);
                        let (journal, authentication, open) = (recorder.clone(), *asks.lock().unwrap(), open.clone());
                        let (held, roles) = (held.clone(), limited.clone());
                        tasks.spawn(async move { let _ = postgres_session(stream, journal, authentication, open, held, roles).await; });
                    }
                }
            }
            tasks.abort_all();
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let run = gateway.clone();
        let mut shutdown = receiver.clone();
        let gateway_task = tokio::spawn(async move {
            let pending = Arc::new(Semaphore::new(128));
            let mut tasks = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        let (gateway, receiver, permit) = (run.clone(), shutdown.clone(), pending.clone().acquire_owned().await.unwrap());
                        tasks.spawn(async move { let _ = transport::serve_socket(socket, gateway, receiver, permit).await; });
                    }
                }
            }
            tasks.abort_all();
        });
        Self {
            gateway,
            port,
            unit,
            calls,
            journal,
            authentication,
            gate,
            hold,
            roles,
            stop,
            tasks: vec![upstream_task, gateway_task],
            _directory: directory,
        }
    }
    async fn sql(&self, route: &str, body: &Value) -> (u16, Value) {
        post(self.port, route, body.to_string().as_bytes()).await
    }
    /// Waits until the database has `connections` gateway sessions, none of them busy: the
    /// pooled ones wait idle for their next request.
    async fn idle(&self, connections: usize) {
        timeout(Duration::from_secs(5), async {
            loop {
                let counts = self.gateway.sessions.lock().unwrap().counts(DATABASE);
                if counts.connections == connections && counts.busy == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("sessions did not settle");
    }
    async fn stop(self) {
        let _ = self.stop.send(true);
        for task in self.tasks {
            task.await.unwrap();
        }
    }
}
/// One `POST /sql` as the Edge sends it: the route header and a sized JSON body.
async fn post(port: u16, route: &str, body: &[u8]) -> (u16, Value) {
    let (status, body) = post_bytes(port, route, body).await;
    (status, serde_json::from_slice(&body).unwrap())
}
async fn post_bytes(port: u16, route: &str, body: &[u8]) -> (u16, Vec<u8>) {
    post_with(port, route, body, "").await
}
/// One `POST /sql` with more header lines, each ended by CRLF, such as the Edge's start deadline.
async fn post_with(port: u16, route: &str, body: &[u8], extra: &str) -> (u16, Vec<u8>) {
    let mut request = format!(
        "POST /sql HTTP/1.1\r\nHost: gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-PGCF-Route: {route}\r\n{extra}\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(body);
    exchange_bytes(port, &request).await
}
async fn exchange(port: u16, request: &[u8]) -> (u16, Value) {
    let (status, body) = exchange_bytes(port, request).await;
    (status, serde_json::from_slice(&body).unwrap())
}
async fn exchange_bytes(port: u16, request: &[u8]) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut bytes = Vec::new();
    timeout(Duration::from_secs(20), stream.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    let split = bytes.windows(4).position(|v| v == b"\r\n\r\n").unwrap() + 4;
    let header = std::str::from_utf8(&bytes[..split]).unwrap();
    assert!(header.contains("Content-Type: application/json"));
    let status = header.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, bytes[split..].to_vec())
}
fn body(password: &str, queries: &[(&str, Value)], transaction: Option<Value>) -> Value {
    json!({
        "password": URL_SAFE_NO_PAD.encode(password),
        "queries": queries.iter().map(|(query, params)| json!({"query":query,"params":params})).collect::<Vec<_>>(),
        "transaction": transaction,
    })
}
fn text_field(name: &str) -> Value {
    json!({"name":name,"dataTypeID":25,"tableID":0,"columnID":0,"dataTypeSize":-1,"dataTypeModifier":-1,"format":"text"})
}

#[tokio::test]
async fn a_single_query_answers_in_the_neon_http_format_after_scram() {
    let fixture = Fixture::new().await;
    let (status, answer) = fixture
        .sql(
            &route(1),
            &body(PASSWORD, &[("select $1, $2", json!(["x", null]))], None),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        answer,
        json!({"fields":[text_field("c1"),text_field("c2")],"command":"SELECT","rowCount":1,"rows":[["x",null]],"rowAsArray":true})
    );
    fixture.idle(1).await;
    let journal = fixture.journal.entries();
    assert_eq!(
        journal[..6],
        [
            format!("startup:user=app database={DATABASE} client_encoding=UTF8"),
            "auth:ok".into(),
            "parse:select $1, $2".into(),
            "bind:[\"x\",null]".into(),
            "execute:select $1, $2".into(),
            "query:DISCARD ALL".into(),
        ]
    );
    fixture.stop().await;
}
#[tokio::test]
async fn a_batch_runs_in_one_transaction_with_the_requested_characteristics() {
    let fixture = Fixture::new().await;
    let (status, answer) = fixture
        .sql(
            &route(2),
            &body(
                PASSWORD,
                &[("insert", json!([])), ("select", json!([]))],
                Some(json!({"isolation":"Serializable","read_only":true,"deferrable":true})),
            ),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        answer,
        json!({"results":[
            {"fields":[],"command":"INSERT","rowCount":1,"rows":[],"rowAsArray":true},
            {"fields":[{"name":"?column?","dataTypeID":23,"tableID":0,"columnID":0,"dataTypeSize":4,"dataTypeModifier":-1,"format":"text"}],"command":"SELECT","rowCount":1,"rows":[["1"]],"rowAsArray":true},
        ]})
    );
    let executed: Vec<String> = fixture
        .journal
        .entries()
        .into_iter()
        .filter(|e| e.starts_with("execute:"))
        .collect();
    assert_eq!(
        executed,
        [
            "execute:BEGIN ISOLATION LEVEL SERIALIZABLE, READ ONLY, DEFERRABLE",
            "execute:insert",
            "execute:select",
            "execute:COMMIT"
        ]
    );
    // Without characteristics the batch is a plain transaction.
    fixture.idle(1).await;
    let (status, _) = fixture
        .sql(
            &route(3),
            &body(PASSWORD, &[("insert", json!([]))], Some(json!({}))),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(fixture.journal.count("execute:BEGIN"), 1);
    fixture.stop().await;
}
#[tokio::test]
async fn a_wrong_password_is_refused_as_28p01_and_no_session_is_kept() {
    let fixture = Fixture::new().await;
    // Byte for byte the Edge decoy's answer (apps/edge/test/sql.test.ts): a refused password and
    // an unknown database or role cannot be told apart.
    let decoy =
        br#"{"message":"password authentication failed","code":"28P01","severity":"FATAL"}"#;
    let request = body("wrong", &[("select", json!([]))], None).to_string();
    let (status, answer) = post_bytes(fixture.port, &route(4), request.as_bytes()).await;
    assert_eq!((status, answer.as_slice()), (400, decoy.as_slice()));
    assert_eq!(fixture.journal.count("auth:failed"), 1);
    fixture.idle(0).await;
    // A password the gateway refuses before PostgreSQL answers the same bytes.
    let request = json!({"password":URL_SAFE_NO_PAD.encode("a\0b"),"queries":[{"query":"select","params":[]}]}).to_string();
    let (status, answer) = post_bytes(fixture.port, &route(25), request.as_bytes()).await;
    assert_eq!((status, answer.as_slice()), (400, decoy.as_slice()));
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    fixture.stop().await;
}
#[tokio::test]
async fn a_pooled_session_is_reused_only_for_its_password_and_closes_when_the_database_sleeps() {
    let fixture = Fixture::new().await;
    let request = body(PASSWORD, &[("select", json!([]))], None);
    assert_eq!(fixture.sql(&route(5), &request).await.0, 200);
    fixture.idle(1).await;
    assert_eq!(fixture.sql(&route(6), &request).await.0, 200);
    fixture.idle(1).await;
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.journal.count("auth:ok"), 1);
    assert_eq!(fixture.journal.count("query:DISCARD ALL"), 2);
    // Another password never takes the pooled session: PostgreSQL decides on a new one.
    let (status, answer) = fixture
        .sql(&route(7), &body("guess", &[("select", json!([]))], None))
        .await;
    assert_eq!((status, &answer["code"]), (400, &json!("28P01")));
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 2);
    fixture.idle(1).await;
    assert_eq!(fixture.sql(&route(8), &request).await.0, 200);
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 2);
    fixture.idle(1).await;
    // The agent closes idle sessions when it puts the database to sleep.
    fixture
        .gateway
        .sessions
        .lock()
        .unwrap()
        .signal(DATABASE, Action::CloseIdle);
    fixture.idle(0).await;
    timeout(Duration::from_secs(5), async {
        while fixture.journal.count("terminate") != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fixture.stop().await;
}
#[tokio::test]
async fn a_pooled_session_is_reused_across_a_route_revision_but_not_across_a_generation() {
    // The page that carries Cloudflare's claim of a wake moves the route revision of the entry
    // and nothing else: the pooled session goes on. A role change (resetPassword) moves the
    // generation on the unit that runs, and the agent publishes it on the same writer without
    // ending the sessions of the role: PostgreSQL has a new verifier, the pooled session proved
    // the old one and is never asked again. A request at the new generation logs in itself, and
    // PostgreSQL refuses the password that was reset.
    let fixture = Fixture::new().await;
    let request = body(PASSWORD, &[("select", json!([]))], None);
    assert_eq!(fixture.sql(&route(30), &request).await.0, 200);
    fixture.idle(1).await;
    fixture.gateway.table.write().await.update(Database {
        route_revision: ROUTE_REVISION + 1,
        ..entry(Mode::Running, 1, &operation(), &fixture.unit)
    });
    assert_eq!(
        fixture
            .sql(&route_at(31, 1, ROUTE_REVISION + 1), &request)
            .await
            .0,
        200
    );
    fixture.idle(1).await;
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.journal.count("auth:ok"), 1);
    // The role's password is reset: the generation moves, and the unit is the same.
    *fixture.authentication.lock().unwrap() = Authentication::Rotated;
    fixture.gateway.table.write().await.update(Database {
        route_revision: ROUTE_REVISION + 1,
        ..entry(Mode::Running, 2, &operation(), &fixture.unit)
    });
    let (status, answer) = fixture
        .sql(&route_at(32, 2, ROUTE_REVISION + 1), &request)
        .await;
    assert_eq!(
        (status, &answer["code"]),
        (400, &json!("28P01")),
        "{answer}"
    );
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 2);
    fixture.idle(0).await;
    // The new password logs in once and is pooled at the new generation.
    let rotated = body(ROTATED, &[("select", json!([]))], None);
    assert_eq!(
        fixture
            .sql(&route_at(33, 2, ROUTE_REVISION + 1), &rotated)
            .await
            .0,
        200
    );
    fixture.idle(1).await;
    assert_eq!(
        fixture
            .sql(&route_at(34, 2, ROUTE_REVISION + 1), &rotated)
            .await
            .0,
        200
    );
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 3);
    assert_eq!(fixture.journal.count("auth:ok"), 2);
    fixture.stop().await;
}
#[tokio::test]
async fn a_postgres_error_answers_with_its_fields_and_a_failed_batch_rolls_back() {
    let fixture = Fixture::new().await;
    let (status, answer) = fixture
        .sql(&route(9), &body(PASSWORD, &[("fail", json!([]))], None))
        .await;
    assert_eq!(status, 400);
    assert_eq!(
        answer,
        json!({"message":"relation \"missing\" does not exist","code":"42P01","severity":"ERROR","position":"15","file":"parse_relation.c","routine":"parserOpenTable"})
    );
    fixture.idle(1).await;
    let (status, answer) = fixture
        .sql(
            &route(10),
            &body(
                PASSWORD,
                &[
                    ("insert", json!([])),
                    ("fail", json!([])),
                    ("select", json!([])),
                ],
                Some(json!({})),
            ),
        )
        .await;
    assert_eq!((status, &answer["code"]), (400, &json!("42P01")));
    fixture.idle(1).await;
    let journal = fixture.journal.entries();
    let tail: Vec<&str> = journal
        .iter()
        .rev()
        .take(2)
        .rev()
        .map(String::as_str)
        .collect();
    assert_eq!(tail, ["query:ROLLBACK", "query:DISCARD ALL"]);
    assert_eq!(fixture.journal.count("execute:select"), 0);
    // The session stays usable.
    let (status, _) = fixture
        .sql(&route(11), &body(PASSWORD, &[("select", json!([]))], None))
        .await;
    assert_eq!(status, 200);
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    fixture.stop().await;
}
#[tokio::test]
async fn a_connection_lost_after_the_statement_was_sent_is_unknown_and_never_retried() {
    let fixture = Fixture::new().await;
    let (status, answer) = fixture
        .sql(&route(12), &body(PASSWORD, &[("hang", json!([]))], None))
        .await;
    assert_eq!(status, 400);
    assert_eq!(answer["code"], "08007");
    assert_eq!(fixture.journal.count("execute:hang"), 1);
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    fixture.idle(0).await;
    fixture.stop().await;
}
#[tokio::test]
async fn copy_and_an_oversized_result_close_the_session() {
    let fixture = Fixture::new().await;
    let (status, answer) = fixture
        .sql(&route(13), &body(PASSWORD, &[("copy", json!([]))], None))
        .await;
    assert_eq!((status, &answer["code"]), (400, &json!("0A000")));
    fixture.idle(0).await;
    let (status, answer) = fixture
        .sql(&route(14), &body(PASSWORD, &[("big", json!([]))], None))
        .await;
    assert_eq!((status, &answer["code"]), (400, &json!("54000")));
    fixture.idle(0).await;
    // Under 10 MiB of PostgreSQL's row bytes, but over 10 MiB as the answer: what is counted is
    // what the gateway holds, not what PostgreSQL sent.
    let (status, answer) = fixture
        .sql(&route(26), &body(PASSWORD, &[("nulls", json!([]))], None))
        .await;
    assert_eq!((status, &answer["code"]), (400, &json!("54000")));
    fixture.idle(0).await;
    fixture.stop().await;
}
/// The caps of a gateway that lets one role hold many sessions, for the tests of the limits that
/// bind before the pair's cap does.
fn many_sessions() -> Limits {
    Limits {
        sql_sessions_per_role: 32,
        ..Limits::default()
    }
}
/// Stalls requests of `database` until the gateway refuses one; the others stay held.
async fn stall_until_refused(
    fixture: &Fixture,
    database: &str,
    ids: &mut usize,
) -> Vec<JoinHandle<(u16, Value)>> {
    let mut held = Vec::new();
    loop {
        *ids += 1;
        let route = route_in(database, *ids, 1, ROUTE_REVISION);
        let request = body(PASSWORD, &[("stall", json!(["163840"]))], None).to_string();
        let (port, before) = (fixture.port, fixture.journal.count("stalled"));
        let mut task = tokio::spawn(async move { post(port, &route, request.as_bytes()).await });
        timeout(Duration::from_secs(5), async {
            while fixture.journal.count("stalled") == before && !task.is_finished() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the request neither stalled nor was refused");
        // Time for the gateway to take the row in, which it may refuse.
        match timeout(Duration::from_millis(25), &mut task).await {
            Ok(refused) => {
                // The session was there; the answer's memory was not, and the statement was sent.
                let (status, answer) = refused.unwrap();
                assert_eq!(
                    (status, &answer["code"]),
                    (400, &json!("08007")),
                    "{answer}"
                );
                return held;
            }
            Err(_) => held.push(task),
        }
    }
}
#[tokio::test]
async fn two_stalled_databases_leave_another_database_its_sessions() {
    // Two databases hold answers that PostgreSQL never finishes until the shared part is spent:
    // each is a row of 160 KiB in a buffer of twice that, beside 144 KiB of session. The budgets
    // are the defaults in proportion: the database cap and the reserve are half of the total, and
    // the guaranteed share is 1 MiB.
    let fixture = Fixture::configured(
        Mode::Running,
        [4 << 20, 2 << 20, 2 << 20, 1 << 20],
        pgcf_native_gateway::sql::STATEMENT_BOUND,
        many_sessions(),
    )
    .await;
    let (second, third) = ("bbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccc");
    fixture.gateway.table.write().await.replace(
        [DATABASE, second, third]
            .map(|database| entry_of(database, Mode::Running, 1, &operation(), &fixture.unit))
            .to_vec(),
    );
    let mut ids = 100;
    let mut held = stall_until_refused(&fixture, DATABASE, &mut ids).await;
    held.extend(stall_until_refused(&fixture, second, &mut ids).await);
    assert!(held.len() > 3, "{} stalled", held.len());
    // The third database still gets a session and an answer of 128 KiB (its guaranteed share
    // is 1 MiB), and nobody's live request was cut for it.
    let wide = "c".repeat(128 * 1024);
    let (status, answer) = fixture
        .sql(
            &route_in(third, 1, 1, ROUTE_REVISION),
            &body(PASSWORD, &[("select $1", json!([wide.clone()]))], None),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["rows"][0][0], json!(wide));
    assert!(held.iter().all(|task| !task.is_finished()));
    for task in held {
        task.abort();
    }
    fixture.stop().await;
}
#[tokio::test]
async fn a_request_without_a_valid_route_or_body_reaches_no_postgres() {
    let fixture = Fixture::new().await;
    let request = body(PASSWORD, &[("select", json!([]))], None);
    let (status, answer) = fixture.sql("not-a-route", &request).await;
    assert_eq!((status, &answer["code"]), (400, &json!("08006")));
    // A route is used once.
    assert_eq!(fixture.sql(&route(15), &request).await.0, 200);
    let (status, answer) = fixture.sql(&route(15), &request).await;
    assert_eq!((status, &answer["code"]), (400, &json!("08006")));
    for invalid in [
        json!({"password":"","queries":[{"query":"select","params":[]}]}),
        json!({"password":URL_SAFE_NO_PAD.encode(PASSWORD),"queries":[]}),
        json!({"password":URL_SAFE_NO_PAD.encode(PASSWORD),"queries":[{"query":"select","params":[]},{"query":"select","params":[]}]}),
        json!({"password":URL_SAFE_NO_PAD.encode(PASSWORD),"queries":[{"query":"select","params":[1]}]}),
        json!({"password":URL_SAFE_NO_PAD.encode(PASSWORD),"queries":[{"query":"select","params":[]}],"user":"other"}),
    ]
    .into_iter()
    .enumerate()
    {
        let (status, answer) = fixture.sql(&route(100 + invalid.0), &invalid.1).await;
        let invalid = invalid.1;
        assert_eq!(status, 400, "{invalid}");
        assert!(["08P01", "28P01"].contains(&answer["code"].as_str().unwrap()), "{answer}");
    }
    let nul = body(PASSWORD, &[("select\0", json!([]))], None);
    let (status, answer) = fixture.sql(&route(17), &nul).await;
    assert_eq!((status, &answer["code"]), (400, &json!("22021")));
    let (status, answer) = exchange(
        fixture.port,
        format!(
            "GET /sql HTTP/1.1\r\nHost: gateway\r\nX-PGCF-Route: {}\r\n\r\n",
            route(18)
        )
        .as_bytes(),
    )
    .await;
    assert_eq!((status, &answer["code"]), (400, &json!("08P01")));
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    fixture.stop().await;
}
#[tokio::test]
async fn a_chunked_body_is_read_in_full() {
    let fixture = Fixture::new().await;
    let json = body(PASSWORD, &[("select $1", json!(["chunked"]))], None).to_string();
    let (first, second) = json.split_at(json.len() / 2);
    let request = format!(
        "POST /sql HTTP/1.1\r\nHost: gateway\r\nTransfer-Encoding: chunked\r\nX-PGCF-Route: {}\r\n\r\n{:x}\r\n{first}\r\n{:x};ext=1\r\n{second}\r\n0\r\n\r\n",
        route(19),
        first.len(),
        second.len()
    );
    let (status, answer) = exchange(fixture.port, request.as_bytes()).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["rows"], json!([["chunked"]]));
    fixture.stop().await;
}
#[tokio::test]
async fn a_quiesced_database_refuses_before_any_dial() {
    let fixture = Fixture::with(Mode::Quiesce).await;
    let (status, answer) = fixture
        .sql(&route(20), &body(PASSWORD, &[("select", json!([]))], None))
        .await;
    assert_eq!((status, &answer["code"]), (400, &json!("57P03")));
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
    fixture.stop().await;
}

/// What the agent publishes when it released a wake: the unit running at the claimed generation
/// and operation.
async fn release(fixture: &Fixture, generation: u64) {
    fixture.gateway.table.write().await.update(entry(
        Mode::Running,
        generation,
        &wake_operation(),
        &fixture.unit,
    ));
}
#[tokio::test]
async fn a_wake_ticket_is_held_without_a_dial_until_the_table_releases_the_unit() {
    let fixture = Fixture::with(Mode::Sleeping).await;
    let port = fixture.port;
    let request = body(PASSWORD, &[("select $1", json!(["woken"]))], None);
    let answer = tokio::spawn(async move {
        post(port, &wake_token(21, 2), request.to_string().as_bytes()).await
    });
    timeout(Duration::from_secs(5), async {
        while fixture.gateway.wakes.held(DATABASE) != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
    release(&fixture, 2).await;
    let (status, answer) = answer.await.unwrap();
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["rows"], json!([["woken"]]));
    assert_eq!(fixture.gateway.wakes.held(DATABASE), 0);
    fixture.stop().await;
}
/// Waits until the gateway has admitted a request on the unit and written its StartupMessage to
/// PostgreSQL, which holds the login at its closed gate.
async fn logging_in(fixture: &Fixture) {
    timeout(Duration::from_secs(5), async {
        while fixture
            .journal
            .count("startup:user=app database=aaaaaaaaaaaaaaaaaaaa client_encoding=UTF8")
            != 1
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the request reached PostgreSQL");
}
#[tokio::test]
async fn a_cold_request_goes_on_when_the_claim_of_its_wake_reaches_the_table_during_its_login() {
    // The agent releases the wake under the route revision it knows. Cloudflare's claim of the
    // wake runs beside the request and commits a later revision, and the page that carries it
    // reaches the agent while PostgreSQL is still logging the request in. The unit, its
    // generation and its operation are the same: the entry the agent publishes names nothing
    // the request was admitted on differently.
    let fixture = Fixture::with(Mode::Sleeping).await;
    let port = fixture.port;
    let request = body(PASSWORD, &[("select $1", json!(["woken"]))], None);
    let answer = tokio::spawn(async move {
        post(port, &wake_token(26, 2), request.to_string().as_bytes()).await
    });
    timeout(Duration::from_secs(5), async {
        while fixture.gateway.wakes.held(DATABASE) != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fixture.gate.send(false).unwrap();
    release(&fixture, 2).await;
    logging_in(&fixture).await;
    fixture.gateway.table.write().await.update(Database {
        route_revision: ROUTE_REVISION + 1,
        ..entry(Mode::Running, 2, &wake_operation(), &fixture.unit)
    });
    fixture.gate.send(true).unwrap();
    let (status, answer) = answer.await.unwrap();
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["rows"], json!([["woken"]]));
    fixture.stop().await;
}
/// Lets the reader that waits behind `held` through, and returns the write lock that queues
/// behind that read: tokio's lock is fair, so the writer goes ahead of the reader's next read.
/// A reader that has not arrived yet leaves `try_write` the lock, which is held again until one
/// has.
async fn after_next_read<'a, T>(
    table: &'a RwLock<T>,
    mut held: RwLockWriteGuard<'a, T>,
) -> RwLockWriteGuard<'a, T> {
    loop {
        tokio::time::sleep(Duration::from_millis(5)).await;
        drop(held);
        match table.try_write() {
            Ok(guard) => held = guard,
            Err(_) => return table.write().await,
        }
    }
}
#[tokio::test]
async fn a_cold_request_the_table_released_at_once_goes_on_when_the_claim_lands_between_its_two_reads()
 {
    // The request reads the table to see that its wake is released (`wake_state`, under route
    // revision 19) and reads it again to admit the route. The page with Cloudflare's claim of the
    // wake lands in between and moves the revision to 20: a released wake is admitted under its
    // revision or a later one, not refused as route_stale.
    let fixture = Fixture::with(Mode::Sleeping).await;
    release(&fixture, 2).await;
    let table = fixture.gateway.table.clone();
    let held = table.write().await;
    let port = fixture.port;
    let request = body(PASSWORD, &[("select $1", json!(["woken"]))], None);
    let answer = tokio::spawn(async move {
        post(port, &wake_token(28, 2), request.to_string().as_bytes()).await
    });
    // The request's first read of the table is granted, and this writer is behind it.
    let mut between = after_next_read(&table, held).await;
    between.update(Database {
        route_revision: ROUTE_REVISION + 1,
        ..entry(Mode::Running, 2, &wake_operation(), &fixture.unit)
    });
    drop(between);
    let (status, answer) = answer.await.unwrap();
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["rows"], json!([["woken"]]));
    fixture.stop().await;
}
#[tokio::test]
async fn a_held_cold_request_goes_on_when_the_claim_lands_between_its_release_and_its_admission() {
    // The held request reads the table for its release (`changed`, then `wake_state`) and reads
    // it again to admit the route; the claim's entry lands behind the second of the first two
    // reads, before the admission.
    let fixture = Fixture::with(Mode::Sleeping).await;
    let port = fixture.port;
    let request = body(PASSWORD, &[("select $1", json!(["woken"]))], None);
    let answer = tokio::spawn(async move {
        post(port, &wake_token(30, 2), request.to_string().as_bytes()).await
    });
    timeout(Duration::from_secs(5), async {
        while fixture.gateway.wakes.held(DATABASE) != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let table = fixture.gateway.table.clone();
    let mut released = table.write().await;
    released.update(entry(Mode::Running, 2, &wake_operation(), &fixture.unit));
    let waiting = after_next_read(&table, released).await;
    let mut between = after_next_read(&table, waiting).await;
    between.update(Database {
        route_revision: ROUTE_REVISION + 1,
        ..entry(Mode::Running, 2, &wake_operation(), &fixture.unit)
    });
    drop(between);
    let (status, answer) = answer.await.unwrap();
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["rows"], json!([["woken"]]));
    fixture.stop().await;
}
#[tokio::test]
async fn a_request_whose_database_quiesces_before_its_startup_message_is_refused_as_57p03() {
    // The route is admitted (first read of the table) and the writer is still the database's
    // (second read, before the dial); the sleep proof begins before the guarded write of the
    // StartupMessage (third read). Nothing was written to PostgreSQL, so the request is the
    // refusal an integrator retries by its code, not a failed connection.
    let fixture = Fixture::new().await;
    let table = fixture.gateway.table.clone();
    let held = table.write().await;
    let port = fixture.port;
    let request = body(PASSWORD, &[("select $1", json!(["late"]))], None);
    let answer =
        tokio::spawn(async move { post(port, &route(29), request.to_string().as_bytes()).await });
    let admitted = after_next_read(&table, held).await;
    let mut dialable = after_next_read(&table, admitted).await;
    dialable.update(entry(Mode::Quiesce, 1, &operation(), &fixture.unit));
    drop(dialable);
    let (status, answer) = answer.await.unwrap();
    assert_eq!(
        (status, &answer["code"]),
        (400, &json!("57P03")),
        "{answer}"
    );
    fixture.idle(0).await;
    assert!(
        fixture
            .journal
            .entries()
            .iter()
            .all(|entry| !entry.starts_with("startup:")),
        "{:?}",
        fixture.journal.entries()
    );
    fixture.stop().await;
}
#[tokio::test]
async fn a_request_whose_database_stops_admitting_during_its_login_writes_no_statement() {
    // The sleep proof begins between the request's admission and its first statement: the
    // statement waits for nothing and never reaches PostgreSQL.
    let fixture = Fixture::new().await;
    fixture.gate.send(false).unwrap();
    let port = fixture.port;
    let request = body(PASSWORD, &[("select $1", json!(["late"]))], None);
    let answer =
        tokio::spawn(async move { post(port, &route(27), request.to_string().as_bytes()).await });
    logging_in(&fixture).await;
    fixture.gateway.table.write().await.update(entry(
        Mode::Quiesce,
        1,
        &operation(),
        &fixture.unit,
    ));
    fixture.gate.send(true).unwrap();
    let (status, answer) = answer.await.unwrap();
    assert_eq!(
        (status, &answer["code"]),
        (400, &json!("57P03")),
        "{answer}"
    );
    fixture.idle(0).await;
    assert!(
        fixture
            .journal
            .entries()
            .iter()
            .all(|entry| !entry.starts_with("parse:") && !entry.starts_with("bind:")),
        "{:?}",
        fixture.journal.entries()
    );
    fixture.stop().await;
}
#[tokio::test]
async fn a_refused_wake_answers_with_the_detail_and_hint_of_the_contract() {
    let fixture = Fixture::with(Mode::Sleeping).await;
    let port = fixture.port;
    let request = body(PASSWORD, &[("select $1", json!(["woken"]))], None);
    let answer = tokio::spawn(async move {
        post(port, &wake_token(25, 2), request.to_string().as_bytes()).await
    });
    timeout(Duration::from_secs(5), async {
        while fixture.gateway.wakes.held(DATABASE) != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(fixture.gateway.wakes.result(&WakeResult {
        database: DATABASE.into(),
        operation: wake_operation(),
        generation: 2,
        outcome: Outcome::Refused,
        reason: Some("no_headroom".into()),
        retry_after_seconds: Some(5),
        steps_ms: Default::default(),
    }));
    let (status, answer) = answer.await.unwrap();
    assert_eq!(
        (status, &answer["code"], &answer["detail"], &answer["hint"]),
        (
            400,
            &json!("57P03"),
            &json!("node at awake capacity"),
            &json!("retry after 5 s")
        ),
        "{answer}"
    );
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
    fixture.stop().await;
}
#[tokio::test]
async fn a_cleartext_challenge_gets_no_password_and_a_trusting_session_is_not_pooled() {
    let fixture = Fixture::new().await;
    // As the WebSocket login: PostgreSQL proves the password's verifier with SCRAM or asks for
    // none; a cleartext challenge never receives the password.
    *fixture.authentication.lock().unwrap() = Authentication::Cleartext;
    let request = body(PASSWORD, &[("select", json!([]))], None);
    let (status, answer) = fixture.sql(&route(22), &request).await;
    assert_eq!((status, &answer["code"]), (400, &json!("08006")));
    timeout(Duration::from_secs(5), async {
        while fixture.journal.count("cleartext:X") != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fixture.idle(0).await;
    // A session that asked for no password has no verifier to match a later request against.
    *fixture.authentication.lock().unwrap() = Authentication::Trust;
    assert_eq!(fixture.sql(&route(23), &request).await.0, 200);
    fixture.idle(0).await;
    assert_eq!(fixture.sql(&route(24), &request).await.0, 200);
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 3);
    fixture.stop().await;
}
#[tokio::test]
async fn a_statement_past_its_bound_is_cancelled_and_answered_as_unknown() {
    // The bound is one second: the stalled statement is cancelled long before its stall would end.
    let fixture = Fixture::bounded(
        Mode::Running,
        [192 << 20, 96 << 20, 96 << 20, 3 << 20],
        Duration::from_secs(1),
    )
    .await;
    let started = std::time::Instant::now();
    let (status, answer) = fixture
        .sql(
            &route(1),
            &body(PASSWORD, &[("stall", json!(["163840"]))], None),
        )
        .await;
    assert_eq!(
        (status, &answer["code"]),
        (400, &json!("08007")),
        "{answer}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(fixture.journal.count("stalled"), 1);
    // The double's startup gave process 1 and secret 2; the cancel names that backend.
    timeout(Duration::from_secs(5), async {
        while fixture.journal.count("cancel:1:2") == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the statement was not cancelled");
    fixture.stop().await;
}
#[tokio::test]
async fn a_database_refuses_a_session_beyond_its_unauthenticated_limit_before_it_dials() {
    let fixture = Fixture::configured(
        Mode::Running,
        [192 << 20, 96 << 20, 96 << 20, 3 << 20],
        pgcf_native_gateway::sql::STATEMENT_BOUND,
        many_sessions(),
    )
    .await;
    // While the gate is closed the double answers no StartupMessage: these sessions stay
    // unauthenticated and hold their count.
    fixture.gate.send(false).unwrap();
    let request = body(PASSWORD, &[("select", json!([]))], None).to_string();
    let mut held = Vec::new();
    for id in 1..=8 {
        let (port, route, request) = (fixture.port, route(id), request.clone());
        held.push(tokio::spawn(async move {
            post(port, &route, request.as_bytes()).await
        }));
    }
    timeout(Duration::from_secs(5), async {
        while fixture.calls.load(Ordering::SeqCst) < 8 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the sessions did not dial");
    let (status, answer) = fixture
        .sql(&route(9), &body(PASSWORD, &[("select", json!([]))], None))
        .await;
    assert_eq!(
        (status, &answer["code"]),
        (400, &json!("53300")),
        "{answer}"
    );
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 8);
    fixture.gate.send(true).unwrap();
    for task in held {
        assert_eq!(task.await.unwrap().0, 200);
    }
    fixture.stop().await;
}
#[tokio::test]
async fn twenty_requests_on_a_role_at_its_limit_all_succeed_with_no_more_backends_than_the_limit() {
    // The role may have three sessions, the gateway's cap is four: PostgreSQL refuses the fourth,
    // the gateway learns the limit while the three are in use, and the other requests wait for a
    // session instead of failing.
    let fixture = Fixture::new().await;
    fixture.roles.limit.store(3, Ordering::SeqCst);
    let request = body(PASSWORD, &[("select sleep", json!([]))], None);
    let routes: Vec<String> = (200..220).map(route).collect();
    let answers =
        futures_util::future::join_all(routes.iter().map(|route| fixture.sql(route, &request)))
            .await;
    for (status, answer) in &answers {
        assert_eq!(*status, 200, "{answer}");
    }
    assert_eq!(fixture.journal.count("execute:select sleep"), 20);
    assert_eq!(fixture.roles.peak.load(Ordering::SeqCst), 3);
    // One refusal taught the limit; the sessions that finished went to the waiting requests.
    assert!(fixture.roles.refused.load(Ordering::SeqCst) <= 1);
    fixture.stop().await;
}
#[tokio::test]
async fn a_full_queue_answers_53300_before_anything_is_sent_and_the_waiters_are_served_in_turn() {
    let limits = Limits {
        sql_sessions_per_role: 1,
        ..Limits::default()
    };
    let fixture = Fixture::configured(
        Mode::Running,
        [192 << 20, 96 << 20, 96 << 20, 3 << 20],
        pgcf_native_gateway::sql::STATEMENT_BOUND,
        limits,
    )
    .await;
    // The only session of the role is busy with a statement that waits for the test.
    fixture.hold.send(false).unwrap();
    let port = fixture.port;
    let holding = body(PASSWORD, &[("select hold", json!([]))], None).to_string();
    let first = tokio::spawn(async move { post(port, &route(300), holding.as_bytes()).await });
    timeout(Duration::from_secs(5), async {
        while fixture.journal.count("execute:select hold") != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first request reached PostgreSQL");
    let waiting = body(PASSWORD, &[("select $1", json!(["waited"]))], None).to_string();
    let waiters: Vec<_> = (0..pgcf_native_gateway::sql::MAX_WAITERS)
        .map(|n| {
            let request = waiting.clone();
            tokio::spawn(async move { post(port, &route(400 + n), request.as_bytes()).await })
        })
        .collect();
    timeout(Duration::from_secs(10), async {
        while fixture.gateway.sql.waiting(DATABASE, "app") != pgcf_native_gateway::sql::MAX_WAITERS
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the queue filled");
    // One more finds the queue full and is refused before anything was sent for it.
    let sent = fixture
        .journal
        .entries()
        .iter()
        .filter(|entry| entry.starts_with("parse:"))
        .count();
    let (status, answer) = fixture
        .sql(&route(999), &body(PASSWORD, &[("select", json!([]))], None))
        .await;
    assert_eq!(status, 400, "{answer}");
    assert_eq!(answer["code"], "53300");
    assert_eq!(
        answer["message"],
        "too many connections (pgcf: sql_queue_full)"
    );
    assert_eq!(
        fixture
            .journal
            .entries()
            .iter()
            .filter(|entry| entry.starts_with("parse:"))
            .count(),
        sent
    );
    // The session comes back and serves every waiter in turn, with no second backend.
    fixture.hold.send(true).unwrap();
    assert_eq!(first.await.unwrap().0, 200);
    for waiter in waiters {
        let (status, answer) = waiter.await.unwrap();
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["rows"], json!([["waited"]]));
    }
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    fixture.stop().await;
}
#[tokio::test]
async fn a_write_whose_start_deadline_passes_while_it_waits_is_never_sent() {
    let deadline = "Pgcf-Start-Within-Ms: 300\r\n";
    let message = "request deadline passed before it was sent (pgcf: deadline)";
    let write = body(PASSWORD, &[("insert", json!([]))], None).to_string();
    // During the login: PostgreSQL does not answer the StartupMessage until the test says so.
    let fixture = Fixture::new().await;
    fixture.gate.send(false).unwrap();
    let (status, answer) = post_with(fixture.port, &route(500), write.as_bytes(), deadline).await;
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(
        (status, &answer["code"]),
        (400, &json!("57P03")),
        "{answer}"
    );
    assert_eq!(answer["message"], message);
    // The login goes on after the deadline: no statement of the request follows it.
    fixture.gate.send(true).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        fixture
            .journal
            .entries()
            .iter()
            .all(|entry| !entry.contains("insert")),
        "{:?}",
        fixture.journal.entries()
    );
    fixture.stop().await;
    // During the hold of a wake: the unit never starts, and no connection to PostgreSQL is made.
    let fixture = Fixture::with(Mode::Sleeping).await;
    let (status, answer) = post_with(
        fixture.port,
        &wake_token(501, 2),
        write.as_bytes(),
        deadline,
    )
    .await;
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(
        (status, &answer["code"]),
        (400, &json!("57P03")),
        "{answer}"
    );
    assert_eq!(answer["message"], message);
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
    fixture.stop().await;
    // During the wait for a session of the role: the only one is busy until the test lets it go.
    let (fixture, first) = capped_and_held().await;
    let queued = body(PASSWORD, &[("select $1", json!(["too late"]))], None).to_string();
    let (status, answer) = post_with(fixture.port, &route(502), queued.as_bytes(), deadline).await;
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(
        (status, &answer["code"]),
        (400, &json!("57P03")),
        "{answer}"
    );
    assert_eq!(answer["message"], message);
    fixture.hold.send(true).unwrap();
    assert_eq!(first.await.unwrap().0, 200);
    assert!(
        fixture
            .journal
            .entries()
            .iter()
            .all(|entry| !entry.contains("too late")),
        "{:?}",
        fixture.journal.entries()
    );
    fixture.stop().await;
}

/// Opens the pair's only session on a request that waits for the test to let it go, and returns
/// the fixture and that request.
async fn capped_and_held() -> (Fixture, JoinHandle<(u16, Value)>) {
    let limits = Limits {
        sql_sessions_per_role: 1,
        ..Limits::default()
    };
    let fixture = Fixture::configured(
        Mode::Running,
        [192 << 20, 96 << 20, 96 << 20, 3 << 20],
        pgcf_native_gateway::sql::STATEMENT_BOUND,
        limits,
    )
    .await;
    fixture.hold.send(false).unwrap();
    let port = fixture.port;
    let holding = body(PASSWORD, &[("select hold", json!([]))], None).to_string();
    let first = tokio::spawn(async move { post(port, &route(700), holding.as_bytes()).await });
    timeout(Duration::from_secs(5), async {
        while fixture.journal.count("execute:select hold") != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first request reached PostgreSQL");
    (fixture, first)
}
/// Waits until `count` requests wait for a session of the database's role: well within the 10 s
/// that a request waits at most, so that a request that left is not mistaken for one that gave up.
async fn waiting(fixture: &Fixture, count: usize) {
    timeout(Duration::from_secs(3), async {
        while fixture.gateway.sql.waiting(DATABASE, "app") != count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{count} requests did not wait"));
}
#[tokio::test]
async fn a_waiter_with_the_wrong_password_never_costs_the_pair_a_session() {
    let (fixture, first) = capped_and_held().await;
    let port = fixture.port;
    // A request that guesses the password waits first, then one that knows it.
    let guess = body("guess", &[("select $1", json!(["guessed"]))], None).to_string();
    let wrong = tokio::spawn(async move { post(port, &route(701), guess.as_bytes()).await });
    waiting(&fixture, 1).await;
    let right = body(PASSWORD, &[("select $1", json!(["known"]))], None).to_string();
    let known = tokio::spawn(async move { post(port, &route(702), right.as_bytes()).await });
    waiting(&fixture, 2).await;
    // The session goes to the request whose password it serves, and is neither ended nor
    // replaced: the guess is left waiting for room.
    fixture.hold.send(true).unwrap();
    assert_eq!(first.await.unwrap().0, 200);
    let (status, answer) = known.await.unwrap();
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["rows"], json!([["known"]]));
    assert_eq!(fixture.journal.count("terminate"), 0);
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    assert!(!wrong.is_finished());
    wrong.abort();
    fixture.stop().await;
}
/// One `POST /sql` whose answer is never read: the connection is the caller's to keep or drop.
async fn sent_only(port: u16, route: &str, body: &str) -> TcpStream {
    let request = format!(
        "POST /sql HTTP/1.1\r\nHost: gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-PGCF-Route: {route}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}
#[tokio::test]
async fn a_request_whose_client_went_away_leaves_the_queue_and_sends_nothing() {
    let (fixture, first) = capped_and_held().await;
    let gone = body(PASSWORD, &[("select $1", json!(["vanished"]))], None).to_string();
    let client = sent_only(fixture.port, &route(710), &gone).await;
    waiting(&fixture, 1).await;
    drop(client);
    waiting(&fixture, 0).await;
    // The session comes back and serves no one: nothing of the vanished request reaches it.
    fixture.hold.send(true).unwrap();
    assert_eq!(first.await.unwrap().0, 200);
    let (status, _) = fixture
        .sql(&route(711), &body(PASSWORD, &[("select", json!([]))], None))
        .await;
    assert_eq!(status, 200);
    assert!(
        fixture
            .journal
            .entries()
            .iter()
            .all(|entry| !entry.contains("vanished")),
        "{:?}",
        fixture.journal.entries()
    );
    fixture.stop().await;
}
#[tokio::test]
async fn a_batch_whose_early_results_fill_the_socket_is_read_while_it_is_written() {
    // The double answers each statement before it reads the next, as PostgreSQL does: the answers
    // must be read while the rest of the pipeline is written, or both sides wait for room.
    let fixture = Fixture::new().await;
    let value = "x".repeat(128 * 1024);
    let queries = vec![("select $1", json!([value])); 16];
    let (status, answer) = fixture
        .sql(&route(720), &body(PASSWORD, &queries, Some(json!({}))))
        .await;
    assert_eq!((status, &answer["code"]), (200, &Value::Null));
    assert_eq!(answer["results"].as_array().unwrap().len(), queries.len());
    fixture.stop().await;
}
#[tokio::test]
async fn a_request_older_than_the_pairs_session_is_refused_as_57p03_instead_of_looping() {
    // A request admitted just before a role or database change meets a session made after it. The
    // table is moved back to stand for the admission that came first.
    let limits = Limits {
        sql_sessions_per_role: 1,
        ..Limits::default()
    };
    let memory = [192 << 20, 96 << 20, 96 << 20, 3 << 20];
    let bound = pgcf_native_gateway::sql::STATEMENT_BOUND;
    let fixture = Fixture::configured(Mode::Running, memory, bound, limits).await;
    let at = async |generation: u64| {
        fixture.gateway.table.write().await.update(entry(
            Mode::Running,
            generation,
            &operation(),
            &fixture.unit,
        ));
    };
    let request = body(PASSWORD, &[("select", json!([]))], None);
    let older = async |id: usize| {
        let answer = timeout(Duration::from_secs(5), fixture.sql(&route(id), &request))
            .await
            .expect("the older request did not end");
        assert_eq!(
            (answer.0, &answer.1["code"]),
            (400, &json!("57P03")),
            "{}",
            answer.1
        );
    };
    // The newer session is in use, and comes to the older request while it waits.
    fixture.hold.send(false).unwrap();
    at(2).await;
    let (port, newer) = (
        fixture.port,
        body(PASSWORD, &[("select hold", json!([]))], None).to_string(),
    );
    let held = tokio::spawn(async move {
        post(port, &route_at(721, 2, ROUTE_REVISION), newer.as_bytes()).await
    });
    while fixture.journal.count("execute:select hold") == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    at(1).await;
    tokio::join!(older(722), async {
        waiting(&fixture, 1).await;
        fixture.hold.send(true).unwrap();
    });
    assert_eq!(held.await.unwrap().0, 200);
    // The newer session is idle in the pool when the older request arrives.
    fixture.idle(1).await;
    older(723).await;
    assert_eq!(fixture.journal.count("execute:select"), 0);
    fixture.stop().await;
}
