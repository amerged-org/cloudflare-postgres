// SPDX-License-Identifier: Apache-2.0
//! The gateway against a real PostgreSQL 18. The test plays the node agent on its channel: it
//! sends the table, starts and stops the database's PostgreSQL as the agent starts and stops its
//! unit, and answers the gateway's wakes. Clients connect through the gateway's WebSocket and
//! HTTP SQL ports as the Edge does.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, KeyInit, Mac};
use pgcf_native_gateway::{
    http, local,
    transport::{self, Config, Gateway},
};
use pgcf_native_protocol::{
    agent::{
        self, ConnStages, ControlAction, Database, FromGateway, Mode, SessionStatus, ToGateway,
        Writer,
    },
    route::Keyring,
    wake::{self, MAX_HELD_PER_DATABASE, Outcome, WakeClaims, WakeResult},
    wire,
};
use pgcf_test_postgres::{Cluster, Directory, binaries};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{collections::HashMap, os::unix::fs::MetadataExt, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream, UnixListener},
    sync::{Semaphore, mpsc, watch},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

const DATABASE: &str = "aaaaaaaaaaaaaaaaaaaa";
const REGION: &str = "eu-test";
/// The node the gateway serves, which every route names.
const NODE: &str = "nod_aaaaaaaaaaaaaaaaaaaa";
const PASSWORD: &str = "local mode secret";
/// The unit's invocation ID, as the agent reports it.
const INSTANCE: &str = "0f6c2d8e-5b7a-4c1e-9a3b-2d4e6f8a0b1c";
const ROUTE_REVISION: u64 = 19;

fn operation(letter: char) -> String {
    format!("op_{}", letter.to_string().repeat(20))
}
fn cid(id: usize) -> String {
    format!("01234567-89ab-4def-8123-{id:012x}")
}
fn token(prefix: &str, domain: &str, claims: Value) -> String {
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
    let mut mac = Hmac::<Sha256>::new_from_slice(&[7; 32]).unwrap();
    mac.update(format!("{domain}{payload}").as_bytes());
    let signature = mac.finalize().into_bytes();
    format!("{prefix}.{payload}.{}", URL_SAFE_NO_PAD.encode(signature))
}
/// The admission route Cloudflare signs for a running database: its generation, the unit and the
/// route revision.
fn route(id: usize, generation: u64, instance: &str) -> String {
    route_at(id, generation, instance, ROUTE_REVISION)
}
fn route_at(id: usize, generation: u64, instance: &str, route_revision: u64) -> String {
    route_to(DATABASE, id, generation, instance, route_revision)
}
fn route_to(
    database: &str,
    id: usize,
    generation: u64,
    instance: &str,
    route_revision: u64,
) -> String {
    let now = http::now() / 1000;
    token(
        wire("nodeRouteTokenPrefix"),
        wire("nodeRouteSignatureDomain"),
        json!({"v":6,"db":database,"user":"app","cid":cid(id),"rg":REGION,"kid":"test","iat":now,"exp":now+30,"rev":generation,"route_revision":route_revision,"node":NODE,"inst":instance}),
    )
}
/// The wake ticket Cloudflare signs for a sleeping database.
fn ticket(id: usize, generation: u64, operation: &str) -> String {
    ticket_at(id, generation, operation, ROUTE_REVISION)
}
fn ticket_at(id: usize, generation: u64, operation: &str, route_revision: u64) -> String {
    let now = http::now() / 1000;
    token(
        "v5",
        "pgcf-route/v5\n",
        json!({"v":5,"db":DATABASE,"user":"app","cid":cid(id),"rg":REGION,"kid":"test","iat":now,"exp":now+30,"op":operation,"gen":generation,"route_revision":route_revision,"rh":"c".repeat(64)}),
    )
}

/// The claims of a wake ticket, as the gateway verifies them.
fn claims(gateway: &Gateway, id: usize, generation: u64, operation: &str) -> WakeClaims {
    wake::verify_wake(
        Some(&ticket(id, generation, operation)),
        &gateway.config.keyring.keys,
        REGION,
        http::now(),
    )
    .unwrap()
}

/// The database's PostgreSQL, with the tenant role `app` that logs in with SCRAM-SHA-256.
fn database_cluster(bin: &Path) -> Cluster {
    let mut cluster = Cluster::init(
        bin,
        "",
        "local all app scram-sha-256\nlocal all all trust\n",
    );
    cluster.start(&[]);
    cluster.psql(
        "postgres",
        &format!("create role app login password '{PASSWORD}'"),
    );
    cluster.psql("postgres", &format!("create database {DATABASE} owner app"));
    cluster
}
/// The unit as the agent reports it.
fn unit(cluster: &Cluster) -> Writer {
    Writer {
        socket: cluster.socket().display().to_string(),
        uid: std::fs::metadata(&cluster.data).unwrap().uid(),
        pid: cluster.pid(),
        instance: INSTANCE.into(),
    }
}
fn entry(generation: u64, operation: &str, mode: Mode, writer: Option<Writer>) -> Database {
    Database {
        database: DATABASE.into(),
        generation,
        operation: operation.into(),
        mode,
        route_revision: ROUTE_REVISION,
        replication: None,
        writer,
    }
}

