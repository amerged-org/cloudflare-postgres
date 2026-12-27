// SPDX-License-Identifier: Apache-2.0
//! The replication of a database inside its region: a standby on another node that holds every
//! write its primary has acknowledged, and takes over when D1 says so.
//!
//! **D1 alone decides who may be promoted**, and orders its decisions by an epoch. The node keeps
//! the last decision on disk before it acts on it or reports it, and never acts on a lower epoch.
//!
//! **The primary.** Once D1 asks for it, every commit waits for the standby's flush
//! (`synchronous_standby_names`). The node says so only after the setting is in force for every
//! session and the standby has flushed all WAL written before (`Core::establish`). It never ends
//! this on its own: a primary that loses its standby and cannot reach Cloudflare blocks its
//! commits, since the standby may be promoted meanwhile. The commits go on once D1 has withdrawn
//! the standby.
//!
//! **The standby** is a storage generation of its own, built from the primary's archive. It
//! streams through the agent (`relay`), fills gaps from that archive, and archives what it
//! receives into its own path, with base backups of its own, so that it is restorable before it
//! is ever promoted. It serves nobody and is not metered. It is promoted only by the page
//! (`Standby::promote`), which D1 writes once the primary is proven stopped; in a planned
//! switchover it refuses unless it has replayed the primary's proven end.
use super::{
    Core, Db, Desired, Entry, Phase, Source,
    entry::{Role, Standby},
    now_ms,
    power::{Slept, StartAs, Why, writer_of},
    relay::Relay,
};
use crate::{
    archive::{
        facts, job,
        recovery::{self, STREAM_PORT},
        restore::{Order, Restorer},
        server::{Recovery, Registration},
    },
    credentials::Access,
    machine::Machine,
    pg_control::Lsn,
    postgres::{self, Session},
    roles, settings, sleep,
    state::{self, ProvenSleepRecord},
};
use pgcf_native_protocol::{wake::WakeRequest, wire};
use serde_json::{Value, json};
use std::{
    sync::{Arc, PoisonError, atomic::Ordering},
    time::Duration,
};

/// How often an observation that only moved its numbers is sent.
const NUMBERS_EVERY_MS: i64 = 30_000;
/// How long a refused restart of a busy primary, or a standby that did not start, waits.
const RETRY_MS: i64 = 30_000;
/// How often a primary that is not synchronous closes its WAL segment for its standby, whose base
/// backup ends only when the segment of its last record is archived.
const SWITCH_EVERY_MS: i64 = 30_000;
/// How long a primary misses its standby before it says since when: a stream that a deployment of
/// the Edge or a gateway cut is back sooner, and D1 lets the primary go on alone after this.
const ABSENT_AFTER_MS: i64 = 10_000;
/// How long a standby may take to replay the proven end of its primary before it refuses.
const REPLAY_WAIT: Duration = Duration::from_secs(60);

/// What the node knows of a database's replication in this run.
#[derive(Clone, Debug, Default)]
pub(crate) struct Replica {
    /// `NodeReplicationObservation`, once the node has looked.
    pub observation: Option<Value>,
    observed_ms: i64,
    /// The unit's invocation and the WAL position the standby must flush before every commit this
    /// primary ever acknowledged is on it. It is taken anew at each epoch.
    barrier: Option<(String, Lsn)>,
    /// The standby has flushed the barrier.
    established: bool,
    absent_since_ms: Option<i64>,
    /// When a restart (primary) or a start (standby) was last tried and did not succeed.
    tried_ms: Option<i64>,
    /// When the gateway was last found to be of an earlier release.
    gateway_ms: Option<i64>,
    switched_ms: i64,
    backing_up: bool,
}

/// Why a promotion did not happen.
enum Unpromoted {
    /// The standby does not hold what the page's record proves. It was not promoted and will not
    /// be at this epoch.
    Refused(&'static str),
    /// A step failed, by its line: it is tried again.
    Failed(u32),
}
macro_rules! failed {
    () => {
        Unpromoted::Failed(line!())
    };
}

fn text(value: &tokio_postgres::Row, index: usize) -> Option<String> {
    value.try_get::<_, Option<String>>(index).ok().flatten()
}

/// The first column of the only row.
async fn scalar(session: &Session, sql: &str) -> Option<String> {
    let rows = session.query(sql, &[]).await.ok()?;
    text(rows.first()?, 0)
}

/// What a primary waits for before its standby can stream.
#[derive(Clone, Copy, Default)]
struct Pending {
    restart: bool,
    gateway: bool,
}

impl<M: Machine> Core<M> {
    /// One look at every replicated database of the node. Each has one look at a time.
    pub async fn replication_pass(self: &Arc<Self>) {
        for db in self.all() {
            let replicated = {
                let view = db.view();
                view.phase == Phase::Standby
                    || view.entry.as_ref().is_some_and(|e| e.replication.is_some())
                    || view.state.as_ref().is_some_and(|s| s.replication.is_some())
            };
            if !replicated || db.replicating.swap(true, Ordering::SeqCst) {
                continue;
            }
            let core = self.clone();
            tokio::spawn(async move {
                core.replicate(&db).await;
                db.replicating.store(false, Ordering::SeqCst);
            });
        }
    }

