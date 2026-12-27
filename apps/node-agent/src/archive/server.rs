// SPDX-License-Identifier: Apache-2.0
//! The archive socket (plan 7.5, 7.8). PostgreSQL's `archive_command` and `restore_command` reach
//! it from inside the database's sandbox. The agent knows the caller by what the kernel reports
//! for the connection (its uid and its process) and what the machine says of who holds that uid
//! (`Callers`): a slot's uid is a database's only while the slot holds it, and only for a process in
//! the slot's cgroup and invocation. It runs barman-cloud as that database's user, and answers `ok`
//! to an archive request only when the object is durably in R2 and the segment is in the fsynced
//! upload log. Anything else is `failed`, and PostgreSQL retries. The agent never deletes in R2.
use super::{
    job::{Busy, Database, Exit, Job, Jobs, Outcome, Store, wal_prefetch},
    protocol::{AGENT_BOUND, MAX_LINE_BYTES, Reply, Request, is_segment},
    upload_log::UploadLog,
};
use crate::{
    credentials::{Credential, Credentials},
    storage::FsUsage,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock, Weak,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream, unix::UCred},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

/// How long a client may take to send its line.
const READ_BOUND: Duration = Duration::from_secs(2);
/// Connections the archive socket holds at once, from all callers. Far above what a node needs (a
/// call lasts a few seconds and about five are in flight at a time), and below the descriptors the
/// agent's unit allows, so a burst from the databases cannot starve the agent of descriptors.
const MAX_CONNECTIONS: usize = 256;
/// Connections one uid holds at once. A database makes one archive call at a time (its `serial`
/// lock), and a standby one fetch beside it, so two connections are the most a legitimate uid
/// needs; four leave room for a retry that starts before the last ends.
const MAX_CONNECTIONS_PER_UID: usize = 4;
/// How much of a failed job's stderr goes to the log.
const LOGGED_STDERR: usize = 400;
/// The free segments of a volume below which a fetch waits for a restartpoint: the segment itself,
/// and what its replay writes into the data files before the next one is asked for.
const FETCH_ROOM: u64 = 4;
/// The waits in a row that may end without room. A volume that is still full then holds data, which
/// no restartpoint frees, and its later fetches do not wait.
const WAITS_IN_VAIN: u32 = 3;
/// How long a fetch waits for room: half of its call (`AGENT_BOUND`), the other half is for barman.
const ROOM_WAIT: Duration = Duration::from_secs(30);
/// How often a waiting fetch reads the free space again.
const ROOM_POLL: Duration = Duration::from_millis(250);
/// The bytes a volume has free for PostgreSQL; `None` when they cannot be read.
type FreeSpace = dyn Fn(&Path) -> Option<u64> + Send + Sync;

/// Why this recovery's last fetch failed. Optional absence is an archive boundary; a missing
/// segment in the proven chain is unavailable. Normal WAL uploads never alter this fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FetchFailure {
    TimedOut,
    Unavailable,
}

/// A handle to one registration's fetch result. A restorer retains this exact handle; a late
/// completion on a replaced registration cannot change the next attempt's recovery facts.
#[derive(Default)]
pub struct FetchStatus(Mutex<Option<FetchFailure>>);
impl FetchStatus {
    pub(crate) fn failure(&self) -> Option<FetchFailure> {
        *self.0.lock().expect("fetch status lock")
    }
    fn answered(&self, reply: Reply) {
        *self.0.lock().expect("fetch status lock") = match reply {
            Reply::Failed(Some("fetch_timeout")) => Some(FetchFailure::TimedOut),
            Reply::Ok | Reply::Missing => None,
            Reply::Failed(_) => Some(FetchFailure::Unavailable),
        };
    }
}

/// Where a recovering database's `restore_command` reads from.
#[derive(Clone, Debug)]
pub struct Recovery {
    /// The archive the recovery replays, read-only.
    pub source: Store,
    /// The operation's own spool directory (`recovery::spool_directory`).
    pub spool: PathBuf,
    /// A move target: the last segment of the source's proven-sleep record. The archive must
    /// hold every segment of its timeline through this one, so none of them is ever `missing`:
    /// a recovery that stopped short of it would lose committed transactions.
    pub required_through: Option<String>,
    /// The size of a WAL segment of the archive's cluster (`xlog_segment_size` of the backup).
    /// barman's prefetch threads swallow their failures and leave a cut-off file in the spool,
    /// which a later call delivers with exit 0: a segment of another size is never answered `ok`,
    /// since PostgreSQL stops with FATAL on it.
    pub segment_bytes: u64,
    /// The recovery is a standby's. Its promotion gives the rest of the replay 60 s
    /// (`replica::REPLAY_WAIT`), so its fetches never wait for room (`Server::room`).
    pub standby: bool,
}
impl Recovery {
    fn requires(&self, name: &str) -> bool {
        self.required_through
            .as_deref()
            .is_some_and(|last| is_segment(name) && name[..8] == last[..8] && name <= last)
    }
}

/// Who a caller of the archive socket runs for.
pub trait Callers: Send + Sync + 'static {
    /// The database that the process `pid` of uid `uid` speaks for; `None` for a uid that holds
    /// no database now, and for a process that is not where that database's holder runs.
    fn database_of(&self, uid: u32, pid: u32) -> Option<String>;
}
impl<M: crate::machine::Machine> Callers for M {
    fn database_of(&self, uid: u32, pid: u32) -> Option<String> {
        self.caller(uid, pid)
    }
}

/// What the agent knows of one database for its archive calls.
#[derive(Clone, Debug)]
pub struct Registration {
    pub database: Database,
    /// The database's own archive.
    pub store: Store,
    pub recovery: Option<Recovery>,
    pub upload_log: UploadLog,
}