enum Command {
    Send(ToGateway),
    Disconnect,
}
/// A gateway on loopback, and the test's end of its agent channel.
struct Node {
    gateway: Arc<Gateway>,
    port: u16,
    connections: mpsc::UnboundedReceiver<()>,
    messages: mpsc::UnboundedReceiver<FromGateway>,
    /// The stage marks that passed while the test waited for other messages.
    stages: Vec<ConnStages>,
    commands: mpsc::UnboundedSender<Command>,
    stop: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
    _directory: Directory,
}
impl Node {
    async fn start() -> Self {
        let directory = Directory::new("gw");
        let socket = directory.path().join("agent.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (connected, connections) = mpsc::unbounded_channel();
        let (received, messages) = mpsc::unbounded_channel();
        let (commands, mut queue) = mpsc::unbounded_channel::<Command>();
        let agent = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let _ = connected.send(());
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                loop {
                    tokio::select! {
                        line = lines.next_line() => match line {
                            Ok(Some(line)) => {
                                let _ = received.send(agent::decode_from_gateway(line.as_bytes()).unwrap());
                            }
                            _ => break,
                        },
                        command = queue.recv() => match command {
                            Some(Command::Send(message)) => writer.write_all(&agent::encode(&message)).await.unwrap(),
                            Some(Command::Disconnect) => break,
                            None => return,
                        },
                    }
                }
            }
        });
        let gateway = Gateway::new(Arc::new(Config {
            region: REGION.into(),
            node: NODE.into(),
            keyring: Keyring {
                active: "test".into(),
                keys: HashMap::from([("test".into(), vec![7; 32])]),
            },
            maximum_memory: 192 * 1024 * 1024,
            database_memory: 96 * 1024 * 1024,
            reserve_memory: 96 * 1024 * 1024,
            guaranteed_memory: 3 * 1024 * 1024,
            statement_bound: pgcf_native_gateway::sql::STATEMENT_BOUND,
            limits: pgcf_native_gateway::transport::Limits::default(),
        }));
        let (stop, receiver) = watch::channel(false);
        let channel = tokio::spawn(local::synchronize(
            gateway.clone(),
            socket,
            receiver.clone(),
        ));
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        let serving = gateway.clone();
        let server = tokio::spawn(async move {
            let pending = Arc::new(Semaphore::new(128));
            let mut shutdown = receiver.clone();
            let mut sessions = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    accepted = tcp.accept() => {
                        let (socket, _) = accepted.unwrap();
                        let (gateway, receiver) = (serving.clone(), receiver.clone());
                        let permit = pending.clone().acquire_owned().await.unwrap();
                        sessions.spawn(async move {
                            let _ = transport::serve_socket(socket, gateway, receiver, permit).await;
                        });
                    }
                }
            }
            sessions.abort_all();
        });
        let mut node = Self {
            gateway,
            port,
            connections,
            messages,
            stages: Vec::new(),
            commands,
            stop,
            tasks: vec![agent, channel, server],
            _directory: directory,
        };
        node.connected().await;
        node
    }
    async fn connected(&mut self) {
        timeout(Duration::from_secs(10), self.connections.recv())
            .await
            .expect("the gateway connects to the agent")
            .unwrap();
    }
    fn send(&self, message: ToGateway) {
        let _ = self.commands.send(Command::Send(message));
    }
    /// Sends the table and waits until the gateway applied it.
    async fn table(&self, databases: Vec<Database>) {
        self.send(ToGateway::Table { databases });
        self.until(|table| table.synchronized()).await;
    }
    /// Sends one entry and waits until the gateway applied it.
    async fn update(&self, database: Database) {
        let expected = database.clone();
        self.send(ToGateway::Database { database });
        self.until(|table| table.record(DATABASE) == Some(&expected))
            .await;
    }
    async fn until(&self, done: impl Fn(&local::LocalTable) -> bool) {
        let table = &self.gateway.table;
        timeout(Duration::from_secs(10), async {
            while !done(&*table.read().await) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the gateway applies the agent's message");
    }
    /// The next message of the gateway that `pick` takes; others are skipped.
    async fn receive(&mut self, pick: impl Fn(&FromGateway) -> bool) -> FromGateway {
        timeout(Duration::from_secs(20), async {
            loop {
                let message = self.messages.recv().await.unwrap();
                if pick(&message) {
                    return message;
                }
                if let FromGateway::ConnStages(stages) = message {
                    self.stages.push(stages);
                }
            }
        })
        .await
        .expect("the gateway answers the agent")
    }
    async fn control(&mut self, id: u64, action: ControlAction, generation: u64) -> FromGateway {
        self.send(ToGateway::Control {
            id,
            action,
            database: DATABASE.into(),
            generation,
        });
        self.receive(|message| matches!(message, FromGateway::Status { id: answered, .. } if *answered == id))
            .await
    }
    async fn upgrade(&self, route: &str) -> Result<Client, u16> {
        let mut request = format!("ws://127.0.0.1:{}/pg", self.port)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("x-pgcf-route", route.parse().unwrap());
        match timeout(Duration::from_secs(10), connect_async(request))
            .await
            .unwrap()
        {
            Ok((socket, _)) => Ok(Client {
                socket,
                buffer: Vec::new(),
            }),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                Err(response.status().as_u16())
            }
            Err(error) => panic!("{error}"),
        }
    }
    /// One `POST /sql` as the Edge sends it.
    async fn sql(&self, route: &str, query: &str) -> (u16, Value) {
        Self::sql_on(self.port, route, query).await
    }
    async fn sql_on(port: u16, route: &str, query: &str) -> (u16, Value) {
        let queries = json!([{"query":query,"params":[]}]);
        Self::sql_request(port, route, json!({"queries":queries})).await
    }
    /// One `POST /sql` with this body, to which the role's password is added.
    async fn sql_request(port: u16, route: &str, mut body: Value) -> (u16, Value) {
        body["password"] = URL_SAFE_NO_PAD.encode(PASSWORD).into();
        let body = body.to_string();
        let request = format!(
            "POST /sql HTTP/1.1\r\nHost: gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-PGCF-Route: {route}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        timeout(Duration::from_secs(30), stream.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let split = bytes.windows(4).position(|v| v == b"\r\n\r\n").unwrap() + 4;
        let status = std::str::from_utf8(&bytes[..split])
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, serde_json::from_slice(&bytes[split..]).unwrap())
    }
    /// The status of `GET /readyz`.
    async fn readyz(&self) -> u16 {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        stream
            .write_all(b"GET /readyz HTTP/1.1\r\nHost: gateway\r\n\r\n")
            .await
            .unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        let text = String::from_utf8(bytes).unwrap();
        text.split_whitespace().nth(1).unwrap().parse().unwrap()
    }
    async fn finish(self) {
        let _ = self.stop.send(true);
        for task in self.tasks {
            task.abort();
            let _ = task.await;
        }
    }
}