    async fn replicate(self: &Arc<Self>, db: &Arc<Db>) {
        let (phase, entry, adopted) = {
            let view = db.view();
            (view.phase, view.entry.clone(), view.adopted)
        };
        let Some(entry) = entry.filter(|_| adopted) else {
            return;
        };
        if phase == Phase::Standby {
            return self.follow(db, &entry).await;
        }
        let part = match &entry.replication {
            Some(part) => match part.role {
                Role::Primary { synchronous, .. } => {
                    Some((part.operation.clone(), part.epoch, synchronous))
                }
                Role::Standby(_) => return,
            },
            None => None,
        };
        match phase {
            Phase::Ready => self.lead(db, &entry, part).await,
            // A replicated database is always awake. It sleeps after a restart or a recovery of
            // its own, and nothing holds its wakes.
            Phase::Asleep
                if part.is_some()
                    && entry.desired == Desired::Running
                    && db.view().held_by().is_none()
                    && !self.maintenance.load(Ordering::Relaxed) =>
            {
                self.wake(&WakeRequest {
                    database: db.id.clone(),
                    operation: entry.operation.clone(),
                    generation: entry.generation,
                    route_revision: entry.route_revision,
                    role_revision_hash: entry.role_hash(),
                    queued_at_ms: u64::try_from(now_ms()).unwrap_or(0),
                })
                .await;
            }
            _ => {}
        }
    }

    // ---- the primary

    /// Writes that the primary proved its sleep for `order`, before anybody is told. The proof is
    /// reported only when that is on disk, and only for the `turn` the sleep began for: a page that
    /// came meanwhile may have ended it. A database without a replica (`None`) is held by no record.
    pub(crate) fn hold_primary(
        &self,
        db: &Db,
        order: &str,
        turn: Option<&(String, u64)>,
    ) -> Result<(), &'static str> {
        let Some((operation, epoch)) = turn else {
            return Ok(());
        };
        if db.view().turn_of(order).as_ref().map(Option::as_ref) != Some(turn) {
            return Err("desired_stale");
        }
        let mut ours = false;
        self.save_state(db, |state| {
            if let Some(held) = &mut state.replication
                && held.held_by.is_none()
                && held.operation == *operation
                && held.epoch == *epoch
            {
                held.held_by = Some(order.to_string());
                ours = true;
            }
        })
        .map_err(|_| "record_unwritable")?;
        if ours { Ok(()) } else { Err("desired_stale") }
    }

    /// Frees a primary that was held for a switchover, once the page shows that D1 has decided
    /// against it: a later epoch than the one the sleep was proven at, and neither an open turn nor
    /// the order. A page that says less, an older one among them, frees nothing. After a promotion
    /// no page names the primary again, and its storage generation is retired.
    pub(crate) fn free_held(&self, db: &Db, ordered: impl Fn(&str) -> bool) {
        let free = {
            let view = db.view();
            let held = view
                .state
                .as_ref()
                .and_then(|state| state.replication.as_ref());
            let part = view
                .entry
                .as_ref()
                .and_then(|entry| entry.replication.as_ref());
            matches!((held, part), (Some(held), Some(part))
                if held.held_by.as_deref().is_some_and(|order| !ordered(order))
                    && part.operation == held.operation
                    && part.epoch > held.epoch
                    && matches!(part.role, Role::Primary { turn: None, .. }))
        };
        if free {
            let _ = self.save_state(db, |state| {
                if let Some(held) = &mut state.replication {
                    held.held_by = None;
                }
            });
        }
    }

    /// Writes the primary's part, or that it has none any more. Never over a hold, which a move
    /// order may have written since the caller looked.
    fn take_part(&self, db: &Db, part: Option<&state::Replication>) -> bool {
        let mut taken = false;
        self.save_state(db, |state| {
            taken = !state
                .replication
                .as_ref()
                .is_some_and(|held| held.held_by.is_some());
            if taken {
                state.replication = part.cloned();
            }
        })
        .is_ok()
            && taken
    }