struct Entry {
    registration: Registration,
    /// Held for the length of a call: a database has one at a time (plan 7.5 step 6). PostgreSQL's
    /// archiver and recovery ask one after the other, so a second call is a client that gave up
    /// on the first, or a process of the database that wants the node's slots.
    serial: tokio::sync::Mutex<()>,
    /// The same for the fetches of a standby, which archives what it receives while its recovery
    /// asks for more: each of the two has its own turn.
    fetching: tokio::sync::Mutex<()>,
    /// When the current run of failed archive calls began (Unix milliseconds).
    failing_since_ms: Mutex<Option<i64>>,
    fetch_status: Arc<FetchStatus>,
    /// The waits for room in a row that ended without it (`Server::room`).
    waits_in_vain: AtomicU32,
    retired: AtomicBool,
    cancelled: tokio::sync::Notify,
}
impl Entry {
    fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
        self.cancelled.notify_waiters();
    }
    async fn cancellation(&self) {
        // Registered before the flag is read: a retirement in between wakes it.
        let cancelled = self.cancelled.notified();
        tokio::pin!(cancelled);
        cancelled.as_mut().enable();
        if !self.retired.load(Ordering::SeqCst) {
            cancelled.await;
        }
    }
}
/// The registered databases by ID; the agent keeps it as the desired page says.
#[derive(Default)]
pub struct Table {
    entries: RwLock<HashMap<String, Arc<Entry>>>,
    /// Captured handlers can outlive synchronous removal (including an interrupted recovery).
    /// Weak references retain no completed registrations; the cleanup boundary drains live ones.
    retired: Mutex<HashMap<String, Vec<Weak<Entry>>>>,
}
impl Table {
    /// Called while holding entries.write(): a concurrent cleanup cannot miss the gap between
    /// removing a registration and recording its still-running handlers.
    fn retire(&self, entry: Arc<Entry>) {
        entry.retire();
        let mut retired = self.retired.lock().expect("retired table lock");
        retired.retain(|_, entries| {
            entries.retain(|entry| entry.strong_count() != 0);
            !entries.is_empty()
        });
        retired
            .entry(entry.registration.database.id.clone())
            .or_default()
            .push(Arc::downgrade(&entry));
    }
    /// Registers a database, replacing an earlier registration of it.
    pub fn set(&self, registration: Registration) -> Arc<FetchStatus> {
        let fetch_status = Arc::new(FetchStatus::default());
        let entry = Arc::new(Entry {
            registration,
            serial: tokio::sync::Mutex::new(()),
            fetching: tokio::sync::Mutex::new(()),
            failing_since_ms: Mutex::new(None),
            fetch_status: fetch_status.clone(),
            waits_in_vain: AtomicU32::new(0),
            retired: AtomicBool::new(false),
            cancelled: tokio::sync::Notify::new(),
        });
        let mut entries = self.entries.write().expect("table lock");
        if let Some(previous) = entries.insert(entry.registration.database.id.clone(), entry) {
            self.retire(previous);
        }
        fetch_status
    }
    pub fn remove(&self, database: &str) {
        let mut entries = self.entries.write().expect("table lock");
        if let Some(entry) = entries.remove(database) {
            self.retire(entry);
        }
    }
    /// Cancels all handlers of this runtime, including ones captured before removal and queued
    /// on a job semaphore, and waits until none can start another job. The caller must then stop
    /// extant transient job units before removing the volume: a dropped systemd-run client alone
    /// cannot prove its unit stopped. Callers serialize resource ownership across this boundary.
    pub async fn remove_and_drain(&self, database: &str) {
        self.remove(database);
        let entries: Vec<_> = {
            let retired = self.retired.lock().expect("retired table lock");
            retired
                .get(database)
                .into_iter()
                .flatten()
                .filter_map(Weak::upgrade)
                .collect()
        };
        for entry in &entries {
            // A late clone that has not acquired serial yet sees retired before invoking a job.
            let _drained = entry.serial.lock().await;
            let _fetched = entry.fetching.lock().await;
        }
        // Keep tracking until all waits finish: if this future is cancelled, a retry must still
        // find its active handlers. Remove only this snapshot, never a newer retirement.
        let mut retired = self.retired.lock().expect("retired table lock");
        if let Some(pending) = retired.get_mut(database) {
            pending.retain(|candidate| {
                candidate.upgrade().is_some_and(|candidate| {
                    !entries
                        .iter()
                        .any(|drained| Arc::ptr_eq(&candidate, drained))
                })
            });
            if pending.is_empty() {
                retired.remove(database);
            }
        }
    }
    fn get(&self, database: &str) -> Option<Arc<Entry>> {
        self.entries
            .read()
            .expect("table lock")
            .get(database)
            .cloned()
    }
    /// Whether `database` archives into `store` with `upload_log`, out of recovery: registered as
    /// that already, which a registration again would only start anew.
    pub fn archives(&self, database: &str, store: &Store, upload_log: &UploadLog) -> bool {
        self.get(database).is_some_and(|entry| {
            let registration = &entry.registration;
            registration.recovery.is_none()
                && registration.store == *store
                && registration.upload_log.path() == upload_log.path()
        })
    }
    /// Since when the archive calls of `database` fail, if they do.
    pub fn failing_since_ms(&self, database: &str) -> Option<i64> {
        self.entries
            .read()
            .expect("table lock")
            .values()
            .find(|entry| entry.registration.database.id == database)
            .and_then(|entry| *entry.failing_since_ms.lock().expect("failure lock"))
    }
}

pub struct Server {
    table: Arc<Table>,
    jobs: Arc<Jobs>,
    credentials: Arc<Credentials>,
    callers: Arc<dyn Callers>,
    bound: Duration,
    free_space: Arc<FreeSpace>,
    room_wait: Duration,
    /// The connections the socket holds at once, from all uids.
    connections: Arc<Semaphore>,
    /// The connections each uid holds; an entry is removed when its last connection ends.
    in_flight: Arc<Mutex<HashMap<u32, usize>>>,
}

/// One accepted connection's place on the socket: a global permit and a share of its uid, both
/// given back when the connection ends.
struct Admission {
    _permit: OwnedSemaphorePermit,
    uid: u32,
    in_flight: Arc<Mutex<HashMap<u32, usize>>>,
}
impl Drop for Admission {
    fn drop(&mut self) {
        let mut in_flight = self.in_flight.lock().expect("connection lock");
        if let Some(held) = in_flight.get_mut(&self.uid) {
            *held -= 1;
            if *held == 0 {
                in_flight.remove(&self.uid);
            }
        }
    }
}

/// Binds the archive socket, replacing the socket of an agent that is gone. Any local user may
/// connect: the kernel's report of the caller decides what a connection may do.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the archive socket path holds a file that is no socket",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    Ok(listener)
}