/// A PostgreSQL client over the gateway's WebSocket.
struct Client {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    buffer: Vec<u8>,
}
fn startup() -> Vec<u8> {
    startup_to(DATABASE)
}
fn startup_to(database: &str) -> Vec<u8> {
    let body = format!("user\0app\0database\0{database}\0\0");
    let mut bytes = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(&196_608u32.to_be_bytes());
    bytes.extend_from_slice(body.as_bytes());
    bytes
}
fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    bytes.extend_from_slice(body);
    bytes
}
fn query(sql: &str) -> Vec<u8> {
    frame(b'Q', format!("{sql}\0").as_bytes())
}
/// The value of the ErrorResponse field `tag` (`C` SQLSTATE, `D` DETAIL, `H` HINT).
fn error_field(body: &[u8], tag: u8) -> Option<String> {
    body.split(|byte| *byte == 0)
        .find_map(|field| field.strip_prefix(&[tag]))
        .map(|value| String::from_utf8_lossy(value).into_owned())
}
fn sqlstate(body: &[u8]) -> String {
    error_field(body, b'C').unwrap_or_default()
}
impl Client {
    async fn send(&mut self, bytes: Vec<u8>) {
        self.socket
            .send(Message::Binary(bytes.into()))
            .await
            .unwrap();
    }
    /// The next PostgreSQL message, or none once the gateway closed the connection.
    async fn message(&mut self) -> Option<(u8, Vec<u8>)> {
        loop {
            if self.buffer.len() >= 5 {
                let length = u32::from_be_bytes(self.buffer[1..5].try_into().unwrap()) as usize;
                if self.buffer.len() > length {
                    let message: Vec<u8> = self.buffer.drain(..=length).collect();
                    return Some((message[0], message[5..].to_vec()));
                }
            }
            match timeout(Duration::from_secs(30), self.socket.next())
                .await
                .expect("the gateway answers")
            {
                Some(Ok(Message::Binary(bytes))) => self.buffer.extend_from_slice(&bytes),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return None,
            }
        }
    }
    /// The messages through ReadyForQuery.
    async fn until_ready(&mut self) -> Vec<(u8, Vec<u8>)> {
        let mut messages = Vec::new();
        loop {
            let message = self.message().await.expect("PostgreSQL answers");
            let ready = message.0 == b'Z';
            messages.push(message);
            if ready {
                return messages;
            }
        }
    }
    /// The StartupMessage with the password pipelined behind it, as the Edge's clients send it:
    /// the gateway asks for it in clear text and logs in to PostgreSQL with SCRAM itself.
    async fn login(&mut self) {
        self.login_to(DATABASE).await;
    }
    async fn login_to(&mut self, database: &str) {
        let mut bytes = startup_to(database);
        bytes.extend_from_slice(&frame(b'p', format!("{PASSWORD}\0").as_bytes()));
        self.send(bytes).await;
        assert_eq!(self.message().await, Some((b'R', vec![0, 0, 0, 3])));
        let answer = self.until_ready().await;
        assert_eq!(answer[0], (b'R', vec![0, 0, 0, 0]), "{answer:?}");
        assert!(answer.iter().all(|(tag, _)| *tag != b'E'));
    }
    /// The first column of the first row of a simple query.
    async fn value(&mut self, sql: &str) -> String {
        self.send(query(sql)).await;
        let answer = self.until_ready().await;
        let row = answer
            .iter()
            .find(|(tag, _)| *tag == b'D')
            .unwrap_or_else(|| panic!("no row: {answer:?}"));
        let length = i32::from_be_bytes(row.1[2..6].try_into().unwrap()) as usize;
        String::from_utf8(row.1[6..6 + length].to_vec()).unwrap()
    }
    /// The error the gateway ended the connection with: SQLSTATE, DETAIL and HINT.
    async fn refusal(&mut self) -> (String, Option<String>, Option<String>) {
        loop {
            match self.message().await {
                Some((b'E', body)) => {
                    return (
                        sqlstate(&body),
                        error_field(&body, b'D'),
                        error_field(&body, b'H'),
                    );
                }
                Some(_) => {}
                None => panic!("closed without an error"),
            }
        }
    }
    /// The SQLSTATE of the error the gateway ended the connection with.
    async fn refused(&mut self) -> String {
        self.refusal().await.0
    }
    /// Nothing reaches the client within `bound`.
    async fn silent(&mut self, bound: Duration) {
        assert!(self.buffer.is_empty(), "{:?}", self.buffer);
        if let Ok(message) = timeout(bound, self.socket.next()).await {
            panic!("the client received {message:?}");
        }
    }
    /// The close frame the gateway ended the connection with.
    async fn closed(&mut self) -> Option<(u16, String)> {
        loop {
            match timeout(Duration::from_secs(30), self.socket.next())
                .await
                .expect("the gateway closes")
            {
                Some(Ok(Message::Close(frame))) => {
                    return frame.map(|frame| (u16::from(frame.code), frame.reason.to_string()));
                }
                Some(Ok(_)) => {}
                _ => return None,
            }
        }
    }
}
/// How long a ping behind a write must stay unanswered before the relay counts as stuck in it. A
/// relay, or a test runtime, that is only stalled by the machine's load answers late; one that
/// waits for room in PostgreSQL's socket never does.
#[cfg(target_os = "linux")]
const STUCK_FOR: Duration = Duration::from_secs(4);
#[cfg(target_os = "linux")]
impl Client {
    /// Whether the gateway's relay is stuck in the write of the message sent last. It reads a ping
    /// only after the messages before it were written to PostgreSQL, so a ping that stays
    /// unanswered for `STUCK_FOR` shows the relay stuck in that write.
    async fn stuck_in_write(&mut self) -> bool {
        self.socket
            .send(Message::Ping(Vec::new().into()))
            .await
            .unwrap();
        timeout(STUCK_FOR, async {
            loop {
                match self.socket.next().await {
                    Some(Ok(Message::Pong(_))) => return,
                    Some(Ok(_)) => {}
                    other => panic!("the gateway ended the connection: {other:?}"),
                }
            }
        })
        .await
        .is_err()
    }
}
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(work)
}
/// `sql` as the superuser in the tenant's database, `psql -At`.
#[cfg(target_os = "linux")]
fn tenant_sql(cluster: &Cluster, sql: &str) -> String {
    let output = cluster
        .client("psql")
        .args([
            "-X", "-A", "-t", "-q", "-U", "postgres", "-d", DATABASE, "-c", sql,
        ])
        .output()
        .expect("psql runs");
    assert!(
        output.status.success(),
        "psql: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_route_reaches_the_running_unit_only_through_its_own_socket() {
    let Some(bin) = binaries() else { return };
    let cluster = blocking(|| database_cluster(&bin));
    let node = Node::start().await;
    let running = entry(1, &operation('a'), Mode::Running, Some(unit(&cluster)));
    node.table(vec![running.clone()]).await;

    let mut client = node.upgrade(&route(1, 1, INSTANCE)).await.unwrap();
    client.login().await;
    assert_eq!(client.value("select 41 + 1").await, "42");
    assert_eq!(client.value("select current_user").await, "app");

    // A route of another unit, generation or route revision is stale.
    let other = "1f6c2d8e-5b7a-4c1e-9a3b-2d4e6f8a0b1c";
    assert_eq!(node.upgrade(&route(2, 1, other)).await.err(), Some(503));
    assert_eq!(node.upgrade(&route(3, 2, INSTANCE)).await.err(), Some(503));
    for revision in [ROUTE_REVISION - 1, ROUTE_REVISION + 1] {
        assert_eq!(
            node.upgrade(&route_at(10 + revision as usize, 1, INSTANCE, revision))
                .await
                .err(),
            Some(503)
        );
    }
    // The token is used once.
    assert_eq!(node.upgrade(&route(1, 1, INSTANCE)).await.err(), Some(403));

    // A socket served by another process than the unit's main PID is never written to.
    let impostor_path = cluster.root().join("impostor.sock");
    let impostor = UnixListener::bind(&impostor_path).unwrap();
    let mut forged = unit(&cluster);
    forged.socket = impostor_path.display().to_string();
    node.update(entry(1, &operation('a'), Mode::Running, Some(forged)))
        .await;
    let mut client_two = node.upgrade(&route(4, 1, INSTANCE)).await.unwrap();
    let mut bytes = startup();
    bytes.extend_from_slice(&frame(b'p', format!("{PASSWORD}\0").as_bytes()));
    client_two.send(bytes).await;
    assert_eq!(client_two.refused().await, "08006");
    let (mut stream, _) = timeout(Duration::from_secs(5), impostor.accept())
        .await
        .unwrap()
        .unwrap();
    let mut received = Vec::new();
    timeout(Duration::from_secs(5), stream.read_to_end(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert!(received.is_empty(), "the impostor received {received:?}");
    // The established session's writer changed: it is closed.
    assert_eq!(client.closed().await.map(|frame| frame.0), Some(1012));

    // The unit's socket under another uid is refused as well.
    let mut other_user = unit(&cluster);
    other_user.uid += 1;
    node.update(entry(1, &operation('a'), Mode::Running, Some(other_user)))
        .await;
    let mut client_three = node.upgrade(&route(5, 1, INSTANCE)).await.unwrap();
    let mut bytes = startup();
    bytes.extend_from_slice(&frame(b'p', format!("{PASSWORD}\0").as_bytes()));
    client_three.send(bytes).await;
    assert_eq!(client_three.refused().await, "08006");

    // Back on the unit, HTTP SQL runs there too.
    node.update(running).await;
    let (status, answer) = node
        .sql(&route(6, 1, INSTANCE), "select 6 * 7 as answer")
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["rows"], json!([["42"]]));
    node.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_wake_reaches_the_unit_the_agent_started_for_it() {
    let Some(bin) = binaries() else { return };
    let mut cluster = blocking(|| database_cluster(&bin));
    blocking(|| cluster.stop());
    let mut node = Node::start().await;
    node.table(vec![entry(1, &operation('a'), Mode::Sleeping, None)])
        .await;
    // Without a wake ticket a sleeping database admits nothing.
    assert_eq!(node.upgrade(&route(1, 1, INSTANCE)).await.err(), Some(503));

    let wake = operation('w');
    let mut client = node.upgrade(&ticket(2, 2, &wake)).await.unwrap();
    let mut bytes = startup();
    bytes.extend_from_slice(&frame(b'p', format!("{PASSWORD}\0").as_bytes()));
    client.send(bytes).await;
    // The wake reaches the agent while the connection is held.
    let FromGateway::Wake { wake: request } = node
        .receive(|message| matches!(message, FromGateway::Wake { .. }))
        .await
    else {
        unreachable!()
    };
    assert_eq!(
        (
            request.database.as_str(),
            request.generation,
            &request.operation
        ),
        (DATABASE, 2, &wake)
    );
    // The agent admits the wake, starts the unit and releases it.
    blocking(|| cluster.start(&[]));
    node.send(ToGateway::Database {
        database: entry(2, &wake, Mode::Running, Some(unit(&cluster))),
    });
    node.send(ToGateway::WakeResult {
        result: WakeResult {
            database: DATABASE.into(),
            operation: wake.clone(),
            generation: 2,
            outcome: Outcome::Started,
            reason: None,
            retry_after_seconds: None,
            steps_ms: Default::default(),
        },
    });
    assert_eq!(client.message().await, Some((b'R', vec![0, 0, 0, 3])));
    let answer = client.until_ready().await;
    assert_eq!(answer[0], (b'R', vec![0, 0, 0, 0]), "{answer:?}");
    assert_eq!(client.value("select 'awake'").await, "awake");
    // A later connection of the same wake is routed at once, over WebSocket and HTTP SQL.
    let mut second = node.upgrade(&ticket(3, 2, &wake)).await.unwrap();
    second.login().await;
    let (status, answer) = node.sql(&ticket(4, 2, &wake), "select 'also awake'").await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["rows"], json!([["also awake"]]));
    // A ticket of an older generation is stale, and so is one of the wake's generation and
    // operation whose route revision the agent's entry has not reached.
    assert_eq!(
        node.upgrade(&ticket(5, 1, &operation('s'))).await.err(),
        Some(503)
    );
    assert_eq!(
        node.upgrade(&ticket_at(6, 2, &wake, ROUTE_REVISION + 1))
            .await
            .err(),
        Some(503)
    );
    // Cloudflare's claim of the wake moved the route revision past an earlier ticket's: it is
    // routed under the entry's revision.
    let mut earlier = node
        .upgrade(&ticket_at(7, 2, &wake, ROUTE_REVISION - 1))
        .await
        .unwrap();
    earlier.login().await;
    node.finish().await;
}

/// The contract's answer to every refused wake: 57P03 with the DETAIL of an admission refusal and
/// the HINT of its retry hint (`refusals` of node-local.generated.json), the other reasons bare.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_wake_ends_its_held_connections_with_the_57p03_the_contract_names() {
    let Some(_bin) = binaries() else { return };
    let mut node = Node::start().await;
    node.table(vec![entry(1, &operation('a'), Mode::Sleeping, None)])
        .await;
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../packages/contracts/native/node-local.generated.json"
    ))
    .unwrap();
    let refusals = vectors["refusals"].as_array().unwrap();
    assert!(refusals.len() > 2);
    for (index, vector) in refusals.iter().enumerate() {
        let (generation, wake) = (2 + index as u64, operation('w'));
        let mut client = node
            .upgrade(&ticket(index + 1, generation, &wake))
            .await
            .unwrap();
        client.send(startup()).await;
        node.receive(|message| matches!(message, FromGateway::Wake { .. }))
            .await;
        node.send(ToGateway::WakeResult {
            result: WakeResult {
                database: DATABASE.into(),
                operation: wake,
                generation,
                outcome: Outcome::Refused,
                reason: Some(vector["reason"].as_str().unwrap().into()),
                retry_after_seconds: vector["retry_after_seconds"].as_u64().map(|s| s as u32),
                steps_ms: Default::default(),
            },
        });
        let (code, detail, hint) = client.refusal().await;
        assert_eq!(code, "57P03", "{vector}");
        assert_eq!(detail.as_deref(), vector["detail"].as_str(), "{vector}");
        assert_eq!(hint.as_deref(), vector["hint"].as_str(), "{vector}");
    }
    node.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sleep_quiesces_holds_and_closes_the_sessions_the_agent_asks_for() {
    let Some(bin) = binaries() else { return };
    let mut cluster = blocking(|| database_cluster(&bin));
    let mut node = Node::start().await;
    let generation = 1;
    let running = entry(
        generation,
        &operation('a'),
        Mode::Running,
        Some(unit(&cluster)),
    );
    let quiescing = Database {
        mode: Mode::Quiesce,
        ..running.clone()
    };
    node.table(vec![running.clone()]).await;
    let mut idle = node.upgrade(&route(1, 1, INSTANCE)).await.unwrap();
    idle.login().await;
    let mut busy = node.upgrade(&route(2, 1, INSTANCE)).await.unwrap();
    busy.login().await;
    busy.send(query("begin")).await;
    busy.until_ready().await;

    // The agent quiesces: a session in a transaction is busy, so the sleep is refused, and what
    // a client sends meanwhile waits.
    node.update(quiescing.clone()).await;
    assert!(matches!(
        node.control(1, ControlAction::Begin, generation).await,
        FromGateway::Status {
            status: SessionStatus::Busy,
            connections: 2,
            ..
        }
    ));
    assert_eq!(node.upgrade(&route(3, 1, INSTANCE)).await.err(), Some(503));
    idle.send(query("select 'held'")).await;
    // Not a byte of it reaches PostgreSQL while the database quiesces: the guard and the
    // checkpoint of the sleep proof rely on it. No answer comes, and PostgreSQL never ran it.
    idle.silent(Duration::from_millis(300)).await;
    assert_eq!(
        blocking(|| cluster.psql(
            "postgres",
            "select count(*) from pg_stat_activity where query = 'select ''held'''"
        )),
        "0"
    );
    assert!(matches!(
        node.control(2, ControlAction::Close, generation).await,
        FromGateway::Status {
            status: SessionStatus::Busy,
            ..
        }
    ));
    // The agent gives up the sleep: the held bytes run.
    node.update(running.clone()).await;
    let answer = idle.until_ready().await;
    assert!(
        answer
            .iter()
            .any(|(tag, body)| *tag == b'D' && body.ends_with(b"held"))
    );
    busy.send(query("commit")).await;
    busy.until_ready().await;

    // The next sleep finds both idle: they close as a sleeping database closes them.
    node.update(quiescing).await;
    assert!(matches!(
        node.control(3, ControlAction::Begin, generation).await,
        FromGateway::Status {
            status: SessionStatus::Idle,
            connections: 2,
            ..
        }
    ));
    assert!(matches!(
        node.control(4, ControlAction::Close, generation).await,
        FromGateway::Status {
            status: SessionStatus::Closed,
            connections: 0,
            ..
        }
    ));
    for client in [&mut idle, &mut busy] {
        assert_eq!(
            client.closed().await,
            Some((1000, "database sleeping".into()))
        );
    }
    // A request for another generation does not apply.
    assert!(matches!(
        node.control(5, ControlAction::Status, generation + 1).await,
        FromGateway::Status {
            status: SessionStatus::Mismatch,
            ..
        }
    ));
    blocking(|| cluster.stop());
    node.update(entry(generation, &operation('a'), Mode::Sleeping, None))
        .await;
    assert_eq!(node.upgrade(&route(4, 1, INSTANCE)).await.err(), Some(503));
    node.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_outlive_the_agent_channel_and_new_routes_wait_for_its_table() {
    let Some(bin) = binaries() else { return };
    let cluster = blocking(|| database_cluster(&bin));
    let mut node = Node::start().await;
    let running = entry(1, &operation('a'), Mode::Running, Some(unit(&cluster)));
    node.table(vec![running.clone()]).await;
    let mut client = node.upgrade(&route(1, 1, INSTANCE)).await.unwrap();
    client.login().await;
    node.send(ToGateway::Activity {
        id: 7,
        database: DATABASE.into(),
    });
    let FromGateway::Activity { report, .. } = node
        .receive(|message| matches!(message, FromGateway::Activity { id: 7, .. }))
        .await
    else {
        unreachable!()
    };
    assert_eq!(
        (report.connections, report.authenticated_connections),
        (1, 1)
    );

    // The agent restarts: the gateway admits nothing new, and the session keeps its unit.
    let _ = node.commands.send(Command::Disconnect);
    node.until(|table| !table.synchronized()).await;
    assert_eq!(node.upgrade(&route(2, 1, INSTANCE)).await.err(), Some(503));
    assert_eq!(client.value("select 'still here'").await, "still here");
    // The agent's first message on the new channel must be its table.
    node.connected().await;
    node.send(ToGateway::Removed {
        database: DATABASE.into(),
    });
    node.connected().await;
    node.table(vec![running]).await;
    let mut again = node.upgrade(&route(3, 1, INSTANCE)).await.unwrap();
    again.login().await;
    assert_eq!(client.value("select 'and here'").await, "and here");
    // A database the agent removes closes its sessions.
    node.send(ToGateway::Removed {
        database: DATABASE.into(),
    });
    assert!(client.closed().await.is_some());
    node.finish().await;
}

/// Another tenant's database on the node, served here by the same PostgreSQL.
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbb";
/// A database the agent changes while a write is stuck; nobody connects to it.
const UNRELATED: &str = "cccccccccccccccccccc";
/// More than a Unix socket holds, so that a write of it blocks while PostgreSQL reads nothing.
const STALLING_BYTES: usize = 3 * 1024 * 1024;
/// What the others are given while a write is stuck: far below the write's own bound of 10 s.
const PROMPT: Duration = Duration::from_secs(3);

/// A node whose `DATABASE` (the tenant that stalls) and `OTHER` (another tenant) run on one
/// PostgreSQL, with `UNRELATED` asleep.
async fn shared_node(cluster: &Cluster) -> Node {
    let node = Node::start().await;
    let running = |database: &str| Database {
        database: database.into(),
        ..entry(1, &operation('a'), Mode::Running, Some(unit(cluster)))
    };
    node.table(vec![
        running(DATABASE),
        running(OTHER),
        Database {
            database: UNRELATED.into(),
            ..entry(1, &operation('a'), Mode::Sleeping, None)
        },
    ])
    .await;
    node
}
/// Waits until PostgreSQL runs `select pg_sleep(60)`: from then on its backend reads nothing.
async fn sleeping(cluster: &Cluster) {
    timeout(Duration::from_secs(10), async {
        while blocking(|| {
            cluster.psql(
                "postgres",
                "select count(*) from pg_stat_activity where query = 'select pg_sleep(60)' and state = 'active'",
            )
        }) != "1"
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("PostgreSQL runs the statement");
}
/// What the agent and another tenant do while a write to the stalled tenant's PostgreSQL is
/// stuck: the agent's table change and requests are answered and the other tenant's traffic
/// runs, each within `PROMPT`. A stuck write that holds the gateway's table stops all of it.
async fn others_are_served(node: &mut Node, established: &mut Client) {
    node.send(ToGateway::Database {
        database: Database {
            database: UNRELATED.into(),
            route_revision: ROUTE_REVISION + 1,
            ..entry(1, &operation('a'), Mode::Sleeping, None)
        },
    });
    timeout(
        PROMPT,
        node.until(|table| {
            table
                .record(UNRELATED)
                .is_some_and(|record| record.route_revision == ROUTE_REVISION + 1)
        }),
    )
    .await
    .expect("the agent's table change waited behind the stuck write");
    node.send(ToGateway::Control {
        id: 9,
        action: ControlAction::Status,
        database: OTHER.into(),
        generation: 1,
    });
    let answer = timeout(
        PROMPT,
        node.receive(|message| matches!(message, FromGateway::Status { id: 9, .. })),
    )
    .await
    .expect("the agent's request waited behind the stuck write");
    assert!(
        matches!(
            answer,
            FromGateway::Status {
                status: SessionStatus::Running,
                connections: 1,
                ..
            }
        ),
        "{answer:?}"
    );
    assert_eq!(
        timeout(PROMPT, node.readyz())
            .await
            .expect("readiness waited behind the stuck write"),
        200
    );
    assert_eq!(
        timeout(PROMPT, established.value("select 'both ways'"))
            .await
            .expect("the other tenant's session waited behind the stuck write"),
        "both ways"
    );
    let mut fresh = timeout(
        PROMPT,
        node.upgrade(&route_to(OTHER, 20, 1, INSTANCE, ROUTE_REVISION)),
    )
    .await
    .expect("a new admission waited behind the stuck write")
    .unwrap();
    timeout(PROMPT, async {
        fresh.login_to(OTHER).await;
        assert_eq!(fresh.value("select 'admitted'").await, "admitted");
    })
    .await
    .expect("a new session of the other tenant waited behind the stuck write");
}

/// One tenant's PostgreSQL reads nothing (it runs `pg_sleep`) while the tenant sends more than
/// the socket holds: the gateway's write to it is stuck until its own bound. Nobody else on the
/// node waits for it, the agent's table changes included, and the stuck write ends by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_whose_postgresql_stops_reading_holds_up_no_one_else_on_the_node() {
    let Some(bin) = binaries() else { return };
    let cluster = blocking(|| database_cluster(&bin));
    blocking(|| cluster.psql("postgres", &format!("create database {OTHER} owner app")));
    let mut node = shared_node(&cluster).await;
    let mut other = node
        .upgrade(&route_to(OTHER, 1, 1, INSTANCE, ROUTE_REVISION))
        .await
        .unwrap();
    other.login_to(OTHER).await;

    let mut tenant = node.upgrade(&route(2, 1, INSTANCE)).await.unwrap();
    tenant.login().await;
    tenant.send(query("select pg_sleep(60)")).await;
    sleeping(&cluster).await;
    tenant
        .send(query(&format!("select '{}'", "x".repeat(STALLING_BYTES))))
        .await;
    // The gateway has read the message from the client and its write to PostgreSQL is stuck.
    tokio::time::sleep(Duration::from_millis(500)).await;

    others_are_served(&mut node, &mut other).await;
    // The stuck write is bounded: the tenant's session ends without an answer.
    assert_eq!(tenant.message().await, None);
    node.finish().await;
}

/// The same through HTTP SQL: a pipeline that starts with `pg_sleep` and carries more than the
/// socket holds behind it.
#[tokio::test(flavor = "multi_thread")]
async fn an_http_pipeline_whose_postgresql_stops_reading_holds_up_no_one_else_on_the_node() {
    let Some(bin) = binaries() else { return };
    let cluster = blocking(|| database_cluster(&bin));
    blocking(|| cluster.psql("postgres", &format!("create database {OTHER} owner app")));
    let mut node = shared_node(&cluster).await;
    let mut other = node
        .upgrade(&route_to(OTHER, 1, 1, INSTANCE, ROUTE_REVISION))
        .await
        .unwrap();
    other.login_to(OTHER).await;

    let (port, tenant) = (node.port, route(2, 1, INSTANCE));
    let stuck = tokio::spawn(async move {
        Node::sql_request(
            port,
            &tenant,
            json!({
                "queries":[
                    {"query":"select pg_sleep(60)","params":[]},
                    {"query":"select $1::text","params":["x".repeat(STALLING_BYTES)]},
                ],
                "transaction":{},
            }),
        )
        .await
    });
    sleeping(&cluster).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    others_are_served(&mut node, &mut other).await;
    // The stuck write is bounded: the request ends with an unknown outcome.
    let (status, answer) = stuck.await.unwrap();
    assert_eq!((status, answer["code"].as_str()), (400, Some("08007")));
    node.finish().await;
}

/// A write that finds no room in PostgreSQL's socket waits for it outside the table and asks the
/// table's fence again: a quiesce published meanwhile stops the message before a byte of it
/// crosses, and the message runs, whole, once the database runs again.
///
/// The tenant's PostgreSQL runs `pg_sleep` and reads nothing, and the tenant sends messages of
/// about 1 KiB, which a stream socket takes whole or not at all (on Linux), until one finds the
/// socket full. The gateway's relay answers no ping while it is in that write, which shows where
/// it stands (`Client::stuck_in_write`). PostgreSQL counts the messages it runs in a sequence.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_waits_for_room_is_fenced_again_before_a_byte_of_it_crosses() {
    let Some(bin) = binaries() else { return };
    let cluster = blocking(|| database_cluster(&bin));
    blocking(|| {
        tenant_sql(
            &cluster,
            "create sequence trail; grant usage on sequence trail to app",
        )
    });
    let counted = || {
        blocking(|| {
            tenant_sql(
                &cluster,
                "select case when is_called then last_value else 0 end from trail",
            )
        })
    };
    let node = Node::start().await;
    let running = entry(1, &operation('a'), Mode::Running, Some(unit(&cluster)));
    node.table(vec![running.clone()]).await;
    let mut tenant = node.upgrade(&route(1, 1, INSTANCE)).await.unwrap();
    tenant.login().await;
    tenant.send(query("select pg_sleep(60)")).await;
    sleeping(&cluster).await;
    let filler = query(&format!(
        "select nextval('trail') /* {} */",
        "x".repeat(1000)
    ));
    let (mut sent, began) = (0, tokio::time::Instant::now());
    loop {
        assert!(
            sent < 5000 && began.elapsed() < Duration::from_secs(60),
            "the socket to PostgreSQL never filled"
        );
        tenant.send(filler.clone()).await;
        sent += 1;
        if tenant.stuck_in_write().await {
            break;
        }
    }
    // The first `sent - 1` messages are in the socket. The last one found it full, wrote nothing
    // and waits for room.
    timeout(
        PROMPT,
        node.update(Database {
            mode: Mode::Quiesce,
            ..running.clone()
        }),
    )
    .await
    .expect("the quiesce waited behind the write that waits for room");
    // PostgreSQL reads again and runs what is in the socket; room opens up for the last message.
    blocking(|| {
        cluster.psql(
            "postgres",
            "select pg_cancel_backend(pid) from pg_stat_activity where query = 'select pg_sleep(60)'",
        )
    });
    timeout(Duration::from_secs(10), async {
        while counted().parse::<usize>().unwrap() < sent - 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("PostgreSQL runs the messages that are in the socket");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        counted(),
        (sent - 1).to_string(),
        "the message that waited for room crossed a published quiesce"
    );

    // The database runs again: the message is written whole, which PostgreSQL could not take
    // behind a part of it, and the session goes on.
    node.update(running).await;
    timeout(Duration::from_secs(10), async {
        while counted() != sent.to_string() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the held message runs once the database runs again");
    tenant.send(query("select 'whole'")).await;
    loop {
        let (tag, body) = tenant.message().await.expect("PostgreSQL answers");
        if tag == b'D' && body.ends_with(b"whole") {
            break;
        }
    }
    node.finish().await;
}

/// The `conn_stages` and `sql_stages` lines a child test process logged.
fn logged_stages(test: &str) -> Vec<Value> {
    // The gateway logs to stdout, so a child test process runs the connections.
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("PGCF_STAGES_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(&line[line.find('{')?..]).ok())
        .filter(|line: &Value| line["event"] == "conn_stages" || line["event"] == "sql_stages")
        .collect()
}
fn started(generation: u64, operation: &str) -> ToGateway {
    ToGateway::WakeResult {
        result: WakeResult {
            database: DATABASE.into(),
            operation: operation.into(),
            generation,
            outcome: Outcome::Started,
            reason: None,
            retry_after_seconds: None,
            steps_ms: [("start".to_string(), 80)].into(),
        },
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_connection_is_labelled_warm_or_cold() {
    let Some(bin) = binaries() else { return };
    if std::env::var_os("PGCF_STAGES_CHILD").is_none() {
        let lines = logged_stages("every_connection_is_labelled_warm_or_cold");
        let of = |event: &str, path: &str| {
            lines
                .iter()
                .filter(|line| line["event"] == event && line["wake_path"] == path)
                .collect::<Vec<_>>()
        };
        // A connection to a running database is warm, also one whose wake ticket arrives after
        // the wake.
        let warm = of("conn_stages", "warm");
        assert_eq!(warm.len(), 2, "{lines:?}");
        for line in &warm {
            assert!(line.get("held_outcome").is_none(), "{line}");
            assert!(line.get("wake_wait_ms").is_none(), "{line}");
        }
        // A connection that waited for its database's wake is cold, released or refused.
        let cold = of("conn_stages", "cold");
        assert_eq!(cold.len(), 2, "{lines:?}");
        let released = cold
            .iter()
            .find(|line| line["held_outcome"] == "released")
            .unwrap();
        assert!(released["wake_wait_ms"].is_u64(), "{released}");
        assert_eq!(released["agent_ms"], json!({"start":80}));
        assert!(released.get("wake_reason").is_none(), "{released}");
        let refused = cold
            .iter()
            .find(|line| line["held_outcome"] == "refused")
            .unwrap();
        assert_eq!(refused["wake_reason"], "no_headroom");
        assert!(refused["dial_ms"].is_null());
        // HTTP SQL the same way.
        assert_eq!(of("sql_stages", "warm").len(), 1, "{lines:?}");
        assert_eq!(of("sql_stages", "cold").len(), 1, "{lines:?}");
        // A connection or request refused before admission or hold is neither: the database was
        // not running, so `warm` would be false, and nothing waited for a wake. That includes a
        // ticket refused for want of a hold, which `cold` must not be set before.
        for event in ["conn_stages", "sql_stages"] {
            let mut outcomes = lines
                .iter()
                .filter(|line| line["event"] == event && line["wake_path"].is_null())
                .map(|line| line["outcome"].as_str().unwrap())
                .collect::<Vec<_>>();
            outcomes.sort_unstable();
            assert_eq!(
                outcomes,
                ["fenced", "route_stale", "wake_capacity"],
                "{event} {lines:?}"
            );
        }
        assert_eq!(lines.len(), 12, "{lines:?}");
        return;
    }
    let mut cluster = blocking(|| database_cluster(&bin));
    let mut node = Node::start().await;
    node.table(vec![entry(
        1,
        &operation('a'),
        Mode::Running,
        Some(unit(&cluster)),
    )])
    .await;
    let mut client = node.upgrade(&route(1, 1, INSTANCE)).await.unwrap();
    client.login().await;
    drop(client);
    assert_eq!(node.sql(&route(2, 1, INSTANCE), "select 1").await.0, 200);

    // A held wake the agent starts the unit for.
    blocking(|| cluster.stop());
    node.update(entry(1, &operation('a'), Mode::Sleeping, None))
        .await;
    let woken = operation('w');
    let mut held = node.upgrade(&ticket(3, 2, &woken)).await.unwrap();
    let mut bytes = startup();
    bytes.extend_from_slice(&frame(b'p', format!("{PASSWORD}\0").as_bytes()));
    held.send(bytes).await;
    node.receive(|message| matches!(message, FromGateway::Wake { .. }))
        .await;
    blocking(|| cluster.start(&[]));
    node.send(ToGateway::Database {
        database: entry(2, &woken, Mode::Running, Some(unit(&cluster))),
    });
    node.send(started(2, &woken));
    assert_eq!(held.message().await, Some((b'R', vec![0, 0, 0, 3])));
    held.until_ready().await;
    // A ticket of that wake after it.
    let mut later = node.upgrade(&ticket(4, 2, &woken)).await.unwrap();
    later.login().await;
    drop((held, later));

    // A held HTTP SQL request.
    blocking(|| cluster.stop());
    node.update(entry(2, &woken, Mode::Sleeping, None)).await;
    let again = operation('v');
    let (gateway, request) = (node.port, ticket(5, 3, &again));
    let answer = tokio::spawn(async move { Node::sql_on(gateway, &request, "select 1").await });
    node.receive(|message| matches!(message, FromGateway::Wake { .. }))
        .await;
    blocking(|| cluster.start(&[]));
    node.send(ToGateway::Database {
        database: entry(3, &again, Mode::Running, Some(unit(&cluster))),
    });
    node.send(started(3, &again));
    assert_eq!(answer.await.unwrap().0, 200);

    // A held wake the agent refuses.
    blocking(|| cluster.stop());
    node.update(entry(3, &again, Mode::Sleeping, None)).await;
    let refused = operation('r');
    let mut client = node.upgrade(&ticket(6, 4, &refused)).await.unwrap();
    client.send(startup()).await;
    node.receive(|message| matches!(message, FromGateway::Wake { .. }))
        .await;
    node.send(ToGateway::WakeResult {
        result: WakeResult {
            database: DATABASE.into(),
            operation: refused,
            generation: 4,
            outcome: Outcome::Refused,
            reason: Some("no_headroom".into()),
            retry_after_seconds: Some(5),
            steps_ms: Default::default(),
        },
    });
    assert_eq!(client.refused().await, "57P03");
    drop(client);

    // The database is sleeping: its admission route is refused, and a ticket of an earlier
    // generation is stale, on a connection and as a request.
    assert_eq!(node.upgrade(&route(7, 3, INSTANCE)).await.err(), Some(503));
    assert_eq!(
        node.upgrade(&ticket(8, 2, &operation('s'))).await.err(),
        Some(503)
    );
    assert_eq!(node.sql(&route(9, 3, INSTANCE), "select 1").await.0, 400);
    assert_eq!(
        node.sql(&ticket(10, 2, &operation('t')), "select 1")
            .await
            .0,
        400
    );

    // The database's holds are all taken: a ticket that would wait is refused before its hold,
    // as a connection and as a request.
    let full = operation('f');
    let holds = (100..100 + MAX_HELD_PER_DATABASE)
        .map(|id| {
            node.gateway
                .wakes
                .hold(
                    &claims(&node.gateway, id, 5, &full),
                    http::now(),
                    std::time::Instant::now(),
                )
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(node.upgrade(&ticket(11, 5, &full)).await.err(), Some(429));
    assert_eq!(node.sql(&ticket(12, 5, &full), "select 1").await.0, 400);
    drop(holds);
    // Every line is logged before the child ends.
    timeout(Duration::from_secs(10), async {
        while node
            .gateway
            .sessions
            .lock()
            .unwrap()
            .counts(DATABASE)
            .connections
            > 0
            || node.gateway.wakes.held(DATABASE) > 0
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The two connections that waited for a wake sent their marks to the agent, and no other
    // connection or request did: not the warm ones, not the HTTP requests, not the tickets
    // refused before their hold.
    while let Ok(Some(message)) = timeout(Duration::from_millis(500), node.messages.recv()).await {
        if let FromGateway::ConnStages(stages) = message {
            node.stages.push(stages);
        }
    }
    let mut forwarded = std::mem::take(&mut node.stages);
    forwarded.sort_by(|a, b| a.held_outcome.cmp(&b.held_outcome));
    let [refused, released] = forwarded.as_slice() else {
        panic!("{forwarded:?}");
    };
    assert_eq!(refused.database, DATABASE);
    assert_eq!(
        (refused.outcome.as_str(), refused.held_outcome.as_deref()),
        ("wake_refused", Some("refused"))
    );
    assert_eq!(refused.wake_reason.as_deref(), Some("no_headroom"));
    assert_eq!(refused.dial_ms, None);
    assert_eq!(released.held_outcome.as_deref(), Some("released"));
    assert_eq!(released.wake_reason, None);
    for mark in [
        released.upgrade_ms,
        released.startup_ms,
        released.dial_ms,
        released.first_backend_ms,
        released.wake_wait_ms,
        released.session_ms,
    ] {
        assert!(mark.is_some(), "{released:?}");
    }
    node.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn twenty_http_requests_on_a_role_with_a_connection_limit_of_three_all_succeed() {
    // PostgreSQL itself refuses the role's fourth session (53300, after the password): the
    // gateway waits for a session in use instead of failing, so every request is answered.
    let Some(bin) = binaries() else { return };
    let cluster = blocking(|| database_cluster(&bin));
    cluster.psql("postgres", "alter role app connection limit 3");
    let node = Node::start().await;
    node.table(vec![entry(
        1,
        &operation('a'),
        Mode::Running,
        Some(unit(&cluster)),
    )])
    .await;
    let port = node.port;
    let requests: Vec<_> = (0..20)
        .map(|id| {
            let route = route(10 + id, 1, INSTANCE);
            tokio::spawn(async move { Node::sql_on(port, &route, "select pg_sleep(0.1), 1").await })
        })
        .collect();
    for request in requests {
        let (status, answer) = request.await.unwrap();
        assert_eq!(status, 200, "{answer}");
    }
    node.finish().await;
}

/// The grant the API signs for the standby on another node.
fn replication_grant(node: &str, operation: &str, storage_generation: u64) -> String {
    let now = http::now() / 1000;
    token(
        wire("replicationGrantPrefix"),
        wire("replicationGrantSignatureDomain"),
        json!({"v":1,"db":DATABASE,"rg":REGION,"kid":"test","iat":now,"exp":now+600,"node":node,"gw":"https://gateway.example/pg","standby":"nod_bbbbbbbbbbbbbbbbbbbb","op":operation,"sg":storage_generation}),
    )
}
type Stream = WebSocketStream<MaybeTlsStream<TcpStream>>;
/// Opens the stream of a standby; the refusal's status when the gateway does not take it.
async fn replicate(port: u16, grant: &str) -> Result<Stream, u16> {
    let mut request = format!("ws://127.0.0.1:{port}{}", wire("replicationPath"))
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(wire("replicationGrantHeader"), grant.parse().unwrap());
    match connect_async(request).await {
        Ok((stream, _)) => Ok(stream),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            Err(response.status().as_u16())
        }
        Err(error) => panic!("{error}"),
    }
}
async fn say(stream: &mut Stream, kind: &[u8], body: &[u8]) {
    let length = (body.len() + 4) as u32;
    let message = [kind, &length.to_be_bytes(), body].concat();
    stream.send(Message::Binary(message.into())).await.unwrap();
}
async fn log_in(stream: &mut Stream, user: &str) {
    let fields = format!(
        "user\0{user}\0database\0replication\0replication\0true\0application_name\0{}\0\0",
        wire("replicationApplication")
    );
    say(
        stream,
        &[],
        &[&196_608u32.to_be_bytes(), fields.as_bytes()].concat(),
    )
    .await;
}
/// Reads until the stream ends or what it carried holds `wanted`; whether it did.
async fn carries(stream: &mut Stream, wanted: &[u8]) -> bool {
    let mut read = Vec::new();
    timeout(Duration::from_secs(20), async {
        while let Some(Ok(message)) = stream.next().await {
            if let Message::Binary(bytes) = message {
                read.extend(bytes);
            }
            if read.windows(wanted.len()).any(|part| part == wanted) {
                return true;
            }
        }
        false
    })
    .await
    .expect("the stream carries what was waited for, or ends")
}

/// Only the grant of the replica operation the agent's table names opens a stream, only for the
/// standby's role. A quiesce leaves the stream, which ends with the shutdown of PostgreSQL, and
/// an operation that is over ends it while PostgreSQL runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_standby_streams_from_the_primary_until_its_operation_or_postgres_ends() {
    let Some(bin) = binaries() else { return };
    let mut cluster = Cluster::init(
        &bin,
        "",
        "local replication pgcf_replica trust\nlocal all all trust\n",
    );
    cluster.start(&[]);
    cluster.psql("postgres", "create role pgcf_replica login replication");
    let node = Node::start().await;
    let replica = operation('r');
    let served = |mode, operation: &str| Database {
        replication: Some(agent::Replication {
            operation: operation.into(),
            storage_generation: 3,
        }),
        ..entry(1, &self::operation('a'), mode, Some(unit(&cluster)))
    };
    node.table(vec![entry(
        1,
        &operation('a'),
        Mode::Running,
        Some(unit(&cluster)),
    )])
    .await;
    let grant = replication_grant(NODE, &replica, 3);
    assert_eq!(replicate(node.port, &grant).await.err(), Some(503));
    node.table(vec![served(Mode::Running, &replica)]).await;
    node.until(|table| {
        table
            .record(DATABASE)
            .is_some_and(|record| record.replication.is_some())
    })
    .await;
    for (refused, status) in [
        (
            replication_grant("nod_cccccccccccccccccccc", &replica, 3),
            401,
        ),
        (replication_grant(NODE, &operation('s'), 3), 503),
        (replication_grant(NODE, &replica, 2), 503),
        (route(1, 1, INSTANCE), 401),
    ] {
        assert_eq!(replicate(node.port, &refused).await.err(), Some(status));
    }
    // The administrator's role would pass this cluster's rules, so the gateway refuses it.
    let mut other = replicate(node.port, &grant).await.unwrap();
    log_in(&mut other, "postgres").await;
    assert!(!carries(&mut other, b"Z\0\0\0\x05I").await);

    let mut stream = replicate(node.port, &grant).await.unwrap();
    log_in(&mut stream, wire("replicationRole")).await;
    assert!(carries(&mut stream, b"Z\0\0\0\x05I").await);
    say(&mut stream, b"Q", b"IDENTIFY_SYSTEM\0").await;
    assert!(carries(&mut stream, b"Z\0\0\0\x05I").await);
    // The next operation ends the stream of the last one, and PostgreSQL goes on.
    node.send(ToGateway::Database {
        database: served(Mode::Running, &operation('s')),
    });
    assert!(!carries(&mut stream, b"never").await);

    let grant = replication_grant(NODE, &operation('s'), 3);
    node.until(|table| {
        table
            .record(DATABASE)
            .is_some_and(|record| record.replication.as_ref().unwrap().operation == operation('s'))
    })
    .await;
    let mut stream = replicate(node.port, &grant).await.unwrap();
    log_in(&mut stream, wire("replicationRole")).await;
    assert!(carries(&mut stream, b"Z\0\0\0\x05I").await);
    node.send(ToGateway::Database {
        database: served(Mode::Quiesce, &operation('s')),
    });
    node.send(ToGateway::Database {
        database: entry(1, &operation('a'), Mode::Sleeping, None),
    });
    node.until(|table| table.mode(DATABASE) == Some(Mode::Sleeping))
        .await;
    say(&mut stream, b"Q", b"IDENTIFY_SYSTEM\0").await;
    assert!(carries(&mut stream, b"Z\0\0\0\x05I").await);
    cluster.stop();
    assert!(!carries(&mut stream, b"never").await);
}