    async fn lead(
        self: &Arc<Self>,
        db: &Arc<Db>,
        entry: &Entry,
        part: Option<(String, u64, bool)>,
    ) {
        let held = db
            .view()
            .state
            .as_ref()
            .and_then(|state| state.replication.clone());
        // A page without a part ends the replication only of a primary that D1 has made
        // asynchronous: a page of an API that does not know the replica says nothing of it.
        let held = match (part, held) {
            (None, None) => return,
            (None, Some(held)) if !held.synchronous && held.held_by.is_none() => {
                if self.take_part(db, None) {
                    self.set(db, |view| view.replica = Replica::default());
                }
                return;
            }
            (None, Some(held)) => held,
            (Some((operation, epoch, synchronous)), held) => match held {
                // A held primary keeps the epoch of its proof until it is freed (`free_held`).
                Some(held) if held.epoch >= epoch || held.held_by.is_some() => held,
                held => {
                    let next = state::Replication {
                        standby: false,
                        operation,
                        epoch,
                        synchronous,
                        refused: None,
                        held_by: None,
                    };
                    // The first part waits for a gateway that knows replication: an older one ends
                    // its channel over the table that names it, and has no writer of any database.
                    // Every later gateway of the node is of a release that D1 allowed beside a
                    // replica, so the part is not asked again.
                    if held.is_none_or(|held| held.standby) && !self.gateway_is_current(db).await {
                        return self.observe_primary(
                            db,
                            &next,
                            Pending {
                                gateway: true,
                                ..Pending::default()
                            },
                            None,
                            false,
                        );
                    }
                    // On disk before PostgreSQL has it, so that a restart in between starts with it.
                    if !self.take_part(db, Some(&next)) {
                        return;
                    }
                    // What was flushed for an earlier epoch says nothing of the commits that
                    // waited for nobody since.
                    self.set(db, |view| {
                        view.replica.barrier = None;
                        view.replica.established = false;
                    });
                    next
                }
            },
        };
        let socket = self.layout().socket_directory(&db.id);
        let Ok(session) = postgres::agent(&socket).await else {
            return;
        };
        let instance = db.view().writer.as_ref().map(|w| w.instance.clone());
        let Some(instance) = instance else { return };
        // The class of a small database has no WAL sender, and no database lets a standby log in
        // before it is replicated: both are read at a start.
        let capable = scalar(
            &session,
            &format!(
                "SELECT (pg_catalog.current_setting('max_wal_senders')::int > 0 AND EXISTS (
                   SELECT 1 FROM pg_catalog.pg_hba_file_rules
                   WHERE '{}' = ANY(user_name)))::text",
                wire("replicationRole")
            ),
        )
        .await;
        match capable.as_deref() {
            Some("true") => {}
            Some(_) => {
                drop(session);
                let pending = Pending {
                    restart: true,
                    ..Pending::default()
                };
                self.observe_primary(db, &held, pending, None, false);
                return self.restart(db, entry).await;
            }
            None => return,
        }
        if roles::ensure_replication_role(&session).await.is_err()
            || !self.require(&session, &socket, held.synchronous).await
        {
            return;
        }
        if held.synchronous && !self.establish(db, &session, &instance).await {
            return;
        }
        let Ok(rows) = session
            .query(
                "SELECT state, sync_state, flush_lsn::text,
                   GREATEST(pg_catalog.pg_wal_lsn_diff(
                     pg_catalog.pg_current_wal_flush_lsn(), flush_lsn), 0)::int8
                 FROM pg_catalog.pg_stat_replication WHERE application_name = $1
                 ORDER BY (state = 'streaming') DESC, flush_lsn DESC NULLS LAST LIMIT 1",
                &[&wire("replicationApplication")],
            )
            .await
        else {
            return;
        };
        let stream = rows.first().map(|row| {
            (
                text(row, 0).as_deref() == Some("streaming"),
                text(row, 1).as_deref() == Some("sync"),
                text(row, 2).and_then(|lsn| Lsn::parse(&lsn)),
                row.try_get::<_, Option<i64>>(3).ok().flatten(),
            )
        });
        if held.synchronous
            && let Some((true, true, Some(flushed), _)) = stream
        {
            self.set_quietly(db, |replica| {
                let reached = matches!(&replica.barrier,
                    Some((of, barrier)) if *of == instance && flushed >= *barrier);
                replica.established |= reached;
            });
        }
        if !held.synchronous && stream.is_some() {
            let due = now_ms() - db.view().replica.switched_ms >= SWITCH_EVERY_MS;
            if due {
                self.set_quietly(db, |replica| replica.switched_ms = now_ms());
                let _ = session.batch("SELECT pg_catalog.pg_switch_wal()").await;
            }
        }
        let established = held.synchronous && db.view().replica.established;
        self.observe_primary(
            db,
            &held,
            Pending::default(),
            stream.map(|(streaming, _, _, lag)| (streaming, lag)),
            established,
        );
    }

    /// PostgreSQL waits, or does not wait, for the standby at each commit. `true` once a session
    /// that begins now has the setting; the sessions that run take it at their next statement, and
    /// `establish` covers the time until then.
    async fn require(
        &self,
        session: &Session,
        socket: &std::path::Path,
        synchronous: bool,
    ) -> bool {
        const SHOW: &str = "SELECT pg_catalog.current_setting('synchronous_standby_names')";
        let wanted = if synchronous {
            settings::synchronous_standby_names()
        } else {
            String::new()
        };
        if scalar(session, SHOW).await.as_deref() == Some(&wanted) {
            return true;
        }
        let change = if synchronous {
            format!("ALTER SYSTEM SET synchronous_standby_names = '{wanted}'")
        } else {
            "ALTER SYSTEM RESET synchronous_standby_names".into()
        };
        if session.batch(&change).await.is_err()
            || session
                .batch("SELECT pg_catalog.pg_reload_conf()")
                .await
                .is_err()
        {
            return false;
        }
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Ok(fresh) = postgres::agent(socket).await
                && scalar(&fresh, SHOW).await.as_deref() == Some(&wanted)
            {
                return true;
            }
        }
        false
    }

    /// The barrier of this unit: PostgreSQL decides whether a commit waits from a flag its
    /// checkpointer sets when it reads the configuration. The checkpointer reads it before it
    /// answers a checkpoint that was asked for after the first of two, so every commit that did
    /// not wait has its record before the position taken here, and is on the standby once that is.
    async fn establish(&self, db: &Db, session: &Session, instance: &str) -> bool {
        if db
            .view()
            .replica
            .barrier
            .as_ref()
            .is_some_and(|(of, _)| of == instance)
        {
            return true;
        }
        for _ in 0..2 {
            if session.batch_long("CHECKPOINT").await.is_err() {
                return false;
            }
        }
        let position = scalar(
            session,
            "SELECT pg_catalog.pg_current_wal_insert_lsn()::text",
        )
        .await
        .and_then(|lsn| Lsn::parse(&lsn));
        let Some(position) = position else {
            return false;
        };
        self.set_quietly(db, |replica| {
            replica.barrier = Some((instance.to_string(), position));
            replica.established = false;
        });
        true
    }

    /// Changes what the node knows without an observation: nothing Cloudflare reads changed.
    fn set_quietly(&self, db: &Db, change: impl FnOnce(&mut Replica)) {
        change(&mut db.view().replica);
    }

    /// Whether the node's gateway is known to run the binary of the agent's release. It is looked
    /// at again after a while, because the look reads both binaries.
    async fn gateway_is_current(&self, db: &Db) -> bool {
        let now = now_ms();
        let looked = db.view().replica.gateway_ms;
        if looked.is_some_and(|looked| now - looked < RETRY_MS) {
            return false;
        }
        let running = self.machine.gateway_binary().await;
        let current = crate::update::current_gateway(&self.layout().bin());
        let is_current = running.is_some() && running == current;
        self.set_quietly(db, |replica| {
            replica.gateway_ms = (!is_current).then_some(now);
        });
        is_current
    }

    fn observe_primary(
        &self,
        db: &Db,
        held: &state::Replication,
        pending: Pending,
        stream: Option<(bool, Option<i64>)>,
        established: bool,
    ) {
        let now = now_ms();
        let absent = stream.is_none();
        self.set_quietly(db, |replica| {
            replica.absent_since_ms = absent.then(|| replica.absent_since_ms.unwrap_or(now));
        });
        let since = db
            .view()
            .replica
            .absent_since_ms
            .filter(|since| now - since >= ABSENT_AFTER_MS);
        self.observe_replication(
            db,
            json!({
                "role": "primary",
                "operation": held.operation,
                "epoch": held.epoch,
                "synchronous": established,
                "restart_pending": pending.restart,
                "gateway_pending": pending.gateway,
                "durable_hold": true,
                "held_by": null,
                "stream": match stream {
                    Some((true, _)) => "streaming",
                    Some((false, _)) => "catching_up",
                    None => "absent",
                },
                "absent_since": since.map(facts::timestamp),
                "lag_bytes": stream.and_then(|(_, lag)| lag),
            }),
        );
    }

    /// Reports the observation when more than its positions changed, and its positions now and
    /// then.
    fn observe_replication(&self, db: &Db, observation: Value) {
        let coarse = |value: &Value| {
            let mut value = value.clone();
            for number in ["lag_bytes", "received_lsn", "replayed_lsn"] {
                if let Some(fields) = value.as_object_mut() {
                    fields.remove(number);
                }
            }
            value
        };
        let now = now_ms();
        let due = {
            let view = db.view();
            view.replica.observation.as_ref().map(coarse) != Some(coarse(&observation))
                || (view.replica.observation.as_ref() != Some(&observation)
                    && now - view.replica.observed_ms >= NUMBERS_EVERY_MS)
        };
        if due {
            self.set(db, |view| {
                view.replica.observation = Some(observation);
                view.replica.observed_ms = now;
            });
        }
    }

    /// A primary that cannot send WAL yet is stopped with its proof and started with the
    /// configuration of a replicated database, when nobody uses it.
    async fn restart(self: &Arc<Self>, db: &Arc<Db>, entry: &Entry) {
        let now = now_ms();
        let tried = db.view().replica.tried_ms;
        if entry.desired != Desired::Running
            || self.maintenance.load(Ordering::Relaxed)
            || tried.is_some_and(|tried| now - tried < RETRY_MS)
        {
            return;
        }
        self.set_quietly(db, |replica| replica.tried_ms = Some(now));
        if self.sleep(db, Why::Restart).await == Slept::Proven {
            self.set_quietly(db, |replica| replica.tried_ms = None);
        }
    }

    // ---- the standby

    /// The build of the standby the entry names. One that failed is abandoned, and is not begun
    /// again for this archive path: D1 ends it and names a new storage generation.
    pub(crate) async fn begin_standby(self: &Arc<Self>, db: &Arc<Db>, entry: &Entry) {
        let Some(standby) = entry.standby() else {
            return;
        };
        if self.waits_for_credential(db, entry, Some(&standby.source))
            || !self.release_previous_generation(entry).await
        {
            return;
        }
        self.set(db, |view| {
            view.phase = Phase::Building;
            view.error = None;
            view.writer = None;
            view.adopted = true;
            view.replica = Replica::default();
        });
        if let Err(error) = self.build_standby(db, entry, standby).await {
            crate::timing::emit_event(json!({
                "event": "build_failed", "database_id": db.id,
                "operation": entry.operation, "error": error,
            }));
            // A standby whose files are complete is started again by the next look.
            if db.view().state.as_ref().is_some_and(|state| state.built) {
                self.set(db, |view| view.phase = Phase::Standby);
                return;
            }
            self.abandon_build(entry).await;
            let forgotten = self.forget_state(&db.id, entry.storage_generation);
            self.set(db, |view| {
                view.phase = Phase::Error;
                view.error = Some(error);
                view.abandoned_build = Some(entry.archive_path.clone());
                if forgotten {
                    view.state = None;
                }
            });
        }
    }

    /// Builds the standby: the primary's base backup from its archive, in recovery without an end.
    /// The caller holds the database's flow.
    pub(crate) async fn build_standby(
        self: &Arc<Self>,
        db: &Arc<Db>,
        entry: &Entry,
        standby: &Standby,
    ) -> Result<(), &'static str> {
        let part = entry.replication.as_ref().ok_or("build_failed")?;
        let store = self
            .store(&entry.archive_path, Access::ReadWrite)
            .ok_or("archive_unusable")?;
        let from = self
            .store(&standby.source.path, Access::ReadOnly)
            .ok_or("archive_unusable")?;
        let resumed = self.begin_state(db, entry)?;
        let (account, volume) = self.provision(db, entry).await?;
        if resumed && !self.stop_unit(&entry.id).await {
            return Err("build_failed");
        }
        self.save_state(db, |state| {
            state.replication = Some(state::Replication {
                standby: true,
                operation: part.operation.clone(),
                epoch: part.epoch,
                synchronous: false,
                refused: None,
                held_by: None,
            });
        })
        .map_err(|_| "build_failed")?;
        let database = self.job_database(&volume, &account.name);
        let upload_log = self.files(&entry.id).upload_log(entry.storage_generation);
        let restorer = Restorer {
            table: &self.table,
            jobs: &self.jobs,
            credentials: &self.credentials,
            fetch_command: &self.layout().fetch_command,
        };
        restorer
            .base(&Order {
                database: &database,
                memory_mib: entry.memory_mib,
                max_connections: entry.max_connections,
                uid: account.uid,
                gid: account.gid,
                source: &from,
                backup_id: &standby.source.backup_id,
                target_time: None,
                end: None,
                store: &store,
                upload_log: &upload_log,
                operation: &entry.operation,
                standby: true,
                resumed,
            })
            .await?;
        let segment_bytes = self.segment_bytes(&entry.id).ok_or("archive_unusable")?;
        self.save_state(db, |state| {
            state.built = true;
            state.resources = Some(super::build::resources(entry));
        })
        .map_err(|_| "build_failed")?;
        self.register_standby(db, entry, &standby.source, segment_bytes, None)
            .ok_or("archive_unusable")?;
        self.start_standby(db, entry).await
    }

    /// The segment size of the cluster on the database's volume.
    fn segment_bytes(&self, id: &str) -> Option<u64> {
        let bytes = crate::proof::read_control(&self.layout().volume(id)).ok()?;
        crate::pg_control::parse_segment_bytes(&bytes).ok()
    }

    /// The archive socket knows the standby: it archives into its own path and fetches from its
    /// primary's.
    fn register_standby(
        &self,
        db: &Db,
        entry: &Entry,
        source: &Source,
        segment_bytes: u64,
        end: Option<&ProvenSleepRecord>,
    ) -> Option<()> {
        let account = self.machine.account(&entry.id)?;
        let volume = Self::volume_id(entry)?;
        let database = self.job_database(&volume, &account.name);
        let spool = recovery::spool_directory(&database.volume, &entry.operation);
        self.table.set(Registration {
            store: self.store(&entry.archive_path, Access::ReadWrite)?,
            recovery: Some(Recovery {
                source: self.store(&source.path, Access::ReadOnly)?,
                spool,
                required_through: end.map(|end| end.last_archived_segment.clone()),
                segment_bytes,
                standby: true,
            }),
            upload_log: self.files(&db.id).upload_log(entry.storage_generation),
            database,
        });
        Some(())
    }

    /// Starts the unit of a built standby, or takes the one that runs. The caller holds the flow.
    pub(crate) async fn start_standby(
        self: &Arc<Self>,
        db: &Arc<Db>,
        entry: &Entry,
    ) -> Result<(), &'static str> {
        if !self.unit_awake(&db.id, false).await {
            self.refresh_configuration(db, entry)
                .await
                .map_err(|_| "start_failed")?;
            self.start_unit(
                db,
                entry,
                StartAs {
                    kind: "restore",
                    generation: entry.generation,
                    operation: Some(&entry.operation),
                },
                None,
            )
            .await
            .map_err(|_| "start_failed")?;
        }
        self.set(db, |view| {
            view.phase = Phase::Standby;
            view.error = None;
            view.writer = None;
        });
        self.after_ready(db).await;
        Ok(())
    }

    /// Takes a built standby after a restart of the agent. Its unit runs, or is started by the
    /// next look. The caller holds the flow.
    pub(crate) fn adopt_standby(&self, db: &Db, entry: &Entry) {
        if let Some(standby) = entry.standby()
            && let Some(bytes) = self.segment_bytes(&db.id)
        {
            // Without its credentials the next look registers it.
            let _ = self.register_standby(db, entry, &standby.source, bytes, None);
        }
        self.set(db, |view| {
            view.phase = Phase::Standby;
            view.error = None;
            view.writer = None;
        });
    }

    /// Serves the standby its primary on its socket, with the grant the page has when it asks.
    fn relay(self: &Arc<Self>, db: &Arc<Db>) {
        let mut relay = db.relay.lock().unwrap_or_else(PoisonError::into_inner);
        if relay.is_some() {
            return;
        }
        let allowed = {
            let (machine, id) = (self.machine.clone(), db.id.clone());
            move |uid, pid| machine.caller(uid, pid).as_deref() == Some(&id)
        };
        let target = {
            let db = db.clone();
            move || {
                let view = db.view();
                let standby = view.entry.as_ref()?.standby()?;
                (view.phase == Phase::Standby && standby.promote.is_none())
                    .then(|| (standby.url.clone(), standby.grant.clone()))
            }
        };
        match Relay::serve(
            &self.layout().socket_directory(&db.id),
            allowed,
            target,
            self.replication.clone(),
        ) {
            Ok(served) => *relay = Some(served),
            Err(error) => crate::timing::emit_event(json!({
                "event": "replication_socket_failed", "database_id": db.id,
                "port": STREAM_PORT, "class": crate::diagnostics::error_code(&error.into()),
            })),
        }
    }
    /// Ends the stream of a standby: it receives nothing more until `relay` serves it again.
    pub(crate) fn end_relay(&self, db: &Db) {
        db.relay
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    /// A look at a standby: its unit runs, its stream is served, its backup is young, and its
    /// promotion happens once the page orders it.
    async fn follow(self: &Arc<Self>, db: &Arc<Db>, entry: &Entry) {
        let Some(standby) = entry.standby().cloned() else {
            return;
        };
        if self.maintenance.load(Ordering::Relaxed) {
            return;
        }
        let held = db
            .view()
            .state
            .as_ref()
            .and_then(|state| state.replication.clone());
        let Some((held, part)) = held.zip(entry.replication.as_ref()) else {
            return;
        };
        // A page that was overtaken decides nothing any more, above all no promotion.
        if part.operation != held.operation || part.epoch < held.epoch {
            return;
        }
        if part.epoch > held.epoch
            && self
                .save_state(db, |state| {
                    if let Some(held) = &mut state.replication {
                        held.epoch = part.epoch;
                        held.refused = None;
                    }
                })
                .is_err()
        {
            return;
        }
        if !self.unit_awake(&db.id, false).await {
            let now = now_ms();
            if db
                .view()
                .replica
                .tried_ms
                .is_some_and(|at| now - at < RETRY_MS)
            {
                return;
            }
            let _flow = db.lock.lock().await;
            if db.phase() != Phase::Standby || self.unit_awake(&db.id, false).await {
                return;
            }
            self.admission.stopped(&db.id);
            let registered = self
                .segment_bytes(&db.id)
                .and_then(|bytes| self.register_standby(db, entry, &standby.source, bytes, None));
            let started = registered.is_some() && self.start_standby(db, entry).await.is_ok();
            self.set_quietly(db, |replica| {
                replica.tried_ms = (!started).then_some(now);
            });
            return;
        }
        let promoting = standby.promote.is_some();
        if !promoting {
            self.relay(db);
        }
        let socket = self.layout().socket_directory(&db.id);
        let Ok(session) = postgres::agent(&socket).await else {
            return;
        };
        let Some(identity) = sleep::system(&session).await else {
            return;
        };
        let Ok(rows) = session
            .query(
                "SELECT pg_catalog.pg_is_in_recovery(),
                   pg_catalog.pg_last_wal_receive_lsn()::text,
                   pg_catalog.pg_last_wal_replay_lsn()::text,
                   EXISTS (SELECT 1 FROM pg_catalog.pg_stat_wal_receiver
                     WHERE status = 'streaming')",
                &[],
            )
            .await
        else {
            return;
        };
        let Some(row) = rows.first() else { return };
        let (Ok(recovering), Ok(streaming)) =
            (row.try_get::<_, bool>(0), row.try_get::<_, bool>(3))
        else {
            return;
        };
        if !recovering && !promoting {
            // Nobody but this agent promotes a standby, and it does so only for the page: what
            // runs here is a second writer in the making.
            drop(session);
            let _flow = db.lock.lock().await;
            self.end_relay(db);
            self.stop_unit(&db.id).await;
            self.set(db, |view| {
                view.phase = Phase::Error;
                view.error = Some("identity_mismatch");
                view.writer = None;
            });
            return;
        }
        let refused = || {
            let view = db.view();
            let held = view.state.as_ref()?.replication.as_ref()?;
            held.refused.clone()
        };
        if let Some(end) = &standby.promote
            && refused().is_none()
        {
            drop(session);
            let _flow = db.lock.lock().await;
            match self.promote(db, entry, &standby.source, end.as_ref()).await {
                Ok(()) => return,
                Err(Unpromoted::Refused(refusal)) => {
                    crate::timing::emit_event(json!({
                        "event": "promotion_refused", "database_id": db.id, "reason": refusal,
                    }));
                    // Reported only once it is on disk.
                    if self
                        .save_state(db, |state| {
                            if let Some(held) = &mut state.replication {
                                held.refused = Some(refusal.into());
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                // Nothing is known to be wrong with the standby: the next look tries again.
                Err(Unpromoted::Failed(step)) => {
                    crate::timing::emit_event(json!({
                        "event": "promotion_failed", "database_id": db.id, "line": step,
                    }));
                    return;
                }
            }
        } else if !promoting {
            self.back_up_standby(db, entry);
        }
        let mut observation = json!({
            "role": "standby",
            "operation": held.operation,
            "epoch": part.epoch,
            "streaming": streaming && !promoting,
            "system_identifier": identity.identifier,
            "timeline": identity.timeline,
            "received_lsn": text(row, 1),
            "replayed_lsn": text(row, 2),
        });
        if let Some(refusal) = refused() {
            observation["refusal"] = refusal.into();
        }
        self.observe_replication(db, observation);
    }

    /// The base backup of a standby into its own path: the first makes its generation restorable,
    /// and one a day keeps the WAL a restore replays short, as on a primary. It runs beside the
    /// database's flow, so that it never holds up a promotion (which ends it).
    fn back_up_standby(self: &Arc<Self>, db: &Arc<Db>, entry: &Entry) {
        let now = now_ms();
        {
            let mut view = db.view();
            let held = view.state.as_ref().and_then(|state| state.backup.clone());
            let failed = view.backup_failed_ms;
            if view.replica.backing_up
                || !super::build::backup_due(held.as_ref(), None, now)
                || failed.is_some_and(|at| now - at < super::build::BACKUP_RETRY_MS)
            {
                return;
            }
            view.replica.backing_up = true;
        }
        let (core, db, entry) = (self.clone(), db.clone(), entry.clone());
        tokio::spawn(async move {
            let taken = async {
                let account = core.machine.account(&db.id).ok_or("backup_failed")?;
                let volume = Self::volume_id(&entry).ok_or("backup_failed")?;
                let store = core
                    .store(&entry.archive_path, Access::ReadWrite)
                    .ok_or("archive_unusable")?;
                let database: job::Database = core.job_database(&volume, &account.name);
                core.take_backup(&database, &store, None).await
            }
            .await;
            let failed = match taken {
                Ok(backup) => core
                    .save_state(&db, |state| {
                        if state.storage_generation == entry.storage_generation {
                            state.backup = Some(backup);
                        }
                    })
                    .is_err(),
                Err(error) => {
                    crate::timing::emit_event(json!({
                        "event": "backup_failed", "database_id": db.id, "error": error,
                    }));
                    true
                }
            };
            core.set(&db, |view| {
                view.replica.backing_up = false;
                view.backup_failed_ms = failed.then_some(now);
            });
        });
    }

    /// Whether the promotion that `entry` orders is still the last word: the standby is the one it
    /// names, at the epoch it holds on disk, nothing refused it, and the newest page orders the same.
    fn promotion_stands(db: &Db, entry: &Entry) -> bool {
        let view = db.view();
        let ordered = |entry: &Entry| {
            let part = entry.replication.as_ref()?;
            let end = entry.standby()?.promote.clone()?;
            Some((
                entry.storage_generation,
                part.operation.clone(),
                part.epoch,
                end,
            ))
        };
        let (Some(order), Some(newest)) = (ordered(entry), view.entry.as_ref().and_then(ordered))
        else {
            return false;
        };
        view.phase == Phase::Standby
            && order == newest
            && view.state.as_ref().is_some_and(|state| {
                state.storage_generation == order.0
                    && state.replication.as_ref().is_some_and(|held| {
                        held.standby
                            && held.operation == order.1
                            && held.epoch == order.2
                            && held.refused.is_none()
                    })
            })
    }

    /// Makes the standby the database. The page orders it only after D1 has the proof that the
    /// primary is stopped. The caller holds the flow. The order is looked at again under it, and
    /// right before PostgreSQL is told: a page may have taken it back while the standby replayed.
    ///
    /// The stream ends first, so that nothing is received after the decision. With the primary's
    /// proven `end` the standby must hold its shutdown checkpoint, from the stream or the archive;
    /// without one (a failover) PostgreSQL replays all it has flushed, which is every write that
    /// was acknowledged. A promotion that a crash or a restart cut off is finished here.
    async fn promote(
        self: &Arc<Self>,
        db: &Arc<Db>,
        entry: &Entry,
        source: &Source,
        end: Option<&ProvenSleepRecord>,
    ) -> Result<(), Unpromoted> {
        if !Self::promotion_stands(db, entry) {
            return Err(failed!());
        }
        self.end_relay(db);
        let socket = self.layout().socket_directory(&db.id);
        let session = postgres::agent(&socket).await.map_err(|_| failed!())?;
        let recovering = || async {
            scalar(&session, "SELECT pg_catalog.pg_is_in_recovery()::text")
                .await
                .map(|recovering| recovering == "true")
                .ok_or(failed!())
        };
        if db
            .view()
            .state
            .as_ref()
            .is_none_or(|state| state.backup.is_none())
        {
            return Err(failed!());
        }
        if recovering().await? {
            if let Some(end) = end {
                let identity = sleep::system(&session).await.ok_or(failed!())?;
                if identity.identifier != end.system_identifier
                    || u32::try_from(identity.timeline).ok() != Some(end.timeline)
                {
                    return Err(Unpromoted::Refused("identity_mismatch"));
                }
                let checkpoint = Lsn::parse(&end.checkpoint_lsn).ok_or(failed!())?;
                // The stream may have ended before the last record: the archive holds it.
                if let Some(bytes) = self.segment_bytes(&db.id) {
                    let _ = self.register_standby(db, entry, source, bytes, Some(end));
                }
                let deadline = tokio::time::Instant::now() + REPLAY_WAIT;
                loop {
                    if !Self::promotion_stands(db, entry) {
                        return Err(failed!());
                    }
                    let replayed =
                        scalar(&session, "SELECT pg_catalog.pg_last_wal_replay_lsn()::text")
                            .await
                            .and_then(|lsn| Lsn::parse(&lsn));
                    // The position is the end of the last record replayed.
                    if replayed.is_some_and(|replayed| replayed > checkpoint) {
                        break;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Err(Unpromoted::Refused("wal_incomplete"));
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            if !Self::promotion_stands(db, entry) {
                return Err(failed!());
            }
            session
                .batch_long("SELECT pg_catalog.pg_promote(true, 60)")
                .await
                .map_err(|_| failed!())?;
            let deadline = tokio::time::Instant::now() + REPLAY_WAIT;
            while recovering().await? {
                if tokio::time::Instant::now() >= deadline {
                    return Err(failed!());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        // It writes from here on, for nobody yet: its own archive only, the page's roles only, and
        // none of the recovery's settings.
        let account = self.machine.account(&db.id).ok_or(failed!())?;
        let volume = Self::volume_id(entry).ok_or(failed!())?;
        let database = self.job_database(&volume, &account.name);
        let spool = recovery::spool_directory(&database.volume, &entry.operation);
        recovery::finish(&database.data_directory(), &spool).map_err(|_| failed!())?;
        self.table.set(Registration {
            store: self
                .store(&entry.archive_path, Access::ReadWrite)
                .ok_or(failed!())?,
            recovery: None,
            upload_log: self.files(&db.id).upload_log(entry.storage_generation),
            database,
        });
        session
            .batch("SELECT pg_catalog.pg_reload_conf()")
            .await
            .map_err(|_| failed!())?;
        let applied = roles::apply(
            &session,
            Some((&socket, &db.id)),
            &entry.roles,
            &Default::default(),
            true,
        )
        .await
        .map_err(|_| failed!())?;
        self.refresh_events(db, entry, true).await;
        // The timeline of the promotion is in the control file once its checkpoint is done.
        session
            .batch_long("CHECKPOINT")
            .await
            .map_err(|_| failed!())?;
        let started = self
            .machine
            .wait_started(&db.id)
            .await
            .map_err(|_| failed!())?;
        let writer = writer_of(&started).ok_or(failed!())?;
        self.save_state(db, |state| {
            state.replication = None;
            state.roles = applied.revisions;
            state.record = None;
            state.resources = Some(super::build::resources(entry));
        })
        .map_err(|_| failed!())?;
        self.set(db, |view| {
            view.phase = Phase::Ready;
            view.writer = Some(writer);
            view.awake_since_ms = Some(now_ms());
            // The first base backup of the new timeline is due: the idle pass takes it.
            view.backup_put_off_ms = Some(now_ms());
            view.replica = Replica::default();
            view.roles_removed = applied.removed;
            view.roles_blocked = applied.blocked;
        });
        self.after_ready(db).await;
        crate::timing::emit_event(json!({"event": "standby_promoted", "database_id": db.id}));
        Ok(())
    }
}