impl Server {
    pub fn new(
        table: Arc<Table>,
        jobs: Arc<Jobs>,
        credentials: Arc<Credentials>,
        callers: Arc<dyn Callers>,
    ) -> Self {
        Self {
            table,
            jobs,
            credentials,
            callers,
            bound: AGENT_BOUND,
            free_space: Arc::new(|path| FsUsage::of(path).ok().map(|usage| usage.available_bytes)),
            room_wait: ROOM_WAIT,
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            in_flight: Arc::default(),
        }
    }
    /// How long one call may take before the agent answers `failed`.
    pub fn with_bound(self, bound: Duration) -> Self {
        Self { bound, ..self }
    }
    #[cfg(test)]
    fn with_free_space(
        self,
        room_wait: Duration,
        free_space: impl Fn(&Path) -> Option<u64> + Send + Sync + 'static,
    ) -> Self {
        Self {
            free_space: Arc::new(free_space),
            room_wait,
            ..self
        }
    }
    /// Serves connections for ever. A connection beyond the socket's cap or its uid's share is
    /// closed at once, unread: a uid that floods the socket only refuses its own calls.
    pub async fn serve(self: Arc<Self>, listener: UnixListener) -> std::convert::Infallible {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let Ok(peer) = stream.peer_cred() else {
                        continue;
                    };
                    let Some(admission) = self.admit(peer.uid()) else {
                        continue;
                    };
                    let server = self.clone();
                    tokio::spawn(async move {
                        let _admission = admission;
                        server.handle(stream, peer).await
                    });
                }
                // A full descriptor table or an aborted connection passes.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }
    fn admit(&self, uid: u32) -> Option<Admission> {
        let permit = self.connections.clone().try_acquire_owned().ok()?;
        let mut in_flight = self.in_flight.lock().expect("connection lock");
        let held = in_flight.entry(uid).or_default();
        if *held >= MAX_CONNECTIONS_PER_UID {
            return None;
        }
        *held += 1;
        Some(Admission {
            _permit: permit,
            uid,
            in_flight: self.in_flight.clone(),
        })
    }
    async fn handle(&self, mut stream: UnixStream, peer: UCred) {
        let reply = match read_line(&mut stream).await {
            Some(line) => {
                let caller = peer
                    .pid()
                    .and_then(|pid| u32::try_from(pid).ok())
                    .and_then(|pid| self.callers.database_of(peer.uid(), pid));
                match caller {
                    Some(database) => self.answer(&database, &line).await,
                    None => Reply::Failed(Some("peer_unknown")),
                }
            }
            None => Reply::Failed(Some("bad_request")),
        };
        let _ = tokio::time::timeout(READ_BOUND, async {
            stream.write_all(&reply.encode()).await?;
            stream.shutdown().await
        })
        .await;
    }
    async fn answer(&self, database: &str, line: &[u8]) -> Reply {
        let deadline = Instant::now() + self.bound;
        let Some(entry) = self.table.get(database) else {
            return Reply::Failed(Some("unknown_database"));
        };
        let Ok(request) = Request::decode(line) else {
            return Reply::Failed(Some("bad_request"));
        };
        // Not waited for: a waiting call would hold a connection for as long, and PostgreSQL asks
        // again.
        let turn = match request {
            Request::Fetch { .. } => &entry.fetching,
            Request::Archive { .. } => &entry.serial,
        };
        let Ok(_call) = turn.try_lock() else {
            return Reply::Failed(Some("agent_busy"));
        };
        if entry.retired.load(Ordering::SeqCst) {
            return Reply::Failed(Some("registration_retired"));
        }
        tokio::select! {
            biased;
            () = entry.cancellation() => Reply::Failed(Some("registration_retired")),
            reply = async {
                match request {
                    Request::Archive { name } => self.archive(&entry, &name, deadline).await,
                    Request::Fetch { name, destination } => {
                        let reply = self.fetch(&entry, &name, &destination, deadline).await;
                        entry.fetch_status.answered(reply);
                        reply
                    }
                }
            } => reply,
        }
    }
    /// `ok` once barman has exited 0, which is after R2 holds the object, and the upload log holds
    /// the segment on disk.
    async fn archive(&self, entry: &Entry, name: &str, deadline: Instant) -> Reply {
        let registration = &entry.registration;
        // A scratch verifier only reads its pinned source. Refuse a PUT locally even if a
        // PostgreSQL setting or an unexpected client attempts the archive protocol.
        if registration.store.scope.access != crate::credentials::Access::ReadWrite {
            return Reply::Failed(Some("archive_read_only"));
        }
        let credential = match self
            .credentials
            .get(&registration.store.scope, unix_seconds())
        {
            Ok(credential) => credential,
            Err(reason) => return entry.failed(reason),
        };
        // Refuse a symlink or special file planted by a tenant inside pg_wal before spawning
        // barman-cloud-wal-archive (which runs with network access and R2 credentials).
        let wal_ok =
            super::safe_fs::open_dir_root_nofollow(&registration.database.data_directory())
                .and_then(|data| super::safe_fs::open_dir_child_same_dev(&data, "pg_wal"))
                .and_then(|wal| super::safe_fs::stat_regular_same_dev(&wal, name))
                .is_ok();
        if !wal_ok {
            return entry.failed("unsafe_wal_path");
        }
        let job = Job::wal_archive(
            &registration.store,
            &registration.database,
            name,
            self.bound,
        );
        let outcome = match self
            .jobs
            .run(&registration.database, &job, &credential, Some(deadline))
            .await
        {
            Ok(outcome) => outcome,
            // Waiting for a slot is no fault of R2.
            Err(Busy) => return Reply::Failed(Some("agent_busy")),
        };
        if !outcome.succeeded() {
            log_failed_job(
                "archive_failed",
                &registration.database.id,
                name,
                &outcome,
                &credential,
            );
            return entry.failed(if outcome.exit == Exit::TimedOut {
                "upload_timeout"
            } else {
                "upload_failed"
            });
        }
        if registration.upload_log.append(name).await.is_err() {
            log_failed_job(
                "archive_log_failed",
                &registration.database.id,
                name,
                &outcome,
                &credential,
            );
            return entry.failed("upload_log_failed");
        }
        *entry.failing_since_ms.lock().expect("failure lock") = None;
        Reply::Ok
    }
    /// `ok` once the file is at `destination`; `missing` only when barman says the object is not
    /// in the archive, and no segment the recovery requires is absent.
    async fn fetch(
        &self,
        entry: &Entry,
        name: &str,
        destination: &str,
        deadline: Instant,
    ) -> Reply {
        let registration = &entry.registration;
        let Some(recovery) = &registration.recovery else {
            return Reply::Failed(Some("not_recovering"));
        };
        let credential = match self.credentials.get(&recovery.source.scope, unix_seconds()) {
            Ok(credential) => credential,
            Err(reason) => return Reply::Failed(Some(reason)),
        };
        let target = registration.database.data_directory().join(destination);
        // A segment of the wrong size came out of the spool, where a prefetch that failed left it
        // (see `Recovery::segment_bytes`): it is fetched once more, without prefetch, and barman
        // replaces what it delivered.
        let available = self.room(entry, recovery, name).await;
        for prefetch in [wal_prefetch(available, recovery.segment_bytes), 0] {
            let job = Job::wal_fetch(
                &recovery.source,
                &recovery.spool,
                name,
                &target,
                prefetch,
                self.bound,
            );
            let outcome = match self
                .jobs
                .run(&registration.database, &job, &credential, Some(deadline))
                .await
            {
                Ok(outcome) => outcome,
                Err(Busy) => return Reply::Failed(Some("agent_busy")),
            };
            let fetched_stat = if outcome.succeeded() {
                stat_relative_regular(&registration.database.data_directory(), destination).ok()
            } else {
                None
            };
            let Some(stat) = fetched_stat else {
                return fetch_failed(recovery, registration, name, &outcome, &credential);
            };
            let whole = !is_segment(name) || stat.st_size as u64 == recovery.segment_bytes;
            if whole {
                return Reply::Ok;
            }
            // The second fetch replaces the file: the agent runs as root and deletes nothing in
            // a directory its database's user can rearrange.
        }
        Reply::Failed(Some("fetch_wrong_size"))
    }
    /// The free bytes of the volume, once a segment of a restore has room there or after
    /// `ROOM_WAIT`.
    ///
    /// Replayed WAL stays in `pg_wal` until a restartpoint has passed it. The restartpoint is
    /// written at the write limit of the class, and the fetch jobs have the faster limit of their
    /// slice, so a restore served as fast as R2 gives fills its volume with WAL that the running
    /// restartpoint is about to free. The wait gives it the time, before the call takes a job slot.
    async fn room(&self, entry: &Entry, recovery: &Recovery, name: &str) -> u64 {
        let database = &entry.registration.database;
        let read = || (self.free_space)(&database.data_directory());
        let needed = FETCH_ROOM * recovery.segment_bytes;
        // Space that cannot be read is no reason to wait.
        let full = |free: Option<u64>| free.is_some_and(|bytes| bytes < needed);
        let mut free = read();
        if !full(free) {
            entry.waits_in_vain.store(0, Ordering::SeqCst);
        } else if is_segment(name)
            && !recovery.standby
            && entry.waits_in_vain.load(Ordering::SeqCst) < WAITS_IN_VAIN
        {
            let started = Instant::now();
            while full(free) && started.elapsed() < self.room_wait {
                tokio::time::sleep(ROOM_POLL).await;
                free = read();
            }
            if full(free) {
                entry.waits_in_vain.fetch_add(1, Ordering::SeqCst);
            } else {
                entry.waits_in_vain.store(0, Ordering::SeqCst);
            }
            crate::timing::emit_event(json!({
                "event": "fetch_waited_for_room",
                "database_id": database.id,
                "waited_ms": started.elapsed().as_millis() as u64,
                "available_bytes": free,
                "in_vain": entry.waits_in_vain.load(Ordering::SeqCst),
            }));
        }
        free.unwrap_or(0)
    }
}

