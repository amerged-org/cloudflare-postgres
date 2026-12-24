// SPDX-License-Identifier: Apache-2.0
use crate::{
    auth::{self, Login, Pipelined},
    budget::{BudgetedStream, Lease, MAX_FRAME_BYTES, MAX_PAYLOAD_BYTES, MemoryBudget, WireBudget},
    hold::{Held, Verdict, WakeQueue},
    http::{self, HttpHead},
    local::{self, LocalTable},
    sessions::{self, Action, Sessions, SharedSessions},
    telemetry::GatewayMeasurements,
};
use futures_util::{SinkExt, StreamExt};
use pgcf_native_protocol::{
    activity::PostgresActivity,
    agent::{ConnStages, Mode, Writer},
    constant,
    route::{Keyring, ReplayCache, Route, valid_websocket_key, verify},
    startup::{Event, StartupReader, error_response_with},
    wake::{self, Outcome, WakeClaims},
    wire,
};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UnixStream},
    sync::{Notify, OwnedSemaphorePermit, RwLock, Semaphore, mpsc, watch},
    task::JoinSet,
    time::{timeout, timeout_at},
};
use tokio_tungstenite::{
    WebSocketStream, accept_async_with_config,
    tungstenite::{
        Message,
        protocol::{CloseFrame, WebSocketConfig, frame::coding::CloseCode},
    },
};
use zeroize::Zeroizing;
type Failure = Box<dyn std::error::Error + Send + Sync>;
type WebSocket = WebSocketStream<BudgetedStream>;
pub const SESSION_MEMORY_BYTES: usize = 2 * MAX_FRAME_BYTES + 16 * 1024;
/// The time a connection has to send its StartupMessage and have its writer dialled.
pub const STARTUP_BOUND: Duration = Duration::from_secs(10);
/// The time a connection may stay unauthenticated after its first write to PostgreSQL. PostgreSQL
/// holds a backend slot while it waits for the login; a slow honest client needs two SCRAM round
/// trips well inside this bound.
pub const AUTHENTICATION_BOUND: Duration = Duration::from_secs(10);
/// How long a held wake connection waits for its release, counted from its upgrade.
pub const WAKE_BOUND: Duration = Duration::from_millis(wake::WAKE_BOUND_MS);
/// Maximum pipelined bytes buffered behind a StartupMessage while a cold-wake connection waits.
const MAX_HELD_PIPELINED_BYTES: usize = 64 * 1024;
/// The time one write of frontend bytes to PostgreSQL may take.
pub(crate) const WRITE_BOUND: Duration = Duration::from_secs(10);
/// What the size of the node sets: how many sessions the gateway serves in all, how many
/// connections it reads a request from at once, and how many PostgreSQL sessions HTTP SQL may hold
/// for one database and role. The node agent writes them from the node's memory and cores
/// (`gateway_environment`); without them the gateway runs with the values of [`Limits::default`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The sessions of all databases.
    pub total_sessions: usize,
    /// The connections whose request is being read at one time.
    pub handshakes: usize,
    /// The PostgreSQL sessions HTTP SQL holds for one database and role.
    pub sql_sessions_per_role: usize,
    /// The HTTP SQL requests of all databases that wait for a session, which follows from the
    /// others ([`waiter_cap`]).
    pub waiters: usize,
}
/// The descriptors of `pgcf-gateway.service` (`LimitNOFILE=`); the tests of the image hold the
/// two equal.
pub const GATEWAY_DESCRIPTORS: usize = 65_536;
/// The most requests that wait in the queues of all databases at once, so that what holds a
/// descriptor each stays below the unit's limit: two for a session (the client's and
/// PostgreSQL's), one for each connection whose request is being read and for each held wake,
/// and 512 for the listener, the agent's channel and what else the process has open.
pub fn waiter_cap(total_sessions: usize, handshakes: usize) -> usize {
    GATEWAY_DESCRIPTORS.saturating_sub(
        2 * total_sessions + handshakes + pgcf_native_protocol::wake::MAX_HELD_TOTAL + 512,
    )
}
impl Default for Limits {
    fn default() -> Self {
        let total_sessions = constant("DEFAULT_TOTAL_CONNECTION_LIMIT") as usize;
        Self {
            total_sessions,
            handshakes: HANDSHAKES,
            sql_sessions_per_role: crate::sql::SESSIONS_PER_ROLE,
            waiters: waiter_cap(total_sessions, HANDSHAKES),
        }
    }
}
/// The environment variable of each limit and the values it may take.
pub const TOTAL_SESSIONS_VARIABLE: &str = "PGCF_GATEWAY_TOTAL_SESSIONS";
pub const HANDSHAKES_VARIABLE: &str = "PGCF_GATEWAY_HANDSHAKES";
pub const SQL_SESSIONS_VARIABLE: &str = "PGCF_GATEWAY_SQL_SESSIONS_PER_ROLE";
/// Each session holds two descriptors (the client's and PostgreSQL's) of the 65,536 the unit may
/// open, and the rest are for the listener, the agent's socket, the requests being read, the
/// held wakes and the requests that wait ([`waiter_cap`] leaves at least 10,000 of them).
pub const MAX_TOTAL_SESSIONS: usize = 24_000;
pub const MAX_HANDSHAKES: usize = 4_096;
pub const MAX_SQL_SESSIONS_PER_ROLE: usize = 32;
impl Limits {
    /// The limits the environment names; a variable that is not set keeps its default. A variable
    /// that is no plain positive number within its bounds is refused by name (never by value).
    pub fn from_environment(
        variable: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, &'static str> {
        let read = |name: &'static str, default: usize, most: usize| match variable(name) {
            None => Ok(default),
            Some(value)
                if !value.is_empty()
                    && value.len() <= 9
                    && value.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|number| (1..=most).contains(number))
                    .ok_or(name)
            }
            Some(_) => Err(name),
        };
        let default = Self::default();
        let total_sessions = read(
            TOTAL_SESSIONS_VARIABLE,
            default.total_sessions,
            MAX_TOTAL_SESSIONS,
        )?;
        let handshakes = read(HANDSHAKES_VARIABLE, default.handshakes, MAX_HANDSHAKES)?;
        Ok(Self {
            total_sessions,
            handshakes,
            sql_sessions_per_role: read(
                SQL_SESSIONS_VARIABLE,
                default.sql_sessions_per_role,
                MAX_SQL_SESSIONS_PER_ROLE,
            )?,
            waiters: waiter_cap(total_sessions, handshakes),
        })
    }
}
pub struct Config {
    pub region: String,
    /// The node this gateway serves; its keyring verifies only the routes made for it.
    pub node: String,
    pub keyring: Keyring,
    /// The accounted buffer memory of the whole gateway, the reserve included.
    pub maximum_memory: usize,
    /// The most one database may hold.
    pub database_memory: usize,
    /// The part of `maximum_memory` only databases under `guaranteed_memory` can draw on.
    pub reserve_memory: usize,
    /// What every database may hold before it competes for the shared part.
    pub guaranteed_memory: usize,
    /// How long one HTTP SQL request's statements may run before the gateway cancels them.
    pub statement_bound: Duration,
    /// The caps that follow the node's size.
    pub limits: Limits,
}
pub(crate) struct Admission {
    pub(crate) replay: ReplayCache,
    counts: HashMap<String, usize>,
    total: usize,
    /// The sessions of each database that have not authenticated yet.
    unauthenticated: HashMap<String, usize>,
}
impl Default for Admission {
    fn default() -> Self {
        Self {
            replay: ReplayCache::new(50_000),
            counts: HashMap::new(),
            total: 0,
            unauthenticated: HashMap::new(),
        }
    }
}
/// The most sessions of one database that may be connected and not yet authenticated. Each one
/// holds one of PostgreSQL's connection slots before it proves a password, so the bound keeps
/// connections that never log in from taking every slot of the database.
pub(crate) const UNAUTHENTICATED_LIMIT: usize = 8;
/// One session of a database that has not authenticated yet, counted until it is dropped.
pub(crate) struct Unauthenticated {
    gateway: Arc<Gateway>,
    database: String,
}
impl Drop for Unauthenticated {
    fn drop(&mut self) {
        let mut admission = self.gateway.admission.lock().unwrap();
        let count = admission
            .unauthenticated
            .get_mut(&self.database)
            .expect("an unauthenticated session is counted");
        *count -= 1;
        if *count == 0 {
            admission.unauthenticated.remove(&self.database);
        }
    }
}
/// Why bytes were not written to a session's writer.
pub(crate) enum Blocked {
    /// The database admits no new work (it quiesces, sleeps or is retired, or the table is not
    /// current): nothing was written.
    Fenced,
    /// The session's writer is not the database's any more: nothing was written.
    TargetChanged,
    /// The write failed or timed out: its bytes may have reached PostgreSQL.
    Lost,
    /// The request's start deadline had passed when the first byte was to cross: nothing was
    /// written.
    Late,
}
pub struct Gateway {
    pub config: Arc<Config>,
    /// The node agent's table of the databases' writers.
    pub table: Arc<RwLock<LocalTable>>,
    pub sessions: SharedSessions,
    pub measurements: Arc<Mutex<GatewayMeasurements>>,
    /// When the drain ends, once it has begun ([`Gateway::drain`]): a session that is still
    /// busy then is cut.
    drain_until: OnceLock<Instant>,
    /// The held connections of sleeping databases and their wake tickets.
    pub wakes: Arc<WakeQueue>,
    /// The stage marks of those connections, on their way to the agent.
    pub stage_marks: local::StageQueue,
    /// The idle sessions of HTTP SQL.
    pub sql: crate::sql::Pool,
    pub(crate) admission: Mutex<Admission>,
    pub(crate) memory: Arc<MemoryBudget>,
}
impl Gateway {
    pub fn new(config: Arc<Config>) -> Arc<Self> {
        Arc::new(Self {
            memory: MemoryBudget::new(
                config.maximum_memory,
                config.database_memory,
                config.reserve_memory,
                config.guaranteed_memory,
            ),
            config,
            table: Arc::default(),
            sessions: Arc::new(Mutex::new(Sessions::default())),
            measurements: Arc::new(Mutex::new(GatewayMeasurements::new())),
            drain_until: OnceLock::new(),
            wakes: WakeQueue::new(),
            stage_marks: local::StageQueue::default(),
            sql: crate::sql::Pool::default(),
            admission: Mutex::new(Admission::default()),
        })
    }
    /// Counts one more session of `database` that has not authenticated, or refuses it when the
    /// database has [`UNAUTHENTICATED_LIMIT`] of them.
    pub(crate) fn begin_authentication(
        self: &Arc<Self>,
        database: &str,
    ) -> Result<Unauthenticated, &'static str> {
        let mut admission = self.admission.lock().unwrap();
        let count = admission
            .unauthenticated
            .entry(database.to_owned())
            .or_default();
        if *count >= UNAUTHENTICATED_LIMIT {
            return Err("too many unauthenticated sessions");
        }
        *count += 1;
        Ok(Unauthenticated {
            gateway: self.clone(),
            database: database.to_owned(),
        })
    }
    /// Reserves the session of an admitted route. `replay` is false only for a held wake
    /// connection, whose route was checked against the replay cache when it was held.
    pub(crate) fn reserve(
        self: &Arc<Self>,
        claims: &Route,
        wire: WireBudget,
        target: &Writer,
        replay: bool,
    ) -> Result<(SessionLease, watch::Receiver<Action>), u16> {
        let mut admission = self.admission.lock().unwrap();
        if admission.counts.get(&claims.db).copied().unwrap_or(0)
            >= constant("DEFAULT_DATABASE_CONNECTION_LIMIT") as usize
        {
            return Err(429);
        }
        if admission.total >= self.config.limits.total_sessions {
            return Err(503);
        }
        let id = format!("{}/{}", claims.db, claims.cid);
        if self.sessions.lock().unwrap().contains(&id) {
            return Err(403);
        }
        if replay {
            admission
                .replay
                .use_token(&claims.db, &claims.cid, claims.exp, http::now())
                .map_err(replay_status)?;
        }
        if !self.measurements.lock().unwrap().begin(&claims.db, &id) {
            return Err(503);
        }
        let actions =
            self.sessions
                .lock()
                .unwrap()
                .insert(id.clone(), claims.db.clone(), wire.clone());
        admission.total += 1;
        *admission.counts.entry(claims.db.clone()).or_default() += 1;
        Ok((
            SessionLease {
                gateway: self.clone(),
                database: claims.db.clone(),
                id,
                target: target.clone(),
                wire,
                unauthenticated: Mutex::new(None),
            },
            actions,
        ))
    }
    /// Begins the drain: from now on the gateway admits no new work, and a session that is still
    /// busy after `bound` is cut. Only the first call counts.
    pub fn drain(&self, bound: Duration) {
        let _ = self.drain_until.set(Instant::now() + bound);
    }
    pub fn draining(&self) -> bool {
        self.drain_until.get().is_some()
    }
    /// The end of the drain, once it has begun.
    pub(crate) fn drain_until(&self) -> Option<Instant> {
        self.drain_until.get().copied()
    }
    /// Waits until the agent's table has arrived, at most `bound`; whether it has.
    async fn table_arrived(&self, bound: Duration) -> bool {
        timeout(bound, async {
            loop {
                // The wait is registered before the table is read, so that a table that arrives
                // in between wakes it.
                let changed = self.changed().await;
                let notified = changed.notified();
                if self.table.read().await.synchronized() {
                    return;
                }
                notified.await;
            }
        })
        .await
        .is_ok()
    }
    /// Whether the gateway admits new work: the agent's table is current and it is not draining.
    pub(crate) async fn ready(&self) -> bool {
        self.table.read().await.synchronized() && !self.draining()
    }
    /// The writer a route the Edge signed is admitted on, or the `conn_stages` outcome it is
    /// refused with. The route names the revision it was signed under, and no other is admitted.
    pub(crate) async fn admit(&self, claims: &Route) -> Result<Writer, &'static str> {
        self.admit_route(claims, false).await
    }
    /// The route and the writer a wake ticket is admitted under once the table has released its
    /// wake on `writer` under `route_revision` (`wake_state`), or the outcome it is refused with.
    /// The HTTP request, the connection routed at once and the held connection admit their
    /// ticket here: the table is read again, and the page that carries Cloudflare's claim of the
    /// wake moves the route revision on, also between the release and this read, so a released
    /// wake is admitted under the revision of its release or a later one. The generation, the
    /// unit and the database's mode are checked as for any route. This is a convention and not a
    /// type: `admit` takes any `Route`, whose fields are public, so the tests of each path pin it
    /// (`tests/transport.rs`, `tests/sql.rs`: the claim lands between the two reads).
    pub(crate) async fn admit_wake(
        &self,
        ticket: &WakeClaims,
        writer: &str,
        route_revision: u64,
    ) -> Result<(Route, Writer), &'static str> {
        let claims = Route::released(ticket, writer, route_revision);
        let target = self.admit_route(&claims, true).await?;
        Ok((claims, target))
    }
    /// `released` is true only for a released wake's route (`admit_wake`), which names the
    /// revision of its release and is admitted under that revision or a later one.
    async fn admit_route(&self, claims: &Route, released: bool) -> Result<Writer, &'static str> {
        let table = self.table.read().await;
        if self.draining() {
            return Err("gateway_draining");
        }
        if !table.synchronized() {
            return Err("fenced");
        }
        let Some(record) = table.record(&claims.db) else {
            return Err("target_unavailable");
        };
        let (Mode::Running, Some(unit)) = (record.mode, &record.writer) else {
            return Err("fenced");
        };
        let revision = if released {
            claims.route_revision <= record.route_revision
        } else {
            claims.route_revision == record.route_revision
        };
        if claims.generation != record.generation || !revision || claims.instance != unit.instance {
            return Err("route_stale");
        }
        Ok(unit.clone())
    }
    /// What signals a change of the table, which a held wake waits on.
    pub(crate) async fn changed(&self) -> Arc<Notify> {
        self.table.read().await.changed.clone()
    }
    /// Whether `writer` is still the database's writer.
    pub(crate) async fn permits(&self, database: &str, writer: &Writer) -> bool {
        self.table.read().await.permits(database, writer)
    }
    /// Writes `bytes` to a session's writer while the database admits new work and `writer` is its
    /// writer. Any other change of the database's entry, such as a later route revision, leaves
    /// the session's admission as it was. See [`Gateway::write_fenced`] for how the table is held.
    ///
    /// Precondition, kept by each caller and not by the types: the session `id` is marked busy
    /// before the call (`Sessions::update`), because the table is not held while the bytes wait
    /// for room in PostgreSQL's socket, and a message whose first bytes crossed is finished after
    /// a published change: the busy session is what the agent's quiesce waits for. Call sites:
    /// the first write of `run_session`, and `sql::write_guarded` (the StartupMessage, the
    /// pipeline and the cleanup of a session).
    ///
    /// `deadline` is the start deadline of an HTTP request: it is asked together with the table,
    /// under the table's guard and before the first byte crosses, so a start that is late is
    /// [`Blocked::Late`] and nothing is written. A start can still be late by the time the
    /// request took from the Edge to the gateway, which no deadline here counts (the start is at
    /// most the deadline plus that transit).
    pub(crate) async fn write_admitted(
        &self,
        id: &str,
        database: &str,
        writer: &Writer,
        postgres: &mut UnixStream,
        bytes: &[u8],
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(), Blocked> {
        let (written, until) = self
            .begin_admitted(id, database, writer, postgres, bytes, deadline)
            .await?;
        match timeout_at(until, postgres.write_all(&bytes[written..])).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(Blocked::Lost),
        }
    }
    /// [`Gateway::write_admitted`] up to the first bytes, for a caller that reads while it writes:
    /// how many crossed, and the instant the caller must have written the rest by.
    pub(crate) async fn begin_admitted(
        &self,
        id: &str,
        database: &str,
        writer: &Writer,
        postgres: &UnixStream,
        bytes: &[u8],
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(usize, tokio::time::Instant), Blocked> {
        self.begin_fenced(id, postgres, bytes, |table| {
            if !table.admits(database) {
                return Err(Blocked::Fenced);
            }
            if !table.permits(database, writer) {
                return Err(Blocked::TargetChanged);
            }
            if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                return Err(Blocked::Late);
            }
            Ok(true)
        })
        .await?
        // This fence holds no bytes back: it lets them through or refuses them.
        .ok_or(Blocked::Fenced)
    }
    /// Writes `bytes` of a running session while its database runs on `writer`; false, with
    /// nothing written, while the database is quiescing or retired. Without the channel the
    /// last table stands: only the agent stops a database, and it does so over the channel or by
    /// stopping the unit, which ends the session. See [`Gateway::write_fenced`] for how the table
    /// is held.
    ///
    /// Precondition, kept by each caller and not by the types: the session `id` is marked busy
    /// before the call, as for [`Gateway::write_admitted`]. Call site: `forward_if_running`, for
    /// the relay's client messages and the bytes it held.
    pub(crate) async fn write_running(
        &self,
        id: &str,
        database: &str,
        writer: &Writer,
        postgres: &mut UnixStream,
        bytes: &[u8],
    ) -> Result<bool, Blocked> {
        self.write_fenced(id, postgres, bytes, |table| {
            if !table.permits(database, writer) {
                return Err(Blocked::TargetChanged);
            }
            Ok(table.mode(database) == Some(Mode::Running))
        })
        .await
    }
    /// Writes `bytes` to PostgreSQL while `fence`, asked of the table, lets them through: `Ok(true)`
    /// writes, `Ok(false)` holds them (nothing written, and the answer is false), an error refuses
    /// them.
    ///
    /// The table is node-global, and a PostgreSQL that stops reading its socket is the tenant's to
    /// make, so the table is never held while waiting for room in the socket: the fence is asked
    /// under the table's read guard and the guard is dropped again around one non-blocking write.
    /// A write that finds no room waits for it outside the table and asks the fence again, so
    /// bytes never begin to cross a change the table has published. Once the first of the bytes is
    /// in the socket the rest follow outside the table, so a message is never split: its session
    /// is busy for as long (the caller marks it busy before it writes), which is what the agent's
    /// quiescence waits for. All of it is bounded by one [`WRITE_BOUND`]; a write that is not done
    /// by then is [`Blocked::Lost`].
    async fn write_fenced(
        &self,
        id: &str,
        postgres: &mut UnixStream,
        bytes: &[u8],
        fence: impl Fn(&LocalTable) -> Result<bool, Blocked>,
    ) -> Result<bool, Blocked> {
        let Some((written, deadline)) = self.begin_fenced(id, postgres, bytes, fence).await? else {
            return Ok(false);
        };
        match timeout_at(deadline, postgres.write_all(&bytes[written..])).await {
            Ok(Ok(())) => Ok(true),
            _ => Err(Blocked::Lost),
        }
    }
    /// The first write of [`Gateway::write_fenced`]: the bytes that crossed under the fence and the
    /// bound of the whole write; `None` while the fence holds them.
    async fn begin_fenced(
        &self,
        id: &str,
        postgres: &UnixStream,
        bytes: &[u8],
        fence: impl Fn(&LocalTable) -> Result<bool, Blocked>,
    ) -> Result<Option<(usize, tokio::time::Instant)>, Blocked> {
        debug_assert!(
            self.sessions.lock().unwrap().marked_busy(id),
            "session {id} writes to PostgreSQL without being marked busy"
        );
        let deadline = tokio::time::Instant::now() + WRITE_BOUND;
        loop {
            let written = {
                let table = self.table.read().await;
                if !fence(&table)? {
                    return Ok(None);
                }
                postgres.try_write(bytes)
            };
            match written {
                Ok(written) => return Ok(Some((written, deadline))),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if !matches!(timeout_at(deadline, postgres.writable()).await, Ok(Ok(()))) {
                        return Err(Blocked::Lost);
                    }
                }
                Err(_) => return Err(Blocked::Lost),
            }
        }
    }
    /// What a session of the database does now, given what it was last asked: run, hold its
    /// bytes while the database quiesces, or close.
    async fn mode(&self, database: &str, requested: Action) -> Action {
        match self
            .table
            .read()
            .await
            .mode(database)
            .unwrap_or(Mode::Running)
        {
            Mode::Retired | Mode::Sleeping => Action::Retire,
            Mode::Quiesce => {
                if matches!(requested, Action::CloseIdle | Action::CloseAuthentication) {
                    requested
                } else {
                    Action::Quiesce
                }
            }
            Mode::Running => Action::Running,
        }
    }
    /// Whether a dial of `writer` for the database may begin: it is the database's writer and,
    /// with `admitted`, the database admits new work; or the outcome that stops it.
    pub(crate) async fn dialable(
        &self,
        database: &str,
        writer: &Writer,
        admitted: bool,
    ) -> Result<(), &'static str> {
        let table = self.table.read().await;
        if admitted && !table.admits(database) {
            return Err("fenced");
        }
        if !table.permits(database, writer) {
            return Err("target_changed");
        }
        Ok(())
    }
}
pub(crate) struct SessionLease {
    gateway: Arc<Gateway>,
    database: String,
    pub(crate) id: String,
    pub(crate) target: Writer,
    wire: WireBudget,
    /// Counted while the session has not authenticated; released by `authenticated`.
    unauthenticated: Mutex<Option<Unauthenticated>>,
}
impl SessionLease {
    /// Holds the count of an unauthenticated session until it authenticates.
    pub(crate) fn hold_unauthenticated(&self, counted: Unauthenticated) {
        *self.unauthenticated.lock().unwrap() = Some(counted);
    }
    /// Releases the count: the session has authenticated, or it was dropped.
    pub(crate) fn authenticated(&self) {
        let released = self.unauthenticated.lock().unwrap().take();
        drop(released);
    }
}
impl Drop for SessionLease {
    fn drop(&mut self) {
        self.gateway.sessions.lock().unwrap().remove(&self.id);
        self.gateway.measurements.lock().unwrap().close(&self.id);
        let mut admission = self.gateway.admission.lock().unwrap();
        admission.total -= 1;
        let count = admission.counts.get_mut(&self.database).unwrap();
        *count -= 1;
        if *count == 0 {
            admission.counts.remove(&self.database);
        }
    }
}
fn replay_status(reason: &str) -> u16 {
    if reason == "replayed" { 403 } else { 429 }
}
/// Monotonic stage marks of one routed connection, logged once as `conn_stages` when it is
/// dropped. A connection held for a wake also sends them to the agent (`forward`). The outcome is
/// a fixed class; roles, addresses, tokens and payloads are never logged.
struct Stages {
    database: String,
    outcome: &'static str,
    /// `warm` for a connection admitted on a running unit when it arrived, `cold` for one held
    /// for its database's wake (plan 5.7); none for one refused before either.
    wake_path: Option<&'static str>,
    /// How a held wake connection's wait ended; none for any other connection.
    held_outcome: Option<&'static str>,
    /// From the upgrade of a held wake connection to its release.
    wake_wait: Option<Duration>,
    /// The agent's result for the wake, as it arrives, read when the line is logged.
    verdict: Option<Verdict>,
    /// Where a connection held for a wake sends its marks to the agent when it ends; none for any
    /// other connection.
    forward: Option<mpsc::Sender<ConnStages>>,
    received: Instant,
    accepted: Option<Instant>,
    startup: Option<Instant>,
    dial: Option<Duration>,
    written: Option<Instant>,
    first_backend: Option<Instant>,
}
impl Stages {
    fn new(database: &str, received: Instant) -> Self {
        Self {
            database: database.into(),
            // Kept only when the task is cancelled before it records an end.
            outcome: "aborted",
            wake_path: None,
            held_outcome: None,
            wake_wait: None,
            verdict: None,
            forward: None,
            received,
            accepted: None,
            startup: None,
            dial: None,
            written: None,
            first_backend: None,
        }
    }
    /// The marks of the connection as they stand, in milliseconds; a mark it did not reach is
    /// absent.
    fn marks(&self) -> ConnStages {
        let ms = |duration: Duration| duration.as_millis() as u64;
        let between = |from: Option<Instant>, to: Option<Instant>| {
            from.zip(to).map(|(from, to)| ms(to.duration_since(from)))
        };
        ConnStages {
            database: self.database.clone(),
            outcome: self.outcome.into(),
            held_outcome: self.held_outcome.map(Into::into),
            wake_reason: self
                .verdict
                .as_ref()
                .and_then(Verdict::get)
                .and_then(|result| result.reason),
            upgrade_ms: between(Some(self.received), self.accepted),
            startup_ms: between(self.accepted, self.startup),
            dial_ms: self.dial.map(ms),
            first_backend_ms: between(self.written, self.first_backend),
            wake_wait_ms: self.wake_wait.map(ms),
            session_ms: Some(ms(self.received.elapsed())),
        }
    }
}
impl Drop for Stages {
    fn drop(&mut self) {
        let marks = self.marks();
        let mut observation = serde_json::json!({"event":"conn_stages","database":self.database,"outcome":self.outcome,"upgrade_ms":marks.upgrade_ms,"startup_ms":marks.startup_ms,"dial_ms":marks.dial_ms,"first_backend_ms":marks.first_backend_ms,"wake_path":self.wake_path,"session_ms":marks.session_ms});
        if let Some(held) = self.held_outcome {
            observation["held_outcome"] = held.into();
            if let Some(wait) = marks.wake_wait_ms {
                observation["wake_wait_ms"] = wait.into();
            }
            if let Some(reason) = &marks.wake_reason {
                observation["wake_reason"] = reason.as_str().into();
            }
            if let Some(result) = self.verdict.as_ref().and_then(Verdict::get)
                && !result.steps_ms.is_empty()
            {
                observation["agent_ms"] = serde_json::json!(result.steps_ms);
            }
        }
        println!("{observation}");
        // Never waits: a full queue loses the marks.
        if let Some(forward) = &self.forward {
            let _ = forward.try_send(marks);
        }
    }
}
/// A well-formed WebSocket upgrade; the caller has matched the path.
pub(crate) fn upgrade(head: &HttpHead) -> bool {
    head.method == "GET"
        && head
            .one("upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        && head.one("connection").is_some_and(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        })
        && head.one("sec-websocket-version") == Some("13")
        && !head.has("sec-websocket-protocol")
        && head
            .one("sec-websocket-key")
            .is_some_and(valid_websocket_key)
        && head.count("x-pgcf-route") <= 1
}
/// How long a session that is still busy when the gateway drains is given: what a transaction in
/// flight may take to end, and so the longest a new connection waits for the gateway that
/// replaces this one. It stays well under the integrators' retry rule (1, 2, 4 and 8 s).
pub const DRAIN_BOUND: Duration = Duration::from_secs(10);
/// How long a new gateway waits for the agent's table before it accepts. The agent sends it as
/// soon as the gateway connects, so the wait is as long as the connect takes; the bound is for a
/// gateway that starts while the agent does not serve its channel (a boot), which then answers
/// `fenced` as it does whenever it has no table, instead of leaving connections without an answer.
pub const FIRST_TABLE_BOUND: Duration = Duration::from_secs(5);
/// The time the sessions have to close after the drain's bound.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
/// The connections whose request is being read at one time.
pub const HANDSHAKES: usize = 128;
/// How long the accept loop waits after an error that goes away by itself.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
/// An `accept` error that is no reason to stop serving: no descriptors left (`EMFILE` for the
/// process, `ENFILE` for the system) or a connection aborted before it was accepted.
fn transient_accept_error(error: &std::io::Error) -> bool {
    // 23 and 24 are the same on Linux and on macOS.
    error.kind() == std::io::ErrorKind::ConnectionAborted
        || matches!(error.raw_os_error(), Some(23 | 24))
}
/// Serves the connections of `listener` until `shutdown` completes, then drains: the gateway
/// stops accepting and admitting new work (`Gateway::drain`), the sessions are told, and the
/// function returns when the last of them has ended or `bound` and the grace after it are over.
/// The listening socket stays open until the function returns, so that a connection that arrives
/// meanwhile waits in its queue instead of being refused. It is also not accepted before the
/// agent's table has arrived (for `first_table` at most): without the table every route is
/// refused as `fenced`, and the connections that waited through a swap are the ones the new
/// gateway must serve.
pub async fn serve(
    listener: TcpListener,
    gateway: Arc<Gateway>,
    stop: watch::Sender<bool>,
    shutdown: impl Future<Output = ()>,
    bound: Duration,
    first_table: Duration,
) -> std::io::Result<()> {
    let pending = Arc::new(Semaphore::new(gateway.config.limits.handshakes));
    let mut sessions = JoinSet::new();
    // Expired salted passwords leave the cache without anyone asking for them.
    let sweeper = tokio::spawn(async {
        loop {
            tokio::time::sleep(auth::CACHE_SWEEP).await;
            auth::SALTED.sweep(Instant::now());
        }
    });
    tokio::pin!(shutdown);
    let stopped = tokio::select! {
        _ = &mut shutdown => true,
        _ = gateway.table_arrived(first_table) => false,
    };
    let accepting = if stopped {
        Ok(())
    } else {
        loop {
            // A slot first, then the connection: when every slot is taken, a connection waits in the
            // socket's queue and is served in its turn, instead of being accepted and reset. The
            // burst that meets a new gateway after a swap is the connections that waited for it.
            let permit = tokio::select! {
                _ = &mut shutdown => break Ok(()),
                Some(_) = sessions.join_next() => continue,
                permit = pending.clone().acquire_owned() => permit.expect("the semaphore is never closed"),
            };
            tokio::select! {
                _ = &mut shutdown => break Ok(()),
                Some(_) = sessions.join_next() => {},
                accepted = listener.accept() => match accepted {
                    Ok((socket, _)) => {
                        let (gateway, receiver) = (gateway.clone(), stop.subscribe());
                        sessions.spawn(async move {
                            let _ = serve_socket(socket, gateway, receiver, permit).await;
                        });
                    }
                    // The process or the system is out of descriptors, or a client left before
                    // it was accepted: the gateway goes on, after a pause that lets sessions end.
                    Err(error) if transient_accept_error(&error) => {
                        tokio::time::sleep(ACCEPT_PAUSE).await;
                    }
                    Err(error) => break Err(error),
                },
            }
        }
    };
    sweeper.abort();
    gateway.drain(bound);
    let _ = stop.send(true);
    let _ = timeout(bound + DRAIN_GRACE, async {
        while sessions.join_next().await.is_some() {}
    })
    .await;
    sessions.abort_all();
    accepting
}
pub async fn serve_socket(
    mut socket: TcpStream,
    gateway: Arc<Gateway>,
    mut stop: watch::Receiver<bool>,
    handshake_permit: OwnedSemaphorePermit,
) -> Result<(), Failure> {
    let received = Instant::now();
    // The gateway answers a client in several small writes: the answer to SSLRequest, a pong, the
    // pieces of a result. A write that waits for the acknowledgement of the one before it meets
    // the peer's delayed acknowledgement, a stall of about 40 ms.
    let _ = socket.set_nodelay(true);
    let head = match timeout(Duration::from_secs(10), http::read_head(&mut socket)).await {
        Ok(Ok(head)) => head,
        _ => return http::reply_text(&mut socket, 400, "Bad Request\n").await,
    };
    let path = head.path.split('?').next().unwrap_or("");
    if head.method == "GET" && (path == "/healthz" || path == "/readyz") {
        let ready = gateway.ready().await;
        return http::reply_text(
            &mut socket,
            if path == "/readyz" && !ready {
                503
            } else {
                200
            },
            if gateway.draining() {
                "draining\n"
            } else if path == "/healthz" || ready {
                "ok\n"
            } else {
                "unsynchronized\n"
            },
        )
        .await;
    }
    if path == crate::sql::PATH {
        return crate::sql::serve(socket, head, gateway, stop, handshake_permit, received).await;
    }
    if path == wire("replicationPath") {
        return crate::replication::serve(socket, head, gateway, stop, handshake_permit).await;
    }
    if path != "/pg" || !upgrade(&head) {
        return http::reply(
            &mut socket,
            if path == "/pg" { 400 } else { 404 },
            serde_json::json!({"error":"websocket_upgrade_required"}),
        )
        .await;
    }
    let route = head.one("x-pgcf-route");
    // Declared before the lease and both streams, so it is dropped and logged after them.
    let (admitted, mut stages) = if route
        .is_some_and(|route| route.starts_with(&format!("{}.", wake::ROUTE_PREFIX)))
    {
        let ticket = match wake::verify_wake(
            route,
            &gateway.config.keyring.keys,
            &gateway.config.region,
            http::now(),
        ) {
            Ok(ticket) => ticket,
            Err(reason) => return route_denied(&mut socket, reason).await,
        };
        let mut stages = Stages::new(&ticket.db, received);
        match wake_state(&gateway, &ticket).await {
            // Released at its generation already: routed at once, as a running database is.
            WakeState::Released {
                writer,
                route_revision,
            } => (
                gateway.admit_wake(&ticket, &writer, route_revision).await,
                stages,
            ),
            WakeState::Stale => {
                stages.outcome = "route_stale";
                return http::reply(&mut socket, 503, serde_json::json!({"error":"route_stale"}))
                    .await;
            }
            WakeState::Waiting => {
                return serve_held(
                    socket,
                    head,
                    gateway,
                    stop,
                    handshake_permit,
                    ticket,
                    stages,
                )
                .await;
            }
        }
    } else {
        let claims = match verify(
            route,
            &gateway.config.keyring.keys,
            &gateway.config.region,
            &gateway.config.node,
            http::now(),
        ) {
            Ok(claims) => Route::from(&claims),
            Err(reason) => return route_denied(&mut socket, reason).await,
        };
        let stages = Stages::new(&claims.db, received);
        (
            gateway.admit(&claims).await.map(|target| (claims, target)),
            stages,
        )
    };
    let (claims, target) = match admitted {
        Ok(admitted) => admitted,
        Err(refused) => {
            stages.outcome = refused;
            return http::reply(&mut socket, 503, serde_json::json!({ "error": refused })).await;
        }
    };
    stages.wake_path = Some("warm");
    let Some(base) = session_memory(&gateway, &claims.db) else {
        stages.outcome = "memory_capacity";
        return memory_refused(&mut socket, &gateway, &claims.db).await;
    };
    let wire = WireBudget::new(gateway.memory.lease(&claims.db));
    let unauthenticated = match gateway.begin_authentication(&claims.db) {
        Ok(counted) => counted,
        Err(_) => {
            stages.outcome = "admission_denied";
            return http::reply(
                &mut socket,
                429,
                serde_json::json!({"error":"admission_denied"}),
            )
            .await;
        }
    };
    let (session, mut actions) = match gateway.reserve(&claims, wire.clone(), &target, true) {
        Ok(value) => value,
        Err(status) => {
            stages.outcome = "admission_denied";
            return http::reply(
                &mut socket,
                status,
                serde_json::json!({"error":"admission_denied"}),
            )
            .await;
        }
    };
    session.hold_unauthenticated(unauthenticated);
    // The route names the database, the user and the unit, so nothing the StartupMessage says
    // changes where PostgreSQL is dialled: the dial overlaps the client's own round trips to it
    // (the upgrade, the answer to SSLRequest, the StartupMessage). Not a byte is sent before the
    // StartupMessage has been checked against the route and the table.
    let mut early = early_dial(&gateway, &claims, &target).await;
    let stream = BudgetedStream::new(socket, head.prefix, head.end, wire.clone(), base);
    let accepted = timeout(
        Duration::from_secs(10),
        accept_async_with_config(stream, Some(websocket_config())),
    )
    .await;
    if !matches!(accepted, Ok(Ok(_))) {
        stages.outcome = "upgrade_failed";
    }
    let mut websocket = accepted??;
    stages.accepted = Some(Instant::now());
    drop(handshake_permit);
    let result = tokio::select! {
        result=timeout(STARTUP_BOUND,startup(&mut websocket,&claims,&session,&mut stages,&mut early))=>result.unwrap_or_else(|_|{stages.outcome="startup_timeout";Err("startup timeout".into())}),
        _=stop.changed()=>{stages.outcome="gateway_draining";Err("gateway draining".into())},
        _=interrupted(&mut actions)=>{stages.outcome="fenced";Err("startup fenced".into())},
    };
    let (postgres, started) = match result {
        Ok(value) => value,
        Err(_) => {
            let _ = send_error(&mut websocket, "08006", "database connection failed").await;
            return Ok(());
        }
    };
    let admitted = Admitted {
        claims: &claims,
        session: &session,
    };
    run_session(
        &mut websocket,
        postgres,
        started,
        admitted,
        &mut actions,
        &mut stop,
        &mut stages,
    )
    .await
}
async fn route_denied(socket: &mut TcpStream, reason: &str) -> Result<(), Failure> {
    http::reply(
        socket,
        if reason == "wrong_region" { 403 } else { 401 },
        serde_json::json!({"error":"route_denied"}),
    )
    .await
}
pub(crate) fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(4096)
        .write_buffer_size(4096)
        .max_write_buffer_size(MAX_FRAME_BYTES * 2)
        .max_frame_size(Some(MAX_PAYLOAD_BYTES))
        .max_message_size(Some(MAX_PAYLOAD_BYTES))
}
/// The memory one session holds before its first frame, or none within the gateway's bounds.
pub(crate) fn session_memory(gateway: &Arc<Gateway>, database: &str) -> Option<Lease> {
    let mut base = gateway.memory.lease(database);
    base.grow(SESSION_MEMORY_BYTES).then_some(base)
}
async fn memory_refused(
    socket: &mut TcpStream,
    gateway: &Gateway,
    database: &str,
) -> Result<(), Failure> {
    http::reply(
        socket,
        if gateway.memory.database_used(database) + SESSION_MEMORY_BYTES
            > gateway.config.database_memory
        {
            429
        } else {
            503
        },
        serde_json::json!({"error":"memory_capacity"}),
    )
    .await
}
/// What the agent's table shows of a wake ticket.
pub(crate) enum WakeState {
    /// Running at the ticket's generation and operation on the unit the agent released, named by
    /// its invocation ID. Its route revision is the ticket's or a later one: Cloudflare's own
    /// claim of the wake moves the revision on.
    Released {
        writer: String,
        route_revision: u64,
    },
    Waiting,
    /// The table moved past the ticket: another generation or operation, an earlier route
    /// revision, or retirement.
    Stale,
}
pub(crate) async fn wake_state(gateway: &Gateway, ticket: &WakeClaims) -> WakeState {
    let table = gateway.table.read().await;
    let Some(record) = table.record(&ticket.db) else {
        return WakeState::Waiting;
    };
    if record.mode == Mode::Retired
        || record.generation > ticket.generation
        || (record.generation == ticket.generation
            && (record.operation != ticket.op || record.route_revision < ticket.route_revision))
    {
        return WakeState::Stale;
    }
    match (&record.mode, &record.writer) {
        (Mode::Running, Some(unit))
            if table.synchronized() && record.generation == ticket.generation =>
        {
            WakeState::Released {
                writer: unit.instance.clone(),
                route_revision: record.route_revision,
            }
        }
        _ => WakeState::Waiting,
    }
}
/// Where a held wake connection stands: released to a writer, ended, or (none) still waiting.
async fn held_state(
    gateway: &Gateway,
    ticket: &WakeClaims,
    held: &Held,
    stop: &watch::Receiver<bool>,
) -> Option<Result<(String, u64), HeldEnd>> {
    if gateway.draining() || *stop.borrow() {
        return Some(Err(HeldEnd::Draining));
    }
    if let Some(result) = held
        .verdict()
        .filter(|result| result.outcome == Outcome::Refused)
    {
        let (detail, hint) = result.refusal_fields();
        return Some(Err(HeldEnd::Refused { detail, hint }));
    }
    match wake_state(gateway, ticket).await {
        WakeState::Released {
            writer,
            route_revision,
        } => Some(Ok((writer, route_revision))),
        WakeState::Stale => Some(Err(HeldEnd::Stale)),
        WakeState::Waiting => None,
    }
}
/// How a held wake connection ended without its release.
enum HeldEnd {
    /// The agent refused the wake; its 57P03 carries the contract's detail and hint.
    Refused {
        detail: Option<&'static str>,
        hint: Option<String>,
    },
    Bound,
    Stale,
    Draining,
    ClientClosed,
}
/// Answers a held connection that is not released with its FATAL ErrorResponse.
async fn end_held(websocket: &mut WebSocket, stages: &mut Stages, end: HeldEnd) {
    let (held, outcome, state, message, detail, hint) = match end {
        HeldEnd::Refused { detail, hint } => (
            "refused",
            "wake_refused",
            "57P03",
            "database is not accepting connections",
            detail,
            hint,
        ),
        HeldEnd::Bound => (
            "bound",
            "wake_timeout",
            "57P03",
            "database did not wake in time",
            None,
            None,
        ),
        HeldEnd::Stale => (
            "stale",
            "route_stale",
            "57P03",
            "database is not accepting connections",
            None,
            None,
        ),
        HeldEnd::Draining => (
            "draining",
            "gateway_draining",
            "08006",
            "gateway restarting",
            None,
            None,
        ),
        HeldEnd::ClientClosed => {
            stages.held_outcome = Some("client_closed");
            stages.outcome = "client_closed";
            return;
        }
    };
    stages.held_outcome = Some(held);
    stages.outcome = outcome;
    let _ = send_error_with(websocket, state, message, detail, hint.as_deref()).await;
}
/// A wake ticket (route v5) of a database the agent's table has not released: the connection is
/// upgraded at once, its StartupMessage is read and held, and its wake is queued for the agent. It
/// is released by the table entry that shows the woken unit and then routed as an admitted route;
/// until then not a byte reaches PostgreSQL and nothing is dialled.
async fn serve_held(
    mut socket: TcpStream,
    head: HttpHead,
    gateway: Arc<Gateway>,
    mut stop: watch::Receiver<bool>,
    handshake_permit: OwnedSemaphorePermit,
    ticket: WakeClaims,
    mut stages: Stages,
) -> Result<(), Failure> {
    let database = ticket.db.clone();
    if gateway.draining() {
        stages.outcome = "gateway_draining";
        return http::reply(
            &mut socket,
            503,
            serde_json::json!({"error":"gateway_draining"}),
        )
        .await;
    }
    let Some(base) = session_memory(&gateway, &database) else {
        stages.outcome = "memory_capacity";
        return memory_refused(&mut socket, &gateway, &database).await;
    };
    // The replay of the route the connection is admitted under is checked now, once.
    let replay = gateway.admission.lock().unwrap().replay.use_token(
        &ticket.db,
        &ticket.cid,
        ticket.exp,
        http::now(),
    );
    if let Err(reason) = replay {
        stages.outcome = "admission_denied";
        return http::reply(
            &mut socket,
            replay_status(reason),
            serde_json::json!({"error":"admission_denied"}),
        )
        .await;
    }
    let mut held = match gateway
        .wakes
        .hold(&ticket, http::now(), std::time::Instant::now())
    {
        Ok(held) => held,
        Err(status) => {
            stages.outcome = "wake_capacity";
            return http::reply(
                &mut socket,
                status,
                serde_json::json!({"error":"wake_capacity"}),
            )
            .await;
        }
    };
    stages.wake_path = Some("cold");
    stages.forward = Some(gateway.stage_marks.sender());
    let wire = WireBudget::new(gateway.memory.lease(&database));
    let stream = BudgetedStream::new(socket, head.prefix, head.end, wire.clone(), base);
    let accepted = timeout(
        Duration::from_secs(10),
        accept_async_with_config(stream, Some(websocket_config())),
    )
    .await;
    if !matches!(accepted, Ok(Ok(_))) {
        stages.outcome = "upgrade_failed";
    }
    let mut websocket = accepted??;
    let upgraded = Instant::now();
    stages.accepted = Some(upgraded);
    drop(handshake_permit);
    let deadline = tokio::time::Instant::from_std(upgraded + WAKE_BOUND);
    let id = format!("{database}/{}", ticket.cid);
    let route = Route::released(&ticket, "", ticket.route_revision);
    // Until the StartupMessage is read, the read itself is what the wait polls besides the table
    // and the agent's result: a refusal, the bound or the table moving on end it as well.
    let read = {
        let read = read_startup(&mut websocket, &route, &gateway, &id, &wire, &mut stages);
        tokio::pin!(read);
        loop {
            let table = gateway.changed().await;
            let changed = table.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(Err(end)) = held_state(&gateway, &ticket, &held, &stop).await {
                break Err(Some(end));
            }
            tokio::select! {
                read = read.as_mut() => break read.map_err(|_| None),
                _ = changed.as_mut() => {},
                _ = held.answered() => {},
                _ = tokio::time::sleep_until(deadline) => break Err(Some(HeldEnd::Bound)),
                changed = stop.changed() => if changed.is_err() { break Err(Some(HeldEnd::Draining)) },
            }
        }
    };
    let mut started = match read {
        Ok(started) => started,
        Err(end) => {
            stages.verdict = Some(held.release());
            match end {
                Some(end) => end_held(&mut websocket, &mut stages, end).await,
                // The client ended or broke its startup; a refused one was already answered.
                None if stages.outcome == "client_closed" => {
                    stages.held_outcome = Some("client_closed");
                }
                None => {}
            }
            return Ok(());
        }
    };
    let released = loop {
        // Armed before the table is read, so a change between the read and the wait wakes it.
        let table = gateway.changed().await;
        let changed = table.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if let Some(state) = held_state(&gateway, &ticket, &held, &stop).await {
            break state;
        }
        tokio::select! {
            _ = changed.as_mut() => {},
            _ = held.answered() => {},
            _ = tokio::time::sleep_until(deadline) => break Err(HeldEnd::Bound),
            changed = stop.changed() => if changed.is_err() { break Err(HeldEnd::Draining) },
            // What the client sends after its StartupMessage (a pipelined password) is held with
            // it, within the connection's memory.
            message = websocket.next() => match message {
                Some(Ok(Message::Binary(bytes))) => {
                    let lease = wire.take_message().inspect_err(|_| stages.outcome = "websocket_error")?;
                    if started.rest.len().saturating_add(bytes.len()) > MAX_HELD_PIPELINED_BYTES {
                        stages.verdict = Some(held.release());
                        stages.held_outcome = Some("startup_too_large");
                        stages.outcome = "startup_too_large";
                        let _ = send_error(&mut websocket, "08P01", "startup message too large").await;
                        return Ok(());
                    }
                    started.leases.push(lease);
                    started.rest.extend_from_slice(&bytes);
                }
                Some(Ok(Message::Ping(value))) => send_client(&mut websocket, Message::Pong(value), &mut stages).await?,
                Some(Ok(Message::Pong(_))) => {},
                Some(Ok(Message::Text(_))) => {
                    stages.outcome = "text_frame";
                    let _ = wire.take_message()?;
                    close(&mut websocket, CloseCode::Unsupported, "binary frames required").await;
                    return Ok(());
                }
                _ => break Err(HeldEnd::ClientClosed),
            },
        }
    };
    stages.verdict = Some(held.release());
    let (writer, route_revision) = match released {
        Ok(released) => released,
        Err(end) => {
            end_held(&mut websocket, &mut stages, end).await;
            return Ok(());
        }
    };
    stages.held_outcome = Some("released");
    stages.wake_wait = Some(upgraded.elapsed());
    // From here the connection is the admitted route of the woken unit.
    let (claims, target) = match gateway.admit_wake(&ticket, &writer, route_revision).await {
        Ok(admitted) => admitted,
        Err(refused) => {
            stages.outcome = refused;
            let _ = send_error(&mut websocket, "08006", "database connection failed").await;
            return Ok(());
        }
    };
    let unauthenticated = match gateway.begin_authentication(&claims.db) {
        Ok(counted) => counted,
        Err(_) => {
            stages.outcome = "admission_denied";
            let _ = send_error(&mut websocket, "53300", "too many connections").await;
            return Ok(());
        }
    };
    let (session, mut actions) = match gateway.reserve(&claims, wire.clone(), &target, false) {
        Ok(value) => value,
        Err(_) => {
            stages.outcome = "admission_denied";
            let _ = send_error(&mut websocket, "08006", "database connection failed").await;
            return Ok(());
        }
    };
    session.hold_unauthenticated(unauthenticated);
    {
        // The session is measured from its reservation; what the client sent while held is its.
        let mut metrics = gateway.measurements.lock().unwrap();
        metrics.ingress(&session.id, started.startup.len() + started.rest.len());
        metrics.client_activity(&session.id);
    }
    let mut early = None;
    let dialed = tokio::select! {
        result=timeout(STARTUP_BOUND,async{take_password(&mut websocket,&mut started,&session,&mut stages).await?;dial_started(&claims,&session,&mut stages,&mut early).await})=>result.unwrap_or_else(|_|{stages.outcome="startup_timeout";Err("startup timeout".into())}),
        _=stop.changed()=>{stages.outcome="gateway_draining";Err("gateway draining".into())},
        _=interrupted(&mut actions)=>{stages.outcome="fenced";Err("startup fenced".into())},
    };
    let Ok(postgres) = dialed else {
        // A refused password was answered and its socket closed: this send then fails unseen.
        let _ = send_error(&mut websocket, "08006", "database connection failed").await;
        return Ok(());
    };
    let admitted = Admitted {
        claims: &claims,
        session: &session,
    };
    run_session(
        &mut websocket,
        postgres,
        started,
        admitted,
        &mut actions,
        &mut stop,
        &mut stages,
    )
    .await
}
/// A route admitted on a writer, with its reserved session.
struct Admitted<'a> {
    claims: &'a Route,
    session: &'a SessionLease,
}
/// The client's StartupMessage, with what it sent behind it, checked against the route.
struct Started {
    /// The StartupMessage, written to PostgreSQL first.
    startup: Vec<u8>,
    leases: Vec<Lease>,
    /// The bytes behind the StartupMessage; once a pipelined password is taken, those behind it.
    rest: Zeroizing<Vec<u8>>,
    /// Whether the client pipelined its password in the message of its StartupMessage, so the
    /// gateway asked for it with AuthenticationCleartextPassword and logs in to PostgreSQL itself;
    /// none while the PasswordMessage that began there is incomplete.
    cleartext: Option<bool>,
    password: Option<auth::Password>,
}
/// Writes the checked StartupMessage to the dialled writer while the table still admits it on
/// that writer, then relays the session.
async fn run_session(
    websocket: &mut WebSocket,
    mut postgres: UnixStream,
    started: Started,
    admitted: Admitted<'_>,
    actions: &mut watch::Receiver<Action>,
    stop: &mut watch::Receiver<bool>,
    stages: &mut Stages,
) -> Result<(), Failure> {
    let Admitted { claims, session } = admitted;
    let gateway = &session.gateway;
    let id = &session.id;
    let wire = &session.wire;
    let target = &session.target;
    let Started {
        startup,
        leases: initial_leases,
        mut rest,
        password,
        ..
    } = started;
    let result = async {
        let mut activity = PostgresActivity::new();
        activity.observe_frontend(&rest);
        // A client that logs in itself sends what it pipelined with its StartupMessage; for one
        // the gateway logs in for, those bytes wait for the login.
        {
            let mut initial = startup;
            if password.is_none() {
                initial.extend_from_slice(&rest);
            }
            update(gateway, id, &activity, true, false);
            match gateway
                .write_admitted(id, &claims.db, target, &mut postgres, &initial, None)
                .await
            {
                Ok(()) => {}
                Err(Blocked::Fenced | Blocked::Late) => {
                    stages.outcome = "fenced";
                    return Err("startup fenced before first upstream write".into());
                }
                Err(Blocked::TargetChanged) => {
                    stages.outcome = "target_changed";
                    return Err("writer changed before first upstream write".into());
                }
                Err(Blocked::Lost) => {
                    stages.outcome = "postgres_error";
                    return Err("first upstream write failed".into());
                }
            }
        }
        stages.written = Some(Instant::now());
        let mut held = None;
        if let Some(password) = password {
            let login = tokio::select! {
                login=timeout(STARTUP_BOUND,auth::login(&mut postgres,&claims.db,&claims.user,&password,None))=>login.map_err(|_|"startup_timeout").and_then(|login|login.map_err(|_|"postgres_error")),
                _=stop.changed()=>Err("gateway_draining"),
                _=interrupted(actions)=>Err("fenced"),
            };
            drop(password);
            let answer = match login {
                Err(outcome) => {
                    stages.outcome = outcome;
                    let _ = send_error(websocket, "08006", "database connection failed").await;
                    return Err("login failed".into());
                }
                Ok(Login::Authenticated(answer, _)) => answer,
                Ok(Login::Refused) => {
                    stages.outcome = "authentication_failed";
                    refuse(websocket).await;
                    return Err("password refused".into());
                }
                Ok(Login::Failed(answer)) => {
                    stages.outcome = "postgres_refused";
                    let _ = send_client(websocket, Message::Binary(answer.into()), stages).await;
                    let _ = timeout(Duration::from_millis(500), websocket.close(None)).await;
                    return Err("login refused".into());
                }
            };
            activity.observe_backend(&answer);
            {
                let mut metrics = gateway.measurements.lock().unwrap();
                if activity.authenticated() {
                    metrics.authenticate(id);
                }
                metrics.egress(id, answer.len());
            }
            if activity.authenticated() {
                session.authenticated();
            }
            update(gateway, id, &activity, true, false);
            send_client(websocket, Message::Binary(answer.into()), stages).await?;
            stages.first_backend = Some(Instant::now());
            let trailing = std::mem::take(&mut *rest);
            drop(rest);
            if !trailing.is_empty() {
                held = Some((trailing, initial_leases));
            } else {
                drop(initial_leases);
            }
        } else {
            drop(rest);
            drop(initial_leases);
        }
        wire.allow_relay();
        relay(
            websocket,
            &mut postgres,
            session,
            &mut activity,
            held,
            actions,
            stop,
            stages,
        )
        .await
    }
    .await;
    // The relay ends the PostgreSQL stream itself only when it returns normally.
    if result.is_err() {
        close_upstream(&mut postgres).await;
    }
    result
}
fn update(
    gateway: &Gateway,
    id: &str,
    activity: &PostgresActivity,
    extra_busy: bool,
    pending: bool,
) {
    gateway.sessions.lock().unwrap().update(
        id,
        activity.authenticated(),
        activity.busy() || extra_busy,
        pending,
    );
}
async fn send_error(socket: &mut WebSocket, state: &str, message: &str) -> Result<(), Failure> {
    send_error_with(socket, state, message, None, None).await
}
async fn send_error_with(
    socket: &mut WebSocket,
    state: &str,
    message: &str,
    detail: Option<&str>,
    hint: Option<&str>,
) -> Result<(), Failure> {
    timeout(
        Duration::from_millis(500),
        socket.send(Message::Binary(
            error_response_with(state, message, detail, hint).into(),
        )),
    )
    .await??;
    let _ = timeout(Duration::from_millis(500), socket.close(None)).await;
    Ok(())
}
async fn close(socket: &mut WebSocket, code: CloseCode, reason: &str) {
    let _ = timeout(
        Duration::from_millis(500),
        socket.close(Some(CloseFrame {
            code,
            reason: reason.to_string().into(),
        })),
    )
    .await;
}
/// Refuses a password as the decoys refuse it: their 28P01 and their close.
async fn refuse(socket: &mut WebSocket) {
    let _ = timeout(
        Duration::from_millis(500),
        socket.send(Message::Binary(auth::refusal().into())),
    )
    .await;
    close(socket, CloseCode::Normal, "connection refused").await;
}
/// AuthenticationCleartextPassword, for a client that pipelined its password.
async fn ask_password(
    socket: &mut WebSocket,
    gateway: &Gateway,
    id: &str,
    stages: &mut Stages,
) -> Result<(), Failure> {
    socket
        .send(Message::Binary(auth::CLEARTEXT_REQUEST.to_vec().into()))
        .await
        .inspect_err(|_| stages.outcome = "websocket_error")?;
    gateway
        .measurements
        .lock()
        .unwrap()
        .egress(id, auth::CLEARTEXT_REQUEST.len());
    Ok(())
}
/// Completes a password the client began to pipeline behind its StartupMessage and takes it out
/// of the bytes for PostgreSQL. One the gateway cannot accept is refused as the decoys refuse it,
/// before PostgreSQL hears of the connection.
async fn take_password(
    socket: &mut WebSocket,
    started: &mut Started,
    session: &SessionLease,
    stages: &mut Stages,
) -> Result<(), Failure> {
    if started.cleartext == Some(false) || started.password.is_some() {
        return Ok(());
    }
    loop {
        let taken = auth::take_password(&mut started.rest);
        if started.cleartext.is_none() && !matches!(taken, Pipelined::Incomplete) {
            let asked = !matches!(taken, Pipelined::Absent | Pipelined::Sasl);
            if asked {
                ask_password(socket, &session.gateway, &session.id, stages).await?;
            }
            started.cleartext = Some(asked);
        }
        match taken {
            Pipelined::Absent | Pipelined::Sasl => return Ok(()),
            Pipelined::Password(password) => {
                started.password = Some(password);
                return Ok(());
            }
            Pipelined::Refused => {
                stages.outcome = "authentication_failed";
                refuse(socket).await;
                return Err("password refused".into());
            }
            Pipelined::Incomplete => {}
        }
        match socket.next().await {
            Some(Ok(Message::Binary(bytes))) => {
                started.leases.push(
                    session
                        .wire
                        .take_message()
                        .inspect_err(|_| stages.outcome = "websocket_error")?,
                );
                {
                    let mut metrics = session.gateway.measurements.lock().unwrap();
                    metrics.ingress(&session.id, bytes.len());
                    metrics.client_activity(&session.id);
                }
                started.rest.extend_from_slice(&bytes);
            }
            Some(Ok(Message::Ping(value))) => {
                send_client(socket, Message::Pong(value), stages).await?
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Text(_))) => {
                stages.outcome = "text_frame";
                let _ = session.wire.take_message()?;
                close(socket, CloseCode::Unsupported, "binary frames required").await;
                return Err("text password".into());
            }
            Some(Err(_)) => {
                stages.outcome = "websocket_error";
                return Err("password failed".into());
            }
            _ => {
                stages.outcome = "client_closed";
                return Err("password closed".into());
            }
        }
    }
}
/// Sends one message to the client within 10 s; a failure ends the connection.
async fn send_client(
    socket: &mut WebSocket,
    message: Message,
    stages: &mut Stages,
) -> Result<(), Failure> {
    let sent = timeout(Duration::from_secs(10), socket.send(message)).await;
    if !matches!(sent, Ok(Ok(()))) {
        stages.outcome = "websocket_error";
    }
    Ok(sent??)
}
/// Resolves when a session still starting up is told to do anything but run: its database
/// quiesces, sleeps or is retired.
async fn interrupted(actions: &mut watch::Receiver<Action>) {
    sessions::until(actions, |action| action != Action::Running).await;
}
/// Ends a failed PostgreSQL session with the end of its stream within 500 ms, so PostgreSQL sees
/// a clean end instead of a broken connection.
pub(crate) async fn close_upstream(postgres: &mut UnixStream) {
    let _ = timeout(Duration::from_millis(500), postgres.shutdown()).await;
}
/// Reads the client's StartupMessage, answering SSLRequest and GSSENCRequest with `N`. A
/// StartupMessage for another database or user than the route's is refused with 28000; no byte of
/// the client reaches PostgreSQL here.
async fn read_startup(
    socket: &mut WebSocket,
    claims: &Route,
    gateway: &Gateway,
    id: &str,
    wire: &WireBudget,
    stages: &mut Stages,
) -> Result<Started, Failure> {
    let mut reader = StartupReader::default();
    let mut leases = Vec::new();
    loop {
        let bytes = match socket.next().await {
            Some(Ok(Message::Binary(bytes))) => {
                leases.push(
                    wire.take_message()
                        .inspect_err(|_| stages.outcome = "websocket_error")?,
                );
                bytes
            }
            Some(Ok(Message::Ping(value))) => {
                socket
                    .send(Message::Pong(value))
                    .await
                    .inspect_err(|_| stages.outcome = "websocket_error")?;
                continue;
            }
            Some(Ok(Message::Pong(_))) => continue,
            Some(Ok(Message::Text(_))) => {
                stages.outcome = "text_frame";
                let _ = wire.take_message()?;
                close(socket, CloseCode::Unsupported, "binary frames required").await;
                return Err("text startup".into());
            }
            Some(Err(_)) => {
                stages.outcome = "websocket_error";
                return Err("startup failed".into());
            }
            _ => {
                stages.outcome = "client_closed";
                return Err("startup closed".into());
            }
        };
        {
            let mut metrics = gateway.measurements.lock().unwrap();
            metrics.ingress(id, bytes.len());
            if !bytes.is_empty() {
                metrics.client_activity(id);
            }
        }
        let mut event = reader.push(&bytes);
        loop {
            match event {
                Event::NeedMore => break,
                Event::Ssl | Event::Gss => {
                    socket
                        .send(Message::Binary(vec![b'N'].into()))
                        .await
                        .inspect_err(|_| stages.outcome = "websocket_error")?;
                    gateway.measurements.lock().unwrap().egress(id, 1);
                    event = reader.push(&[]);
                }
                Event::Cancel => {
                    stages.outcome = "cancel";
                    close(socket, CloseCode::Normal, "cancel unsupported").await;
                    return Err("cancel unsupported".into());
                }
                Event::Error { sqlstate, message } => {
                    stages.outcome = "startup_error";
                    send_error(socket, &sqlstate, &message).await?;
                    return Err("startup refused".into());
                }
                Event::Startup {
                    database,
                    user,
                    raw,
                    rest,
                    ..
                } => {
                    stages.startup = Some(Instant::now());
                    if database != claims.db || user != claims.user {
                        stages.outcome = "startup_route_mismatch";
                        send_error(
                            socket,
                            "28000",
                            "startup does not match the authorized route",
                        )
                        .await?;
                        return Err("startup route mismatch".into());
                    }
                    let cleartext = auth::asks_password(&rest);
                    if cleartext == Some(true) {
                        ask_password(socket, gateway, id, stages).await?;
                    }
                    return Ok(Started {
                        startup: raw,
                        leases,
                        rest: Zeroizing::new(rest),
                        cleartext,
                        password: None,
                    });
                }
            }
        }
    }
}
/// Dials the writer the route was admitted on (or takes the dial that began with the admission)
/// once the checked StartupMessage is there, while the table still admits it on that writer.
async fn dial_started(
    claims: &Route,
    session: &SessionLease,
    stages: &mut Stages,
    early: &mut Option<EarlyDial>,
) -> Result<UnixStream, Failure> {
    let gateway = &*session.gateway;
    let database = &claims.db;
    gateway
        .dialable(database, &session.target, true)
        .await
        .map_err(|outcome| {
            stages.outcome = outcome;
            "writer not admitted before dial"
        })?;
    gateway
        .sessions
        .lock()
        .unwrap()
        .update(&session.id, false, true, true);
    // The dial that began with the admission is this one if it was for this writer; a writer
    // that changed since is never dialled, as `dialable` refused it.
    let (dialed, took) = match early.take() {
        Some(early) if early.writer == session.target => early.finish().await,
        other => {
            drop(other);
            let dialing = Instant::now();
            let dialed = local::dial(&session.target).await;
            (dialed, dialing.elapsed())
        }
    };
    stages.dial = Some(took);
    let mut postgres = dialed.map_err(|error| {
        stages.outcome = error.outcome();
        "PostgreSQL dial failed"
    })?;
    if let Err(outcome) = gateway.dialable(database, &session.target, true).await {
        stages.outcome = outcome;
        close_upstream(&mut postgres).await;
        return Err("table changed during the dial".into());
    }
    Ok(postgres)
}
/// The StartupMessage, checked against the route, and the writer dialled for it.
async fn startup(
    socket: &mut WebSocket,
    claims: &Route,
    session: &SessionLease,
    stages: &mut Stages,
    early: &mut Option<EarlyDial>,
) -> Result<(UnixStream, Started), Failure> {
    let mut started = read_startup(
        socket,
        claims,
        &session.gateway,
        &session.id,
        &session.wire,
        stages,
    )
    .await?;
    take_password(socket, &mut started, session, stages).await?;
    let postgres = dial_started(claims, session, stages, early).await?;
    Ok((postgres, started))
}
/// A dial of PostgreSQL that began when the route was admitted: its peer is the unit, and it has
/// had no byte of the client written to it.
struct EarlyDial {
    writer: Writer,
    task: tokio::task::JoinHandle<(Result<UnixStream, local::DialFailure>, Duration)>,
}
impl EarlyDial {
    /// The connection, or why there is none, and how long the dial itself took.
    async fn finish(mut self) -> (Result<UnixStream, local::DialFailure>, Duration) {
        match (&mut self.task).await {
            Ok(dialed) => dialed,
            Err(error) => (
                Err(local::DialFailure::Connect(std::io::Error::other(error))),
                Duration::ZERO,
            ),
        }
    }
}
impl Drop for EarlyDial {
    /// A connection that ends before its StartupMessage takes the dial with it.
    fn drop(&mut self) {
        self.task.abort();
    }
}
/// Starts the dial of the writer a route was admitted for, if it is still the writer.
async fn early_dial(gateway: &Gateway, claims: &Route, bound: &Writer) -> Option<EarlyDial> {
    gateway.dialable(&claims.db, bound, false).await.ok()?;
    let writer = bound.clone();
    let wanted = writer.clone();
    Some(EarlyDial {
        writer,
        task: tokio::spawn(async move {
            let began = Instant::now();
            let dialed = local::dial(&wanted).await;
            (dialed, began.elapsed())
        }),
    })
}
/// What a session that is still busy when the drain ends is told before it is closed. Ending the
/// gateway's connection to PostgreSQL rolls back a session that is idle in a transaction, as
/// PostgreSQL tells a client when it shuts down (57P01). It does not stop a statement in flight:
/// PostgreSQL finishes it, and the COMMIT the client sent behind it, and notices that the client
/// is gone only when it writes its answer, so the statement may commit after this message. Its
/// outcome is unknown (08007, as for a COMMIT whose answer was lost).
fn drain_cut(activity: &PostgresActivity) -> Vec<u8> {
    if activity.in_flight() {
        error_response_with(
            "08007",
            "gateway restarting during a statement; its outcome is unknown",
            Some("PostgreSQL goes on with the statement and may commit it after this error."),
            Some(
                "Repeat only a write that is idempotent, or check its effect after the statement's run time.",
            ),
        )
    } else {
        error_response_with("57P01", "gateway restarting", None, None)
    }
}
/// `held` is what the client sent that waits for the session to run: the bytes it pipelined
/// behind a password the gateway logged in with.
#[allow(clippy::too_many_arguments)]
async fn relay(
    websocket: &mut WebSocket,
    postgres: &mut UnixStream,
    session: &SessionLease,
    activity: &mut PostgresActivity,
    mut held: Option<(Vec<u8>, Vec<Lease>)>,
    actions: &mut watch::Receiver<Action>,
    stop: &mut watch::Receiver<bool>,
    stages: &mut Stages,
) -> Result<(), Failure> {
    let gateway = &*session.gateway;
    let id = &session.id;
    let target = &session.target;
    let wire = &session.wire;
    let mut read = vec![0u8; MAX_FRAME_BYTES];
    let mut alive = true;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
    heartbeat.tick().await;
    let mut physical_timer = tokio::time::interval(Duration::from_millis(100));
    let database = id.split_once('/').expect("bound session identity").0;
    // The relay is entered after the first upstream write, which the session's stages record.
    let authentication = tokio::time::Instant::from_std(
        stages.written.unwrap_or_else(Instant::now) + AUTHENTICATION_BOUND,
    );
    update(gateway, id, activity, false, false);
    loop {
        if !gateway.permits(database, target).await {
            stages.outcome = "target_changed";
            close(websocket, CloseCode::Restart, "writer changed").await;
            break;
        }
        let requested = *actions.borrow_and_update();
        let mut mode = gateway.mode(database, requested).await;
        if mode == Action::Running
            && let Some((bytes, lease)) = held.take()
        {
            update(gateway, id, activity, true, false);
            if forward_if_running(gateway, id, database, target, postgres, &bytes, stages).await? {
                drop(lease);
            } else {
                held = Some((bytes, lease));
                mode = gateway.mode(database, requested).await;
            }
        }
        update(gateway, id, activity, held.is_some(), false);
        if mode == Action::CloseAuthentication
            || (mode == Action::Quiesce && !activity.authenticated())
        {
            stages.outcome = "authentication_interrupted";
            close(websocket, CloseCode::Restart, "authentication interrupted").await;
            break;
        }
        if mode == Action::CloseIdle {
            if !activity.busy() && !wire.busy() && held.is_none() {
                stages.outcome = "database_sleeping";
                close(websocket, CloseCode::Normal, "database sleeping").await;
                break;
            }
            mode = Action::Quiesce;
        }
        // A draining gateway keeps a session only while it is busy, and for no longer than the
        // drain lasts.
        if gateway.draining() && !activity.busy() && !wire.busy() && held.is_none() {
            stages.outcome = "gateway_draining";
            close(websocket, CloseCode::Restart, "gateway restarting").await;
            break;
        }
        let deadline = gateway
            .drain_until()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(365 * 24 * 3600));
        tokio::select! {
            _=stop.changed()=>{},
            _=tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))=>{
                stages.outcome="gateway_draining";
                // Cut with a transaction or a statement open: the client is told what became of it,
                // unless a message of PostgreSQL's is half delivered, which nothing may be inserted into.
                if !activity.backend_partial(){
                    let error=drain_cut(activity);
                    let _=timeout(Duration::from_millis(500),websocket.send(Message::Binary(error.into()))).await;
                }
                close(websocket,CloseCode::Restart,"gateway restarting").await;
                break;
            },
            _=tokio::time::sleep_until(authentication),if !activity.authenticated()=>{
                stages.outcome="authentication_timeout";
                let _=send_error(websocket,"08006","database connection failed").await;
                break;
            },
            _=actions.changed()=>{},
            _=physical_timer.tick()=>{},
            _=heartbeat.tick(),if mode==Action::Running=>{if !alive{stages.outcome="heartbeat_timeout";break;}alive=false;send_client(websocket,Message::Ping(Vec::new().into()),stages).await?;},
            message=websocket.next(),if held.is_none()||mode==Action::Retire=>{
                match message{
                    Some(Ok(Message::Binary(bytes)))=>{
                        let lease=wire.take_message().inspect_err(|_|stages.outcome="websocket_error")?;{let mut metrics=gateway.measurements.lock().unwrap();metrics.ingress(id,bytes.len());if !bytes.is_empty(){metrics.client_activity(id);}}
                        activity.observe_frontend(&bytes);update(gateway,id,activity,true,false);
                        if held.is_some(){stages.outcome="database_retired";close(websocket,CloseCode::Restart,"database retired").await;break;}
                        if forward_if_running(gateway,id,database,target,postgres,&bytes,stages).await?{drop(lease);}
                        else{held=Some((bytes.to_vec(),vec![lease]));}
                    },
                    Some(Ok(Message::Pong(_)))=>alive=true,
                    Some(Ok(Message::Ping(value)))=>send_client(websocket,Message::Pong(value),stages).await?,
                    Some(Ok(Message::Text(_)))=>{stages.outcome="text_frame";let _=wire.take_message()?;close(websocket,CloseCode::Unsupported,"binary frames required").await;break;},
                    Some(Ok(Message::Close(_)))|None=>{stages.outcome="client_closed";break;},
                    Some(Err(_))=>{stages.outcome="websocket_error";close(websocket,CloseCode::Again,"relay buffer or connection failed").await;break;},
                    _=>{},
                }
            },
            result=postgres.read(&mut read)=>{
                let length=result.inspect_err(|_|stages.outcome="postgres_error")?;if length==0{stages.outcome="postgres_closed";break;}activity.observe_backend(&read[..length]);
                {let mut metrics=gateway.measurements.lock().unwrap();if activity.authenticated(){metrics.authenticate(id);}metrics.egress(id,length);}
                if activity.authenticated(){session.authenticated();}
                update(gateway,id,activity,true,false);send_client(websocket,Message::Binary(read[..length].to_vec().into()),stages).await?;
                stages.first_backend.get_or_insert_with(Instant::now);
            }
        }
    }
    let _ = timeout(Duration::from_millis(500), websocket.close(None)).await;
    let _ = timeout(Duration::from_millis(500), postgres.shutdown()).await;
    Ok(())
}
/// Forwards client bytes while the database runs on the session's writer; false while they wait.
async fn forward_if_running(
    gateway: &Gateway,
    id: &str,
    database: &str,
    target: &Writer,
    postgres: &mut UnixStream,
    bytes: &[u8],
    stages: &mut Stages,
) -> Result<bool, Failure> {
    // The fence is asked of the table before bytes begin to cross, never while they wait for room
    // in PostgreSQL's socket. Bytes already being written stay busy; new bytes cannot begin to
    // cross a published change.
    match gateway
        .write_running(id, database, target, postgres, bytes)
        .await
    {
        Ok(written) => Ok(written),
        Err(Blocked::TargetChanged) => {
            stages.outcome = "target_changed";
            Err("writer changed".into())
        }
        Err(Blocked::Fenced | Blocked::Late) => {
            stages.outcome = "fenced";
            Err("database fenced".into())
        }
        Err(Blocked::Lost) => {
            stages.outcome = "postgres_error";
            Err("PostgreSQL write failed".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATABASE: &str = "aaaaaaaaaaaaaaaaaaaa";
    const INSTANCE: &str = "0f6c2d8e-5b7a-4c1e-9a3b-2d4e6f8a0b1c";

    fn gateway_config() -> Config {
        Config {
            region: "eu-test".into(),
            node: "nod_aaaaaaaaaaaaaaaaaaaa".into(),
            keyring: Keyring {
                active: "test".into(),
                keys: HashMap::new(),
            },
            maximum_memory: 192 << 20,
            database_memory: 96 << 20,
            reserve_memory: 96 << 20,
            guaranteed_memory: 3 << 20,
            statement_bound: crate::sql::STATEMENT_BOUND,
            limits: Limits::default(),
        }
    }
    fn gateway() -> Arc<Gateway> {
        Gateway::new(Arc::new(gateway_config()))
    }
    fn writer() -> Writer {
        Writer {
            socket: "/run/pgcf/aaaaaaaaaaaaaaaaaaaa/.s.PGSQL.5432".into(),
            uid: 61_001,
            pid: 100,
            instance: INSTANCE.into(),
        }
    }
    fn route(route_revision: u64) -> Route {
        Route {
            db: DATABASE.into(),
            user: "app".into(),
            cid: "01234567-89ab-4def-8123-000000000001".into(),
            exp: u64::MAX,
            generation: 2,
            route_revision,
            instance: INSTANCE.into(),
        }
    }

    #[test]
    fn a_database_holds_eight_unauthenticated_sessions_and_releases_one_per_guard() {
        let gateway = gateway();
        let mut held: Vec<Unauthenticated> = (0..UNAUTHENTICATED_LIMIT)
            .map(|_| gateway.begin_authentication(DATABASE).unwrap())
            .collect();
        assert!(gateway.begin_authentication(DATABASE).is_err());
        // Another database's sessions are counted apart.
        assert!(gateway.begin_authentication("bbbbbbbbbbbbbbbbbbbb").is_ok());
        drop(held.pop());
        assert!(gateway.begin_authentication(DATABASE).is_ok());
        drop(held);
        assert!(gateway.admission.lock().unwrap().unauthenticated.is_empty());
    }

    #[test]
    fn the_caps_follow_the_environment_and_default_to_the_compiled_values() {
        let environment = |values: &'static [(&'static str, &'static str)]| {
            Limits::from_environment(move |name| {
                values
                    .iter()
                    .find(|(variable, _)| *variable == name)
                    .map(|(_, value)| value.to_string())
            })
        };
        // Unset: what the gateway always ran with.
        let default = environment(&[]).unwrap();
        assert_eq!(
            (
                default.total_sessions,
                default.handshakes,
                default.sql_sessions_per_role
            ),
            (2_000, 128, 4)
        );
        // The waiters leave descriptors for sessions (two each), handshakes and held wakes.
        assert_eq!(default.waiters, 65_536 - 4_000 - 128 - 2_048 - 512);
        let sized = environment(&[
            (TOTAL_SESSIONS_VARIABLE, "7281"),
            (HANDSHAKES_VARIABLE, "256"),
            (SQL_SESSIONS_VARIABLE, "32"),
        ])
        .unwrap();
        assert_eq!(
            (
                sized.total_sessions,
                sized.handshakes,
                sized.sql_sessions_per_role
            ),
            (7_281, 256, 32)
        );
        assert_eq!(sized.waiters, waiter_cap(7_281, 256));
        // The most of everything still leaves room for a queue.
        let most = environment(&[
            (TOTAL_SESSIONS_VARIABLE, "24000"),
            (HANDSHAKES_VARIABLE, "4096"),
        ])
        .unwrap();
        assert!(most.waiters >= 10_000, "{}", most.waiters);
        // A variable that is no plain number within its bounds names itself and nothing else.
        for (variable, value) in [
            (SQL_SESSIONS_VARIABLE, "0"),
            (SQL_SESSIONS_VARIABLE, "33"),
            (TOTAL_SESSIONS_VARIABLE, "24001"),
            (HANDSHAKES_VARIABLE, "4097"),
            (HANDSHAKES_VARIABLE, ""),
            (HANDSHAKES_VARIABLE, "12 8"),
            (TOTAL_SESSIONS_VARIABLE, "+2000"),
            (TOTAL_SESSIONS_VARIABLE, "99999999999999999999"),
        ] {
            let values: &'static [(&str, &str)] = Box::leak(Box::new([(variable, value)]));
            assert_eq!(environment(values), Err(variable), "{variable}={value}");
        }
        // The total is the cap of the sessions the gateway reserves.
        let capped = Gateway::new(Arc::new(Config {
            limits: Limits {
                total_sessions: 1,
                ..Limits::default()
            },
            ..gateway_config()
        }));
        let (first, _) = capped
            .reserve(
                &route(7),
                WireBudget::new(capped.memory.lease(DATABASE)),
                &writer(),
                false,
            )
            .unwrap();
        let mut second = route(7);
        second.cid = "01234567-89ab-4def-8123-000000000002".into();
        assert_eq!(
            capped
                .reserve(
                    &second,
                    WireBudget::new(capped.memory.lease(DATABASE)),
                    &writer(),
                    true
                )
                .err(),
            Some(503)
        );
        drop(first);
    }

    #[test]
    fn an_accept_that_fails_for_want_of_descriptors_or_a_vanished_client_is_not_the_end_of_the_gateway()
     {
        for transient in [
            std::io::Error::from_raw_os_error(24),
            std::io::Error::from_raw_os_error(23),
            std::io::Error::from(std::io::ErrorKind::ConnectionAborted),
        ] {
            assert!(transient_accept_error(&transient), "{transient}");
        }
        for fatal in [
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            std::io::Error::from(std::io::ErrorKind::InvalidInput),
        ] {
            assert!(!transient_accept_error(&fatal), "{fatal}");
        }
    }

    #[tokio::test]
    async fn a_write_whose_start_deadline_has_passed_crosses_no_byte() {
        let gateway = gateway();
        let writer = writer();
        gateway
            .table
            .write()
            .await
            .replace(vec![pgcf_native_protocol::agent::Database {
                replication: None,
                database: DATABASE.into(),
                generation: 2,
                operation: format!("op_{}", "w".repeat(20)),
                mode: Mode::Running,
                route_revision: 7,
                writer: Some(writer.clone()),
            }]);
        let (lease, _actions) = gateway
            .reserve(
                &route(7),
                WireBudget::new(gateway.memory.lease(DATABASE)),
                &writer,
                false,
            )
            .unwrap();
        gateway
            .sessions
            .lock()
            .unwrap()
            .update(&lease.id, true, true, false);
        let (mut postgres, mut server) = UnixStream::pair().unwrap();
        let now = tokio::time::Instant::now();
        // A start that is on time writes; a start that is late writes nothing, as the table is
        // asked, before the first byte.
        gateway
            .write_admitted(
                &lease.id,
                DATABASE,
                &writer,
                &mut postgres,
                b"on time",
                Some(now + Duration::from_secs(60)),
            )
            .await
            .unwrap_or_else(|_| panic!("a start on time is written"));
        let late = gateway
            .write_admitted(
                &lease.id,
                DATABASE,
                &writer,
                &mut postgres,
                b"too late",
                Some(now),
            )
            .await;
        assert!(matches!(late, Err(Blocked::Late)));
        drop(postgres);
        let mut written = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut server, &mut written)
            .await
            .unwrap();
        assert_eq!(written, b"on time");
    }

    fn ticket(route_revision: u64) -> WakeClaims {
        WakeClaims {
            v: 5,
            db: DATABASE.into(),
            user: "app".into(),
            cid: "01234567-89ab-4def-8123-000000000001".into(),
            rg: "eu-test".into(),
            kid: "test".into(),
            iat: 0,
            exp: u64::MAX,
            op: format!("op_{}", "w".repeat(20)),
            generation: 2,
            route_revision,
            rh: "0".repeat(64),
        }
    }

    #[tokio::test]
    async fn a_released_wake_is_admitted_under_its_route_revision_or_a_later_one() {
        // The agent released the wake under revision 7. The page that carries Cloudflare's claim
        // of it moves the revision to 8, also between the release and the admission, which
        // reads the table again: the HTTP request, the connection routed at once and the held
        // connection all admit their ticket here (their own tests place the claim between the
        // two reads).
        let gateway = gateway();
        let writer = Writer {
            socket: "/run/pgcf/aaaaaaaaaaaaaaaaaaaa/.s.PGSQL.5432".into(),
            uid: 61_001,
            pid: 100,
            instance: INSTANCE.into(),
        };
        let running = |route_revision| pgcf_native_protocol::agent::Database {
            replication: None,
            database: DATABASE.into(),
            generation: 2,
            operation: format!("op_{}", "w".repeat(20)),
            mode: Mode::Running,
            route_revision,
            writer: Some(writer.clone()),
        };
        gateway.table.write().await.replace(vec![running(8)]);
        let (claims, target) = gateway
            .admit_wake(&ticket(7), INSTANCE, 7)
            .await
            .expect("a release under 7 is admitted at 8");
        assert_eq!(
            (&target, claims.instance.as_str(), claims.generation),
            (&writer, INSTANCE, 2)
        );
        // A route the Edge signed is admitted under the revision it names and no other.
        assert_eq!(gateway.admit(&route(7)).await, Err("route_stale"));
        assert_eq!(gateway.admit(&route(8)).await.as_ref(), Ok(&writer));
        // A release under a revision the table has not reached is stale, and so is a release on
        // a unit that is not the database's, or at another generation.
        gateway.table.write().await.update(running(6));
        assert_eq!(
            gateway.admit_wake(&ticket(7), INSTANCE, 7).await,
            Err("route_stale")
        );
        gateway.table.write().await.update(running(8));
        assert_eq!(
            gateway
                .admit_wake(&ticket(7), "another-invocation", 7)
                .await,
            Err("route_stale")
        );
        let mut elsewhere = ticket(7);
        elsewhere.generation = 1;
        assert_eq!(
            gateway.admit_wake(&elsewhere, INSTANCE, 7).await,
            Err("route_stale")
        );
        // A database that no longer runs admits nothing, whatever was released.
        gateway
            .table
            .write()
            .await
            .update(pgcf_native_protocol::agent::Database {
                replication: None,
                mode: Mode::Quiesce,
                ..running(8)
            });
        assert_eq!(
            gateway.admit_wake(&ticket(7), INSTANCE, 7).await,
            Err("fenced")
        );
    }

    #[test]
    fn a_connection_held_for_a_wake_sends_its_marks_when_it_ends_and_no_other_does() {
        let (sender, mut marks) = mpsc::channel(4);
        let received = Instant::now();
        let later = |ms: u64| received + Duration::from_millis(ms);
        {
            let mut held = Stages::new(DATABASE, received);
            held.forward = Some(sender.clone());
            held.wake_path = Some("cold");
            held.held_outcome = Some("released");
            held.outcome = "client_closed";
            held.wake_wait = Some(Duration::from_millis(640));
            held.accepted = Some(later(3));
            held.startup = Some(later(15));
            held.dial = Some(Duration::from_millis(1));
            held.written = Some(later(700));
            held.first_backend = Some(later(707));
            // A connection that is not held for a wake has no way to send.
            let mut warm = Stages::new(DATABASE, received);
            warm.wake_path = Some("warm");
        }
        let sent = marks
            .try_recv()
            .expect("the held connection sends its marks");
        assert_eq!(
            ConnStages {
                session_ms: None,
                ..sent.clone()
            },
            ConnStages {
                database: DATABASE.into(),
                outcome: "client_closed".into(),
                held_outcome: Some("released".into()),
                wake_reason: None,
                upgrade_ms: Some(3),
                startup_ms: Some(12),
                dial_ms: Some(1),
                first_backend_ms: Some(7),
                wake_wait_ms: Some(640),
                session_ms: None,
            }
        );
        assert!(sent.session_ms.is_some());
        assert!(sent.valid());
        // The warm connection sent nothing, and the marks it did not reach are absent.
        assert!(marks.try_recv().is_err());
        let early = Stages::new(DATABASE, received).marks();
        assert_eq!(
            (
                early.upgrade_ms,
                early.startup_ms,
                early.dial_ms,
                early.first_backend_ms
            ),
            (None, None, None, None)
        );
    }
}