/// Stats a relative path below `data_directory` without following symlinks on any component.
fn stat_relative_regular(data_directory: &Path, relative: &str) -> std::io::Result<libc::stat> {
    let mut parts = relative.split('/').peekable();
    let mut dir = super::safe_fs::open_dir_root_nofollow(data_directory)?;
    while let Some(part) = parts.next() {
        if parts.peek().is_some() {
            dir = super::safe_fs::open_dir_child_same_dev(&dir, part)?;
        } else {
            return super::safe_fs::stat_regular_same_dev(&dir, part);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "empty relative path",
    ))
}

/// The answer to a fetch that did not deliver the file.
fn fetch_failed(
    recovery: &Recovery,
    registration: &Registration,
    name: &str,
    outcome: &Outcome,
    credential: &Credential,
) -> Reply {
    // barman 3.20 exits 1 with "does not exist" for an object R2 reports absent; every other
    // failure (an expired credential, a refused or lost connection) has another status.
    if outcome.exit == Exit::Code(1) && outcome.stderr.contains("does not exist") {
        return if recovery.requires(name) {
            Reply::Failed(Some("segment_missing"))
        } else {
            Reply::Missing
        };
    }
    log_failed_job(
        "fetch_failed",
        &registration.database.id,
        name,
        outcome,
        credential,
    );
    Reply::Failed(Some(if outcome.exit == Exit::TimedOut {
        "fetch_timeout"
    } else {
        "fetch_failed"
    }))
}

impl Entry {
    fn failed(&self, reason: &'static str) -> Reply {
        self.failing_since_ms
            .lock()
            .expect("failure lock")
            .get_or_insert_with(|| unix_seconds() as i64 * 1000);
        Reply::Failed(Some(reason))
    }
}

pub(crate) fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// One request line, without its newline; `None` for a client that is too slow, closes early or
/// sends more than a request can be.
async fn read_line(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let read = async {
        let mut line = Vec::new();
        let mut chunk = [0u8; 64];
        loop {
            let read = stream
                .read(&mut chunk)
                .await
                .ok()
                .filter(|read| *read > 0)?;
            line.extend_from_slice(&chunk[..read]);
            if let Some(end) = line.iter().position(|byte| *byte == b'\n') {
                line.truncate(end);
                return Some(line);
            }
            if line.len() >= MAX_LINE_BYTES {
                // Read what is already sent, so that the answer is not lost to a reset.
                while stream.try_read(&mut chunk).is_ok_and(|read| read > 0) {}
                return None;
            }
        }
    };
    tokio::time::timeout(READ_BOUND, read).await.ok().flatten()
}

/// Writes the line of the agent's log about a failed job.
pub(crate) fn log_failed_job(
    event: &str,
    database_id: &str,
    name: &str,
    outcome: &Outcome,
    credential: &Credential,
) {
    crate::timing::emit_event(failed_job_line(
        event,
        database_id,
        name,
        outcome,
        credential,
    ));
}

/// The line of the agent's log about a failed job. The command's stderr is cut short and holds no
/// part of the credential.
pub(crate) fn failed_job_line(
    event: &str,
    database_id: &str,
    name: &str,
    outcome: &Outcome,
    credential: &Credential,
) -> Value {
    let stderr = credential.scrub(&outcome.stderr);
    let start = stderr.len().saturating_sub(LOGGED_STDERR);
    let start = (start..=stderr.len())
        .find(|at| stderr.is_char_boundary(*at))
        .unwrap_or(stderr.len());
    json!({
        "event": event,
        "database_id": database_id,
        "file": name,
        "exit": outcome.exit.token(),
        "elapsed_ms": outcome.elapsed.as_millis() as u64,
        "stderr": &stderr[start..],
        "at_ms": unix_seconds() * 1000,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        archive::test_support::{
            ARCHIVE, DATABASE, Node, SEGMENT, SEGMENT_BYTES, SOURCE, TestCallers, credential,
            directory, now, store,
        },
        credentials::{Access, Credential},
    };
    use std::sync::atomic::AtomicU64;

    #[tokio::test]
    async fn a_read_only_verification_registration_never_attempts_an_archive_upload() {
        let node = Node::start("verification-read-only", AGENT_BOUND).await;
        let original = node.table.get(DATABASE).unwrap();
        let mut registration = original.registration.clone();
        registration.store = store(ARCHIVE, Access::ReadOnly);
        registration.recovery = Some(node.recovery(None));
        node.table.set(registration);

        assert_eq!(node.archive(SEGMENT).await, "failed archive_read_only\n");
        assert!(!node.fixture.object(ARCHIVE, SEGMENT).exists());
        assert!(node.log().entries().unwrap().is_empty());
        assert!(!node.fixture.store_directory().join("key-id").exists());
    }

    #[tokio::test]
    async fn retiring_a_verifier_drains_queued_fetches_before_native_cleanup_can_finish() {
        use super::super::job::Limits;
        let node = Node::start("drain", AGENT_BOUND).await;
        node.fixture
            .put_object(SOURCE, SEGMENT, &vec![7u8; SEGMENT_BYTES as usize]);
        let release = node.root.join("release");
        let began = node.root.join("began");
        node.fixture.install(
            "barman-cloud-wal-archive",
            format!(
                "#!/bin/sh\ntouch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.05; done\n",
                began.display(),
                release.display(),
            ),
        );
        let jobs = Arc::new(Jobs::new(
            node.fixture.runner(),
            Limits {
                wal_jobs: 1,
                ..Limits::default()
            },
        ));
        let blocker = tokio::spawn({
            let jobs = jobs.clone();
            let mut db = node
                .table
                .get(DATABASE)
                .unwrap()
                .registration
                .database
                .clone();
            db.id = "bbbbbbbbbbbbbbbbbbbb".into();
            async move {
                let job = Job::wal_archive(
                    &store(ARCHIVE, Access::ReadWrite),
                    &db,
                    SEGMENT,
                    Duration::from_secs(15),
                );
                jobs.run(&db, &job, &credential(), None).await.unwrap()
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !began.exists() {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        node.register(Some(node.recovery(Some(SEGMENT))));
        let entry = node.table.get(DATABASE).unwrap();
        let server = Arc::new(Server::new(
            node.table.clone(),
            jobs.clone(),
            node.credentials.clone(),
            Arc::new(TestCallers(node.uid)),
        ));
        let fetch = tokio::spawn(async move {
            server
                .answer(
                    DATABASE,
                    format!("pgcf-archive/1 fetch {SEGMENT} pg_wal/RECOVERYXLOG").as_bytes(),
                )
                .await
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while entry.fetching.try_lock().is_ok() {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Verifier drop removes its registration; native cleanup sees no running fetch unit
        // because this request is still queued behind another database's WAL slot.
        node.table.remove(DATABASE);
        tokio::time::timeout(
            Duration::from_secs(5),
            node.table.remove_and_drain(DATABASE),
        )
        .await
        .unwrap();
        jobs.stop_earlier(DATABASE, super::super::job::Kind::WalFetch)
            .await
            .unwrap();
        std::fs::write(release, "release").unwrap();
        assert!(blocker.await.unwrap().succeeded());
        assert_eq!(
            fetch.await.unwrap(),
            Reply::Failed(Some("registration_retired"))
        );
        assert!(!node.volume().join("data/pg_wal/RECOVERYXLOG").exists());
    }

    #[tokio::test]
    async fn an_interrupted_handler_drain_keeps_its_pending_handlers_for_the_next_cleanup() {
        let node = Node::start("drain-again", AGENT_BOUND).await;
        let entry = node.table.get(DATABASE).unwrap();
        let active = entry.serial.lock().await;
        assert!(
            tokio::time::timeout(
                Duration::from_millis(10),
                node.table.remove_and_drain(DATABASE),
            )
            .await
            .is_err()
        );
        // Dropping a drain does not establish that the captured handler stopped. The retry
        // still has to wait for it before acknowledging any physical-resource cleanup.
        assert!(
            tokio::time::timeout(
                Duration::from_millis(10),
                node.table.remove_and_drain(DATABASE),
            )
            .await
            .is_err()
        );
        drop(active);
        node.table.remove_and_drain(DATABASE).await;
    }

    #[tokio::test]
    async fn recovery_fetch_facts_belong_to_one_registration_and_never_to_archive_uploads() {
        let node = Node::start("fetch-status-scope", AGENT_BOUND).await;
        node.register(Some(node.recovery(None)));
        let old = node.table.get(DATABASE).unwrap();
        let current = node.table.set(old.registration.clone());
        // An earlier attempt completes after its replacement was installed.
        old.fetch_status
            .answered(Reply::Failed(Some("fetch_timeout")));
        assert_eq!(old.fetch_status.failure(), Some(FetchFailure::TimedOut));
        assert_eq!(current.failure(), None);
        let entry = node.table.get(DATABASE).unwrap();
        entry.failed("upload_timeout");
        assert_eq!(
            current.failure(),
            None,
            "upload failure is not a recovery fetch"
        );
        current.answered(Reply::Failed(Some("fetch_failed")));
        assert_eq!(current.failure(), Some(FetchFailure::Unavailable));
        current.answered(Reply::Missing);
        assert_eq!(
            current.failure(),
            None,
            "confirmed end is not an unavailable archive"
        );
        current.answered(Reply::Failed(Some("fetch_timeout")));
        current.answered(Reply::Ok);
        assert_eq!(
            current.failure(),
            None,
            "a later successful fetch replaces a transient error"
        );
        current.answered(Reply::Failed(Some("segment_missing")));
        assert_eq!(
            current.failure(),
            Some(FetchFailure::Unavailable),
            "a hole in the required archive is unavailable, not an unreachable PITR point"
        );
    }

    #[tokio::test]
    async fn ok_comes_only_after_the_object_is_in_the_bucket_and_the_segment_in_the_log() {
        let node = Node::start("durable", AGENT_BOUND).await;
        node.fixture.set("delay", "0.4");
        let object = node.fixture.object(ARCHIVE, SEGMENT);
        // While the upload runs, nothing is answered, and nothing is in the log.
        let asking = node.archive(SEGMENT);
        let watching = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            (object.exists(), node.log().contains(SEGMENT).unwrap())
        };
        let started = std::time::Instant::now();
        let (answer, during) = tokio::join!(asking, watching);
        assert_eq!(answer, "ok\n");
        assert_eq!(during, (false, false));
        assert!(started.elapsed() >= Duration::from_millis(400));
        // At the answer, both are there: the object whole, the log entry fsynced.
        assert!(std::fs::metadata(&object).unwrap().len() > 0);
        assert_eq!(node.log().entries().unwrap(), [SEGMENT]);
        assert_eq!(node.fixture.key_id().as_deref(), Some("fixturekeyid"));
        assert_eq!(node.table.failing_since_ms("abcdefghijklmnopqrst"), None);
    }

    #[tokio::test]
    async fn a_failed_upload_is_failed_leaves_no_log_entry_and_is_remembered_until_it_works() {
        let node = Node::start("failed", AGENT_BOUND).await;
        node.fixture.set("fail", "");
        assert_eq!(node.archive(SEGMENT).await, "failed upload_failed\n");
        assert!(node.log().entries().unwrap().is_empty());
        assert!(!node.fixture.object(ARCHIVE, SEGMENT).exists());
        let since = node.table.failing_since_ms("abcdefghijklmnopqrst").unwrap();
        assert!((since - now() as i64 * 1000).abs() < 5_000);
        // The second failure does not move the start of the run.
        assert_eq!(node.archive(SEGMENT).await, "failed upload_failed\n");
        assert_eq!(
            node.table.failing_since_ms("abcdefghijklmnopqrst"),
            Some(since)
        );
        node.fixture.clear("fail");
        assert_eq!(node.archive(SEGMENT).await, "ok\n");
        assert_eq!(node.table.failing_since_ms("abcdefghijklmnopqrst"), None);
        assert_eq!(node.log().entries().unwrap(), [SEGMENT]);
    }

    #[tokio::test]
    async fn an_upload_over_the_bound_is_failed_and_never_logged() {
        let node = Node::start("bound", Duration::from_millis(300)).await;
        // The unit's own bound is whole seconds, so it ends at one second, before the upload.
        node.fixture.set("delay", "1.5");
        assert_eq!(node.archive(SEGMENT).await, "failed upload_timeout\n");
        tokio::time::sleep(Duration::from_millis(1700)).await;
        assert!(!node.fixture.object(ARCHIVE, SEGMENT).exists());
        assert!(node.log().entries().unwrap().is_empty());
    }

    #[tokio::test]
    async fn calls_that_cannot_finish_in_time_are_all_failed_and_none_logged() {
        let node = Node::start("busy", Duration::from_millis(300)).await;
        node.fixture.set("delay", "1.5");
        // One call runs out of time; the database's other calls are refused while it runs.
        let calls = futures_util::future::join_all((0..3).map(|_| node.archive(SEGMENT))).await;
        for answer in &calls {
            assert!(
                answer == "failed upload_timeout\n" || answer == "failed agent_busy\n",
                "{answer:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(1700)).await;
        assert!(node.log().entries().unwrap().is_empty());
        assert!(!node.fixture.object(ARCHIVE, SEGMENT).exists());
    }

    #[tokio::test]
    async fn a_database_has_one_call_at_a_time_and_cannot_take_the_slots_of_the_others() {
        use crate::archive::job::{Database, Jobs, Limits};
        let node = Node::start("serial", AGENT_BOUND).await;
        // A second database of the node, with its own user, volume and archive.
        let neighbour_archive =
            "s3://pgcf-eu/eu-dev/zyxwvutsrqponmlkjihg/g1-op_eeeeeeeeeeeeeeeeeeee";
        let neighbour_volume = directory("neighbour");
        std::fs::create_dir_all(neighbour_volume.join("data/pg_wal")).unwrap();
        std::fs::write(
            neighbour_volume.join("data/pg_wal").join(SEGMENT),
            vec![5u8; 2048],
        )
        .unwrap();
        let neighbour_store = store(neighbour_archive, Access::ReadWrite);
        node.credentials
            .hold(neighbour_store.scope.clone(), credential());
        let neighbour = "zyxwvutsrqponmlkjihg";
        node.table.set(Registration {
            database: Database {
                id: "zyxwvutsrqponmlkjihg".into(),
                user: "pgcf-zyxwvutsrqponmlkjihg".into(),
                volume: neighbour_volume.clone(),
                device: "/dev/mapper/pgcf-db_zyxwvutsrqponmlkjihg_g1".into(),
                socket_directory: neighbour_volume.join("socket"),
            },
            store: neighbour_store,
            recovery: None,
            upload_log: UploadLog::new(neighbour_volume.join("uploads")),
        });
        std::fs::write(
            node.volume().join("data/pg_wal/000000010000000000000002"),
            vec![6u8; 2048],
        )
        .unwrap();
        let jobs = Arc::new(Jobs::new(
            node.fixture.runner().with_grace(Duration::ZERO),
            Limits::default(),
        ));
        let server = Server::new(
            node.table.clone(),
            jobs,
            node.credentials.clone(),
            Arc::new(TestCallers(node.uid)),
        );
        node.fixture.set("delay", "1");
        let archive = async |database: &str, name: String| {
            server
                .answer(
                    database,
                    format!("pgcf-archive/1 archive {name}").as_bytes(),
                )
                .await
        };
        let first = archive(DATABASE, SEGMENT.into());
        let others = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let started = std::time::Instant::now();
            // More calls of the same database, from any connection, are refused at once ...
            let again = futures_util::future::join_all(
                (2..5).map(|n| archive(DATABASE, format!("00000001000000000000000{n}"))),
            )
            .await;
            let refused_in = started.elapsed();
            // ... and take no slot from the database next to it.
            let neighbour = archive(neighbour, SEGMENT.into()).await;
            (again, refused_in, neighbour)
        };
        let (first, (again, refused_in, neighbour)) = tokio::join!(first, others);
        assert_eq!(first, Reply::Ok);
        assert_eq!(again, [Reply::Failed(Some("agent_busy")); 3]);
        assert!(refused_in < Duration::from_millis(150), "{refused_in:?}");
        assert_eq!(neighbour, Reply::Ok);
        // Two uploads ran, side by side: the first and the neighbour's. Nothing else ran.
        let seen = node.fixture.concurrency();
        assert_eq!((seen.len(), seen.into_iter().max()), (2, Some(2)));
        assert_eq!(node.log().entries().unwrap(), [SEGMENT]);
        // Once the call is over the database can ask again.
        assert_eq!(
            archive(DATABASE, "000000010000000000000002".into()).await,
            Reply::Ok
        );
    }

    #[tokio::test]
    async fn a_uid_past_its_share_of_connections_is_closed_at_once_and_its_silent_client_frees_it()
    {
        let node = Node::start("connection-share", AGENT_BOUND).await;
        // Clients that send nothing hold the uid's whole share until they close.
        let mut silent = Vec::new();
        for _ in 0..MAX_CONNECTIONS_PER_UID {
            silent.push(UnixStream::connect(&node.socket).await.unwrap());
        }
        // The next connection of that uid is closed at once: no answer, and no wait for the bound.
        let mut refused = UnixStream::connect(&node.socket).await.unwrap();
        let mut answer = String::new();
        tokio::time::timeout(Duration::from_secs(1), refused.read_to_string(&mut answer))
            .await
            .expect("a refused connection is closed within a second")
            .unwrap();
        assert_eq!(answer, "");
        // Once one silent client has gone, a well-formed request is answered.
        silent.remove(0);
        let answered = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let answer = node
                    .ask("pgcf-archive/1 delete 000000010000000000000001\n")
                    .await;
                if !answer.is_empty() {
                    return answer;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the uid has its share back within a second");
        assert_eq!(answered, "failed bad_request\n");
    }

    #[tokio::test]
    async fn callers_the_agent_does_not_know_and_lines_it_does_not_understand_get_failed() {
        let node = Node::start("callers", AGENT_BOUND).await;
        assert_eq!(
            node.ask("pgcf-archive/1 delete 000000010000000000000001\n")
                .await,
            "failed bad_request\n"
        );
        assert_eq!(
            node.ask("pgcf-archive/1 archive ../../etc/passwd\n").await,
            "failed bad_request\n"
        );
        let long = format!("pgcf-archive/1 archive {}\n", "0".repeat(300));
        assert_eq!(node.ask(&long).await, "failed bad_request\n");
        node.table.remove(DATABASE);
        assert_eq!(node.archive(SEGMENT).await, "failed unknown_database\n");
        assert_eq!(node.fixture.key_id(), None);
    }

    #[tokio::test]
    async fn archiving_a_symlinked_wal_segment_is_refused_before_starting_barman() {
        let node = Node::start("wal-symlink", AGENT_BOUND).await;
        let outside = directory("wal-symlink-outside").join("secret");
        std::fs::write(&outside, b"host-secret").unwrap();
        let wal = node.volume().join("data/pg_wal").join(SEGMENT);
        std::fs::remove_file(&wal).unwrap();
        std::os::unix::fs::symlink(&outside, &wal).unwrap();
        assert_eq!(node.archive(SEGMENT).await, "failed unsafe_wal_path\n");
        assert_eq!(node.fixture.key_id(), None, "no job ran");
        assert!(node.log().entries().unwrap().is_empty());
    }

    /// A caller that holds no database now (a slot's uid before its bind or after its stop, or a
    /// process outside the holder's cgroup) is told so, whatever it asks, and starts no job.
    #[tokio::test]
    async fn a_caller_that_holds_no_database_is_unknown_and_starts_no_job() {
        let node = Node::start("peer-unknown", AGENT_BOUND).await;
        let jobs = Arc::new(Jobs::new(
            node.fixture.runner().with_grace(Duration::ZERO),
            crate::archive::job::Limits::default(),
        ));
        // The machine knows no caller of this uid.
        let server = Arc::new(Server::new(
            node.table.clone(),
            jobs,
            node.credentials.clone(),
            Arc::new(TestCallers(node.uid.wrapping_add(1))),
        ));
        let (near, mut far) = tokio::net::UnixStream::pair().unwrap();
        let peer = near.peer_cred().unwrap();
        let handling = tokio::spawn({
            let server = server.clone();
            async move { server.handle(near, peer).await }
        });
        far.write_all(format!("pgcf-archive/1 archive {SEGMENT}\n").as_bytes())
            .await
            .unwrap();
        let mut answer = String::new();
        far.read_to_string(&mut answer).await.unwrap();
        handling.await.unwrap();
        assert_eq!(answer, "failed peer_unknown\n");
        assert_eq!(node.fixture.key_id(), None, "no job ran");
        assert!(node.log().entries().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_expired_credential_fails_at_once_and_starts_no_job() {
        let node = Node::start("expired", AGENT_BOUND).await;
        let expired =
            Credential::delivered("fixturekeyid", "fixturesecret", "fixturetoken", 2).unwrap();
        node.credentials
            .hold(store(ARCHIVE, Access::ReadWrite).scope, expired);
        assert_eq!(node.archive(SEGMENT).await, "failed credential_expired\n");
        assert_eq!(node.fixture.key_id(), None);
        assert!(
            node.table
                .failing_since_ms("abcdefghijklmnopqrst")
                .is_some()
        );
        // Renewal repairs it without a restart.
        node.credentials
            .hold(store(ARCHIVE, Access::ReadWrite).scope, credential());
        assert_eq!(node.archive(SEGMENT).await, "ok\n");
    }

    #[tokio::test]
    async fn a_fetch_places_the_file_where_postgresql_asked_and_says_missing_only_for_an_absent_object()
     {
        let node = Node::start("fetch", AGENT_BOUND).await;
        // A database that is not recovering has no archive to read from.
        assert_eq!(node.fetch(SEGMENT).await, "failed not_recovering\n");
        node.register(Some(node.recovery(None)));
        let segment = vec![3u8; SEGMENT_BYTES as usize];
        node.fixture.put_object(SOURCE, SEGMENT, &segment);
        assert_eq!(node.fetch(SEGMENT).await, "ok\n");
        assert!(std::fs::read(node.volume().join("data/pg_wal/RECOVERYXLOG")).unwrap() == segment);
        // The fetch reads the source with its own spool, in this operation's directory.
        assert_eq!(
            node.fixture.spool_directories(),
            [node
                .volume()
                .join("spool-op_cccccccccccccccccccc")
                .display()
                .to_string()]
        );
        assert_eq!(node.fetch("000000010000000000000002").await, "missing\n");
        // A broken archive is no end of WAL: the recovery must fail, not stop early.
        node.fixture.set("fetch-fail", "");
        assert_eq!(node.fetch(SEGMENT).await, "failed fetch_failed\n");
        assert_eq!(
            node.fetch("000000010000000000000002").await,
            "failed fetch_failed\n"
        );
    }

    #[tokio::test]
    async fn the_end_of_the_archive_is_missing_even_when_barman_says_so_near_the_bound() {
        // A call that waited for its slot is left little time to run in; barman's answer for an
        // absent object comes late in it, and is no timeout.
        let node = Node::start("late", Duration::from_secs(4)).await;
        node.register(Some(node.recovery(None)));
        node.fixture.set("delay", "3");
        let started = std::time::Instant::now();
        assert_eq!(node.fetch("000000010000000000000002").await, "missing\n");
        assert!(started.elapsed() >= Duration::from_secs(3));
    }

    #[tokio::test]
    async fn a_cut_off_prefetch_is_fetched_again_and_a_cut_off_archive_is_a_failure() {
        let node = Node::start("short", AGENT_BOUND).await;
        node.register(Some(node.recovery(None)));
        let whole = vec![4u8; SEGMENT_BYTES as usize];
        node.fixture.put_object(SOURCE, SEGMENT, &whole);
        // The prefetch of an earlier call was cut off by an R2 error, and barman exited 0 all
        // the same; the next call delivers what is in the spool.
        let spool = node.volume().join("spool-op_cccccccccccccccccccc");
        std::fs::create_dir_all(&spool).unwrap();
        std::fs::write(spool.join(SEGMENT), &whole[..700]).unwrap();
        let destination = node.volume().join("data/pg_wal/RECOVERYXLOG");
        assert_eq!(node.fetch(SEGMENT).await, "ok\n");
        assert!(std::fs::read(&destination).unwrap() == whole);
        assert!(!spool.join(SEGMENT).exists());
        // The second try asked for no prefetch, so that nothing can cut it off again.
        assert_eq!(node.fixture.prefetches(), [4, 0]);
        // An archive whose object itself is cut off cannot be answered ok.
        let second = "000000010000000000000002";
        node.fixture.put_object(SOURCE, second, &whole[..100]);
        assert_eq!(node.fetch(second).await, "failed fetch_wrong_size\n");
        // Only a segment has the size of one: a history file, a partial or backup history file
        // are as long as they are.
        node.fixture
            .put_object(SOURCE, "00000002.history", b"1\t0/3000000\tx\n");
        assert_eq!(node.fetch("00000002.history").await, "ok\n");
    }

    /// Replayed WAL stays on the volume until a restartpoint has passed it, and a restartpoint is
    /// written at the rate of the class. A recovery served as fast as R2 gives filled the 500 MB
    /// class with it (2026-12-27: 455 of 500 MiB in use seconds before its fetch failed).
    #[tokio::test]
    async fn a_fetch_into_a_full_volume_waits_for_the_restartpoint_that_frees_it() {
        let node = Node::start("room", AGENT_BOUND).await;
        node.fixture
            .put_object(SOURCE, SEGMENT, &vec![7u8; SEGMENT_BYTES as usize]);
        node.register(Some(node.recovery(None)));
        let volume = Volume::with(FETCH_ROOM * SEGMENT_BYTES - 1);
        let server = server_with_room(&node, ROOM_WAIT, &volume);
        let fetch = tokio::spawn(async move { fetch_segment(&server).await });
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            node.fixture.prefetches().is_empty(),
            "a segment was written into a volume without room"
        );
        volume
            .free
            .store(FETCH_ROOM * SEGMENT_BYTES, Ordering::SeqCst);
        assert_eq!(fetch.await.unwrap(), Reply::Ok);
        assert_eq!(node.fixture.prefetches(), [0]);
    }

    /// A volume that is full of data gets no room from a restartpoint: after three waits in a row
    /// without room its restore is served at once, until the volume has had room again. A standby
    /// never waits: the 60 s of its promotion would run out.
    #[tokio::test]
    async fn only_a_restore_waits_for_room_and_at_most_three_times_in_a_row() {
        let node = Node::start("no-room", AGENT_BOUND).await;
        node.fixture
            .put_object(SOURCE, SEGMENT, &vec![7u8; SEGMENT_BYTES as usize]);
        node.register(Some(node.recovery(None)));
        let volume = Volume::with(0);
        let server = server_with_room(&node, ROOM_POLL, &volume);
        let mut waited = Vec::new();
        for segments in [1, 1, 1, 1, FETCH_ROOM, 1] {
            volume
                .free
                .store(segments * SEGMENT_BYTES, Ordering::SeqCst);
            waited.push(volume.waited(&server).await);
        }
        assert_eq!(waited, [true, true, true, false, false, true]);
        node.register(Some(Recovery {
            standby: true,
            ..node.recovery(None)
        }));
        assert!(!volume.waited(&server).await, "a standby waited");
    }

    /// The volume of the node's database, as the server sees it.
    struct Volume {
        free: AtomicU64,
        reads: AtomicU64,
    }
    impl Volume {
        fn with(free: u64) -> Arc<Self> {
            Arc::new(Self {
                free: AtomicU64::new(free),
                reads: AtomicU64::new(0),
            })
        }
        /// Fetches one segment, and whether that waited: a fetch that waits reads the space again.
        async fn waited(&self, server: &Server) -> bool {
            let before = self.reads.load(Ordering::SeqCst);
            assert_eq!(fetch_segment(server).await, Reply::Ok);
            self.reads.load(Ordering::SeqCst) - before > 1
        }
    }
    fn server_with_room(node: &Node, room_wait: Duration, volume: &Arc<Volume>) -> Server {
        let volume = volume.clone();
        Server::new(
            node.table.clone(),
            node.jobs.clone(),
            node.credentials.clone(),
            Arc::new(TestCallers(node.uid)),
        )
        .with_free_space(room_wait, move |_| {
            volume.reads.fetch_add(1, Ordering::SeqCst);
            Some(volume.free.load(Ordering::SeqCst))
        })
    }
    async fn fetch_segment(server: &Server) -> Reply {
        let line = format!("pgcf-archive/1 fetch {SEGMENT} pg_wal/RECOVERYXLOG");
        server.answer(DATABASE, line.as_bytes()).await
    }

    #[tokio::test]
    async fn a_move_target_is_never_told_the_archive_ends_before_the_sources_last_segment() {
        let node = Node::start("move", AGENT_BOUND).await;
        node.register(Some(node.recovery(Some("000000020000000000000005"))));
        // Absent segments of the source's last timeline, up to its last archived segment.
        for name in ["000000020000000000000003", "000000020000000000000005"] {
            assert_eq!(node.fetch(name).await, "failed segment_missing\n", "{name}");
        }
        // Beyond it, and in other files, absence is where the archive ends.
        for name in [
            "000000020000000000000006",
            "000000020000000000000005.partial",
            "00000003.history",
            "000000030000000000000001",
        ] {
            assert_eq!(node.fetch(name).await, "missing\n", "{name}");
        }
    }

    #[test]
    fn the_required_segments_are_those_of_the_last_timeline_through_the_last_archived() {
        let node_recovery = |through: Option<&str>| Recovery {
            source: store(SOURCE, Access::ReadOnly),
            spool: PathBuf::from("/spool"),
            required_through: through.map(Into::into),
            segment_bytes: SEGMENT_BYTES,
            standby: false,
        };
        let recovery = node_recovery(Some("000000020000000000000005"));
        assert!(recovery.requires("000000020000000000000001"));
        assert!(recovery.requires("000000020000000000000005"));
        assert!(!recovery.requires("000000020000000000000006"));
        assert!(!recovery.requires("000000010000000000000009"));
        assert!(!recovery.requires("000000020000000000000005.partial"));
        assert!(!recovery.requires("00000002.history"));
        assert!(!node_recovery(None).requires("000000020000000000000001"));
    }

    #[test]
    fn the_socket_is_replaced_on_start_and_open_to_every_local_user() {
        use std::os::unix::fs::PermissionsExt;
        let directory = directory("bind");
        let path = directory.join("agent/archive.sock");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let first = bind(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o666
        );
        drop(first);
        // The file of a gone agent is replaced.
        let _second = bind(&path).unwrap();
        // A file that is no socket is not.
        let regular = directory.join("regular");
        std::fs::write(&regular, b"x").unwrap();
        assert!(bind(&regular).is_err());
    }
}
