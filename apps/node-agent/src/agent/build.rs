// SPDX-License-Identifier: Apache-2.0
//! The life of a database on the node (plan 5.10, 7.8, 9.5): create, restore and move target,
//! resize and delete. A build ends with the database ready, and ready means that the storage
//! generation has a DONE base backup, so that a database is never writable before it is
//! restorable.
use super::{
    Core, Db, Entry, Origin, Phase, Source,
    cold::ColdSnapshotSource,
    power::{StartAs, StartFailure, writer_of},
};
use crate::{
    Error,
    archive::{
        cold_snapshot, facts,
        job::{Job, Store},
        recovery::Restored,
        restore::{End, Failed, Host, Order, RECOVERY_FETCH_TIMEOUT, Restorer},
        server::{log_failed_job, unix_seconds},
    },
    credentials::Access,
    machine::{Account, Machine},
    managed_extensions, pg_control, pgcf, postgres, proof, roles,
    settings::{self, Settings},
    sleep,
    state::{self, DatabaseState},
    storage::{self, Removal, VolumeId},
    units::limits::{self, Io, Limits},
};
use sha2::{Digest, Sha256};
use std::{io, path::Path, sync::Arc, time::Duration};

/// The files of a cluster's configuration: name and content.
type Configuration = [(&'static str, String); 4];

/// A build step that failed: the contract's error for the observation, and the step, by its place
/// in this file, for the agent's log (a failure's own text can carry an address or a path).
fn failed_at(line: u32) -> &'static str {
    crate::timing::emit_event(serde_json::json!({"event": "build_step_failed", "line": line}));
    "build_failed"
}
macro_rules! build_failed {
    () => {
        failed_at(line!())
    };
}

/// One additional attempt after a proven WAL-fetch timeout; other recovery failures are not
/// retried. The database remains unpublished until its first DONE backup, and the existing API
/// operation deadlines still apply. A restarted agent resumes an interrupted build as before.
const RECOVERY_ATTEMPTS: u32 = 2;
/// How old the newest base backup of a database that runs may grow (plan 7.6).
const BACKUP_MAX_AGE_MS: i64 = 24 * 3_600_000;
/// How long a base backup that failed waits before it is tried again.
pub(crate) const BACKUP_RETRY_MS: i64 = 600_000;
/// How long after the newest database on the node became ready (a wake, a build, or the agent's
/// adoption of a unit that runs) a due base backup of any database waits: the statements that
/// follow a wake run in this minute and need the disk and the CPU that a backup takes. It is
/// node-wide because a database's idle time is at least a minute, so the minute after a database's
/// own wake is over before its own idle sleep.
pub(crate) const BACKUP_AFTER_WAKE_MS: i64 = 60_000;
/// The longest a due base backup is put off, counted from the first time it was in an awake
/// session: the same wait as after a failed one. WAL archiving goes on meanwhile, so the archive's
/// RPO does not change; only the age of the newest base backup, and with it the WAL a restore
/// replays, grows. A put-off idle sleep keeps the database up (nothing wakes a database for a
/// backup later) and the idle pass asks again, so a database that stays up has its backup within
/// this wait and one idle pass: idle, at its idle sleep; used meanwhile, while it serves, as the
/// daily backup of an always-warm database is (`Core::idle_pass`). The bound does not cover an
/// early sleep, which a wake that waits for room orders, usually of the database that was put off
/// (the one unused longest): it takes no backup and ends the session with the wait, so the backup
/// is taken at the idle sleep after the database's next wake, which may be days away.
pub(crate) const BACKUP_PUT_OFF_MAX_MS: i64 = BACKUP_RETRY_MS;

/// What `backup_if_due` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backup {
    /// A base backup was taken.
    Taken,
    /// None is due, or one failed a short while ago and is not tried again yet.
    NotTaken,
    /// One is due and waits for a wake (`backup_waits`).
    PutOff,
}

/// Whether a due base backup has been put off for the longest it may be (`put_off_since_ms`: when
/// it first was).
pub(crate) fn put_off_for_the_longest(put_off_since_ms: Option<i64>, now_ms: i64) -> bool {
    put_off_since_ms.is_some_and(|since| now_ms - since >= BACKUP_PUT_OFF_MAX_MS)
}

/// Whether a due base backup is put off now (`backup_if_due`): a database on the node became ready
/// less than a minute ago (`newest_ready_ms`), or a start is queued or in flight on the node
/// (`wakes`), unless it has been put off for the longest it may be.
pub(crate) fn backup_waits(
    newest_ready_ms: Option<i64>,
    wakes: usize,
    put_off_since_ms: Option<i64>,
    now_ms: i64,
) -> bool {
    if put_off_for_the_longest(put_off_since_ms, now_ms) {
        return false;
    }
    wakes > 0 || newest_ready_ms.is_some_and(|since| now_ms - since < BACKUP_AFTER_WAKE_MS)
}

/// Whether a base backup is due (plan 7.6): there is none of the timeline the database runs on
/// (`None`: not asked), or the newest is older than a day. It is asked only of a database that
/// runs, which has written WAL since: its sleep proof writes a checkpoint at least.
pub(crate) fn backup_due(
    backup: Option<&state::Backup>,
    timeline: Option<u32>,
    now_ms: i64,
) -> bool {
    let Some(backup) = backup else {
        return true;
    };
    let completed = time::OffsetDateTime::parse(
        &backup.completed_at,
        &time::format_description::well_known::Rfc3339,
    )
    .ok()
    .and_then(|at| i64::try_from(at.unix_timestamp_nanos().div_euclid(1_000_000)).ok());
    timeline.is_some_and(|timeline| timeline != backup.timeline)
        || completed.is_none_or(|completed| now_ms - completed >= BACKUP_MAX_AGE_MS)
}

/// The system identifier of the cluster on a database's volume, as its `pg_control` shows it:
/// `None` without a readable one.
fn local_system_identifier(volume: &Path) -> Option<String> {
    let bytes = crate::proof::read_control(volume).ok()?;
    Some(pg_control::parse_control(&bytes).ok()?.system_identifier)
}

/// Whether a create may use an archive path that holds `backups`: it holds none, or every one is
/// of the cluster on the volume (`local`). A backup without an identifier, or a volume without a
/// cluster, leaves the archive refused.
fn archive_is_free_or_own(backups: &[facts::Backup], local: Option<&str>) -> bool {
    backups.is_empty()
        || local.is_some_and(|local| {
            backups
                .iter()
                .all(|backup| backup.system_identifier == local)
        })
}

/// What the entry sets a database's unit and volume to.
pub(super) fn resources(entry: &Entry) -> state::Resources {
    state::Resources {
        memory_mib: entry.memory_mib,
        cpu_millicores: entry.cpu_millicores,
        storage_mib: entry.storage_mib,
    }
}

/// What a failed volume operation means for a build.
fn volume_error(error: &storage::Error) -> &'static str {
    match error {
        storage::Error::NoRoom(_) | storage::Error::LogicalCap { .. } => "storage_full",
        _ => "build_failed",
    }
}

/// Writes a file of the database's cluster as root, below a directory its user can rearrange:
/// the parent directory is anchored with `O_DIRECTORY | O_NOFOLLOW`, whatever is there is unlinked
/// via `unlinkat`, and the file is created exclusively via `openat(O_CREAT|O_EXCL|O_NOFOLLOW)` and
/// handed over by its descriptor. This is done only while the database's unit is stopped.
pub(super) fn write_owned(
    dir: &Path,
    name: &str,
    content: &str,
    account: &Account,
) -> io::Result<()> {
    let parent = crate::archive::safe_fs::open_dir_root_nofollow(dir)?;
    crate::archive::safe_fs::write_owned_at(&parent, name, content, account.uid, account.gid)
}

/// Copied archive acknowledgements name the old prefix. Re-arm only complete files that
/// still exist, plus every timeline history, before PostgreSQL uses the new archive prefix.
fn rearm_snapshot_archive(data: &Path, account: &Account) -> io::Result<Vec<String>> {
    let data_dir = crate::archive::safe_fs::open_dir_root_nofollow(data)?;
    let wal = crate::archive::safe_fs::open_dir_child_same_dev(&data_dir, "pg_wal")?;
    let status = crate::archive::safe_fs::open_dir_child_same_dev(&wal, "archive_status")?;
    let mut names = std::collections::BTreeSet::new();
    for entry in crate::archive::safe_fs::read_dir_names(&status)? {
        if let Some(name) = entry.strip_suffix(".done")
            && crate::archive::protocol::valid_name(name)
            && crate::archive::safe_fs::stat_regular_same_dev(&wal, name).is_ok()
        {
            names.insert(name.to_string());
        }
    }
    for entry in crate::archive::safe_fs::read_dir_names(&wal)? {
        if entry.ends_with(".history")
            && crate::archive::protocol::valid_name(&entry)
            && crate::archive::safe_fs::stat_regular_same_dev(&wal, &entry).is_ok()
        {
            names.insert(entry);
        }
    }
    for name in &names {
        crate::archive::safe_fs::unlink_at(&status, &format!("{name}.done"))?;
        crate::archive::safe_fs::write_owned_at(
            &status,
            &format!("{name}.ready"),
            "",
            account.uid,
            account.gid,
        )?;
    }
    status.sync_all()?;
    Ok(names.into_iter().collect())
}

/// What `refresh_events` found and did about a database's platform schema.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refresh {
    /// The schema is as its record says: nothing was done.
    Unchanged,
    /// The schema was made, or its limits and epoch were set.
    Installed,
    /// The database has a schema named `pgcf` that is not the platform's: its events stay off.
    Conflict,
    /// The schema could not be made; the class of the failure is in the node's events.
    Failed,
}

/// The node's event for a platform schema that could not be made: its class, never its message.
fn events_not_installed(id: &str, error: &Error) -> Refresh {
    crate::timing::emit_event(serde_json::json!({
        "event": "events_schema_not_installed", "database_id": id,
        "class": crate::diagnostics::error_code(error),
    }));
    Refresh::Failed
}

impl<M: Machine> Core<M> {
    /// The three files of the cluster's configuration (`settings`) for `entry`, and their hash.
    fn configuration(
        &self,
        entry: &Entry,
        account: &Account,
    ) -> Result<(Configuration, String), Error> {
        let socket = self.layout().socket_directory(&entry.id);
        let archive_command = self.machine.archive_command(&entry.id);
        // What the node holds of D1's decision counts, not only the page: a synchronous primary
        // is synchronous from its first commit after any start.
        let held = self
            .db(&entry.id)
            .view()
            .state
            .as_ref()
            .and_then(|state| state.replication.clone());
        let replicated = entry.replication.is_some() || held.is_some();
        let conf = settings::postgresql_conf(&Settings {
            socket_directory: &socket,
            memory_mib: entry.memory_mib,
            volume_bytes: entry.volume_bytes(),
            max_connections: entry.max_connections,
            archive_timeout_seconds: entry.archive_timeout_seconds,
            archive_command: Some(&archive_command),
            replicated,
        })
        .ok_or("the settings cannot be written")?;
        let mut ident = settings::pg_ident(&self.machine.agent_user(), &account.name)
            .ok_or("the users cannot be written")?;
        let mut hba = settings::PG_HBA.to_string();
        if replicated {
            ident.push_str(&settings::replication_ident(&self.machine.gateway_user()));
            hba.insert_str(0, &settings::replication_hba());
        }
        let auto = match held {
            Some(held) if held.synchronous => settings::synchronous_auto_conf(),
            _ => settings::AUTO_CONF.to_string(),
        };
        let files = [
            ("postgresql.conf", conf),
            ("pg_hba.conf", hba),
            ("pg_ident.conf", ident),
            ("postgresql.auto.conf", auto),
        ];
        let mut hash = Sha256::new();
        for (name, content) in &files {
            hash.update(name.as_bytes());
            hash.update([0]);
            hash.update(content.as_bytes());
            hash.update([0]);
        }
        let hash = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        Ok((files, hash))
    }

    /// Writes the cluster's configuration; its hash is returned. No PostgreSQL may run on the
    /// cluster: the agent holds the same lock a slot's supervisor takes before it executes
    /// PostgreSQL while it writes, so a postmaster (or a backend that outlived one) that holds the
    /// data directory refuses the write, and a slot that is bound meanwhile is refused.
    pub(crate) fn write_configuration(
        &self,
        entry: &Entry,
        account: &Account,
    ) -> Result<String, Error> {
        let (files, hash) = self.configuration(entry, account)?;
        let data = self.layout().data(&entry.id);
        let _lock = crate::units::slots::DataLock::try_new(&data)?;
        for (name, content) in &files {
            write_owned(&data, name, content, account)?;
        }
        crate::link::file::sync_directory(&data)?;
        Ok(hash)
    }

    /// Writes the configuration at every start, whatever the stored hash says: a resize applies at
    /// the next start, and the files on disk are re-asserted rather than trusted, so a change made
    /// to them (in a base backup or from inside the sandbox) does not outlive a sleep. The unit must
    /// be stopped.
    pub(crate) async fn refresh_configuration(&self, db: &Db, entry: &Entry) -> Result<(), Error> {
        let account = self
            .machine
            .account(&db.id)
            .ok_or("the database has no account")?;
        let written = self.write_configuration(entry, &account)?;
        self.save_state(db, |state| state.config = Some(written))?;
        Ok(())
    }

    /// The limits of a database's slot for its size.
    pub(crate) fn limits(&self, entry: &Entry, volume: &VolumeId) -> Limits {
        let policy = self.policy();
        Limits {
            memory_mib: entry.memory_mib,
            cpu_millicores: entry.cpu_millicores,
            tasks_max: limits::tasks_max(entry.max_connections),
            io: Some(Io::scaled(
                self.machine.device(volume),
                policy.write_bytes_per_second,
                policy.write_iops,
                entry.memory_mib,
            )),
        }
    }

    /// Sets the limits of the database's size on the slot that runs it, now. A database that
    /// sleeps holds no slot: its limits are those of its entry when it binds one.
    pub(crate) async fn apply_limits(&self, entry: &Entry) -> Result<(), Error> {
        let volume = Self::volume_id(entry).ok_or("the database has no volume")?;
        self.machine
            .set_limits(&entry.id, &self.limits(entry, &volume))
            .await?;
        Ok(())
    }

    /// Makes PostgreSQL hold the page's roles if the page changed them since they were applied.
    /// The database runs.
    pub(crate) async fn refresh_roles(&self, db: &Db, entry: &Entry) -> Result<(), &'static str> {
        let applied = db
            .view()
            .state
            .as_ref()
            .map(|state| state.roles.clone())
            .unwrap_or_default();
        if !roles::needs_apply(&entry.roles, &applied) {
            return Ok(());
        }
        let session = postgres::agent(&self.layout().socket_directory(&db.id))
            .await
            .map_err(|_| "release_failed")?;
        let report = roles::apply(
            &session,
            Some((&self.layout().socket_directory(&db.id), &db.id)),
            &entry.roles,
            &applied,
            false,
        )
        .await
        .map_err(|_| "release_failed")?;
        self.save_state(db, |state| state.roles = report.revisions)
            .map_err(|_| "release_failed")?;
        self.set(db, |view| {
            view.roles_removed = report.removed;
            view.roles_blocked = report.blocked;
        });
        Ok(())
    }

    /// The limits and the storage generation that the platform schema of `entry` is made with.
    pub(crate) fn event_settings(&self, entry: &Entry) -> pgcf::Settings {
        let limits = self.policy().events;
        pgcf::Settings {
            epoch: entry.storage_generation,
            max_payload_bytes: limits.max_payload_bytes,
            max_outbox_rows: limits.max_outbox_rows,
        }
    }

    /// Makes the platform schema of the database and records it in `events.json`. `truncate`
    /// empties the outbox, which a restore or a replacement starts without the rows of its source.
    /// A conflict is recorded and reported, and is an outcome, not an error.
    async fn install_events(
        &self,
        id: &str,
        settings: &pgcf::Settings,
        truncate: bool,
    ) -> Result<pgcf::Installed, Error> {
        let session = pgcf::connect(&self.layout().socket_directory(id), id, None).await?;
        let installed = pgcf::install(&session, settings, truncate).await?;
        let conflict = installed == pgcf::Installed::Conflict;
        self.files(id)
            .save_events(&pgcf::EventsRecord::of(settings, conflict))?;
        if conflict {
            crate::timing::emit_event(serde_json::json!({
                "event": "events_schema_conflict", "database_id": id,
            }));
        } else {
            crate::timing::emit_event(serde_json::json!({
                "event": "events_schema_installed", "database_id": id,
                "revision": pgcf::SCHEMA_REVISION,
            }));
        }
        Ok(installed)
    }

    /// Sets the limits and the epoch of a platform schema that is installed, and records them. A
    /// schema `pgcf` that no superuser owns any more (a tenant took the name) is a conflict, which
    /// is recorded the same way as at an install: it is not configured and never drained.
    async fn configure_events(
        &self,
        id: &str,
        settings: &pgcf::Settings,
    ) -> Result<pgcf::Installed, Error> {
        let session = pgcf::connect(&self.layout().socket_directory(id), id, None).await?;
        if pgcf::conflict(&session).await? {
            self.files(id)
                .save_events(&pgcf::EventsRecord::of(settings, true))?;
            crate::timing::emit_event(serde_json::json!({
                "event": "events_schema_conflict", "database_id": id,
            }));
            return Ok(pgcf::Installed::Conflict);
        }
        pgcf::configure(&session, settings).await?;
        self.files(id)
            .save_events(&pgcf::EventsRecord::of(settings, false))?;
        Ok(pgcf::Installed::Done)
    }

    /// Makes the platform schema of the database what `entry` wants, at a wake or a refresh (plan
    /// database-events-and-schedules 4.5, D17). A record that matches needs no session, and a
    /// recorded conflict is kept unless `retry_conflict` asks for another check. Never an error:
    /// a database without events must not lose a wake to this.
    pub(crate) async fn refresh_events(
        &self,
        db: &Db,
        entry: &Entry,
        retry_conflict: bool,
    ) -> Refresh {
        let wanted = self.event_settings(entry);
        let held = match self.files(&db.id).load_events() {
            Ok(held) => held,
            Err(error) => return events_not_installed(&db.id, &error.into()),
        };
        if held.as_ref() == Some(&pgcf::EventsRecord::of(&wanted, false)) {
            return Refresh::Unchanged;
        }
        if held.as_ref() == Some(&pgcf::EventsRecord::of(&wanted, true)) && !retry_conflict {
            return Refresh::Conflict;
        }
        // The schema of this revision is there, not a conflict: only its epoch and limits differ.
        let installed = held
            .as_ref()
            .is_some_and(|record| record.schema == pgcf::SCHEMA_REVISION && !record.conflict);
        if installed {
            return match self.configure_events(&db.id, &wanted).await {
                Ok(pgcf::Installed::Done) => Refresh::Installed,
                Ok(pgcf::Installed::Conflict) => Refresh::Conflict,
                Err(error) => events_not_installed(&db.id, &error),
            };
        }
        match self.install_events(&db.id, &wanted, false).await {
            Ok(pgcf::Installed::Done) => Refresh::Installed,
            Ok(pgcf::Installed::Conflict) => Refresh::Conflict,
            Err(error) => events_not_installed(&db.id, &error),
        }
    }

    /// A base backup of the running database into its archive, and its newest DONE backup of the
    /// timeline it is on (plan 7.6); a standby passes no timeline, since it follows its primary's
    /// from its own last restartpoint on. A backup counts only when `backup.info` says DONE.
    pub(crate) async fn take_backup(
        &self,
        database: &crate::archive::job::Database,
        store: &Store,
        timeline: Option<u32>,
    ) -> Result<state::Backup, &'static str> {
        let credential = self
            .credentials
            .get(&store.scope, unix_seconds())
            .map_err(|_| "archive_unusable")?;
        let job = Job::base_backup(store, database);
        let outcome = self
            .jobs
            .run(database, &job, &credential, None)
            .await
            .map_err(|_| build_failed!())?;
        if !outcome.succeeded() {
            log_failed_job(
                "base_backup_failed",
                &database.id,
                "backup",
                &outcome,
                &credential,
            );
            return Err("build_failed");
        }
        let listing = self
            .jobs
            .run(database, &Job::backup_list(store), &credential, None)
            .await
            .map_err(|_| build_failed!())?;
        let backups = listing
            .succeeded()
            .then(|| facts::parse_backup_list(&listing.stdout).ok())
            .flatten()
            .ok_or_else(|| build_failed!())?;
        facts::newest_done(&backups)
            .filter(|backup| timeline.is_none_or(|timeline| backup.timeline == timeline))
            .and_then(|backup| {
                Some(state::Backup {
                    backup_id: backup.backup_id.clone(),
                    timeline: backup.timeline,
                    completed_at: facts::timestamp(backup.completed_at_ms?),
                })
            })
            .ok_or_else(|| build_failed!())
    }

    /// The base backup that is due of a database that runs (plan 7.6): before an idle sleep, or
    /// daily while a database stays awake, whatever its configured idle time. A
    /// database is never woken for one. It is put off, and the database is not put to sleep
    /// without it (`Backup::PutOff`), in the first minute after any database on the node became
    /// ready and while a start is queued or in flight on the node, so that the first statements
    /// of a cold database do not share the disk and the CPU with a backup (`backup_waits`); the
    /// next idle pass asks again, and after the longest wait the backup is taken whatever the
    /// node does. WAL archiving goes on meanwhile.
    pub(crate) async fn backup_if_due(
        &self,
        db: &Db,
        entry: &Entry,
    ) -> Result<Backup, &'static str> {
        let now = super::now_ms();
        let (held, failed, put_off) = {
            let view = db.view();
            (
                view.state.as_ref().and_then(|state| state.backup.clone()),
                view.backup_failed_ms,
                view.backup_put_off_ms,
            )
        };
        if failed.is_some_and(|failed| now - failed < BACKUP_RETRY_MS) {
            return Ok(Backup::NotTaken);
        }
        let socket = self.layout().socket_directory(&db.id);
        let session = postgres::agent(&socket)
            .await
            .map_err(|_| "backup_failed")?;
        let identity = sleep::system(&session).await.ok_or("backup_failed")?;
        drop(session);
        let timeline = u32::try_from(identity.timeline).map_err(|_| "backup_failed")?;
        if !backup_due(held.as_ref(), Some(timeline), now) {
            if put_off.is_some() {
                self.set(db, |view| view.backup_put_off_ms = None);
            }
            return Ok(Backup::NotTaken);
        }
        let wakes = self
            .admission
            .snapshot()
            .await
            .map_or(0, |awake| awake.starting + awake.queued);
        let newest_ready = self.newest_ready_ms();
        if backup_waits(newest_ready, wakes, put_off, now) {
            if put_off.is_none() {
                self.set(db, |view| view.backup_put_off_ms = Some(now));
                crate::timing::emit_event(serde_json::json!({
                    "event": "backup_put_off", "database_id": db.id,
                    "wakes_on_node": wakes,
                    "age_of_newest_ready_ms": newest_ready.map(|since| now - since),
                }));
            }
            return Ok(Backup::PutOff);
        }
        // Minutes for a large database, under the flow of a database that is served: a burst of a
        // wake does not wait behind it (plan 4.4).
        self.end_burst(db).await;
        let taken = async {
            let account = self.machine.account(&db.id).ok_or("backup_failed")?;
            let store = self
                .store(&entry.archive_path, Access::ReadWrite)
                .ok_or("archive_unusable")?;
            let volume = Self::volume_id(entry).ok_or("backup_failed")?;
            let backup = self
                .take_backup(
                    &self.job_database(&volume, &account.name),
                    &store,
                    Some(timeline),
                )
                .await?;
            self.save_state(db, |state| state.backup = Some(backup))
                .map_err(|_| "backup_failed")
        }
        .await;
        self.set(db, |view| {
            view.backup_failed_ms = taken.is_err().then_some(now);
            view.backup_put_off_ms = None;
        });
        taken.map(|()| Backup::Taken)
    }

    /// Builds the storage generation `entry.origin` names. Ready follows only the first base
    /// backup. The error is the node contract's.
    ///
    /// A build that began and failed is abandoned (`abandon_build`) and not begun again in this
    /// run: the page names the build until the API has ended its operation, and a build that
    /// began again could end ready on the node while the API, which failed the operation, refuses
    /// that report. The database stays in its error until it is deleted, or retired by the order
    /// that ends a move. Once the operation of a restore or a create has failed the page names no
    /// origin, so an agent that restarted finds nothing of the database and reports
    /// `volume_missing`; it builds nothing. A build that was refused before it began (the previous
    /// generation is still held) is no failed build: nothing was written, and the next pull tries
    /// it again.
    ///
    /// A build whose archive credential, its own or its source's, was not delivered at this pull
    /// has not begun either: it says nothing and the next pull tries it again
    /// (`credential_wait`), `Err("credential_not_delivered")`, which is no error of the contract.
    /// The pull that begins or resumes a build is also the one that reads the credentials, and
    /// the first one after a start reads every credential of the node; a read that failed once is
    /// made again.
    pub(crate) async fn build(
        self: &Arc<Self>,
        db: &Arc<Db>,
        entry: &Entry,
    ) -> Result<(), &'static str> {
        let origin = entry.origin.clone().ok_or_else(|| build_failed!())?;
        if matches!(origin, Origin::Rehydrate(_))
            && let Some(held) = self.files(&db.id).load().map_err(|_| build_failed!())?
            && held.storage_generation == entry.storage_generation
            && held.cold_snapshot_serving
        {
            // A stale staging page can never overwrite a generation that has served clients.
            self.set(db, |view| view.state = Some(held));
            return Ok(());
        }
        if let Err(error) = self.prepare_replacement(entry).await {
            if error == super::replacement::CLEANUP_PENDING {
                return Err(error);
            }
            self.set(db, |view| {
                view.phase = Phase::Error;
                view.error = Some(error);
                view.writer = None;
            });
            return Err(error);
        }
        let source = match &origin {
            Origin::Create | Origin::Rehydrate(_) => None,
            Origin::Restore(source)
            | Origin::Move(source, _)
            | Origin::Replace(source, _, _)
            | Origin::ReplaceRollback(source, _, _, _) => Some(source),
        };
        if self.waits_for_credential(db, entry, source) {
            return Err("credential_not_delivered");
        }
        self.set(db, |view| {
            view.phase = Phase::Building;
            view.error = None;
            view.writer = None;
            view.adopted = true;
        });
        // Before anything is written: the record of the generation that is released stays what
        // it is until it has been, so that a build that was refused is released again.
        let released = self.release_previous_generation(entry).await;
        if released && entry.replaces_storage() {
            // The journal is durable and the original writer is proven, stopped and detached.
            // The target's ready report can cut over without a stale source move hold.
            self.set(db, |view| view.moving = None);
        }
        let mut attempt = 1;
        let built = loop {
            let result = if !released {
                Err("build_failed")
            } else {
                match origin.clone() {
                    Origin::Create => self.build_create(db, entry).await,
                    Origin::Restore(source) => self.build_restored(db, entry, &source, None).await,
                    Origin::Replace(source, _, _) => {
                        self.build_restored(db, entry, &source, None).await
                    }
                    Origin::Move(source, end) => {
                        self.build_restored(db, entry, &source, Some(end)).await
                    }
                    Origin::Rehydrate(source) => self.build_rehydrated(db, entry, &source).await,
                    Origin::ReplaceRollback(source, _, record, _) => {
                        let end = End {
                            system_identifier: record.system_identifier,
                            timeline: record.timeline,
                            last_segment: record.last_archived_segment,
                        };
                        self.build_restored(db, entry, &source, Some(end)).await
                    }
                }
            };
            if result != Err(RECOVERY_FETCH_TIMEOUT) {
                break result;
            }
            // A client timeout does not prove the transient systemd job ended. Stop only this
            // target's prior fetch jobs before rebuilding or finally abandoning its files.
            if self
                .jobs
                .stop_earlier(&entry.id, crate::archive::job::Kind::WalFetch)
                .await
                .is_err()
            {
                break Err("archive_unusable");
            }
            if attempt == RECOVERY_ATTEMPTS {
                break Err("archive_unusable");
            }
            attempt += 1;
            crate::timing::log_line(serde_json::json!({
                "event":"restore_fetch_retry", "database_id":entry.id,
                "operation":entry.operation, "attempt":attempt, "attempt_limit":RECOVERY_ATTEMPTS,
            }));
            tokio::time::sleep(self.timing.recovery_retry).await;
        };
        match built {
            Ok(()) => Ok(()),
            Err(error) => {
                if matches!(origin, Origin::Rehydrate(_)) {
                    // Preserve every cold target's journal until Cloudflare explicitly retires
                    // it. A generic first-backup/start/archive error may occur AFTER PGstart;
                    // forgetting that intent would let a restart rewind the same WAL prefix.
                    self.set(db, |view| {
                        view.phase = Phase::Error;
                        view.error = Some(error);
                        view.writer = None;
                    });
                    return Err(error);
                }
                let rollback = self.replacement_rollback(entry);
                // Report a failure only after it survives a restart. Rollback failures remain
                // retryable at this same forward generation; the source is never removed.
                if released && self.fail_replacement(entry).is_err() {
                    self.set(db, |view| {
                        view.phase = Phase::Error;
                        view.error = Some("build_failed");
                    });
                    return Err("build_failed");
                }
                crate::timing::emit_event(serde_json::json!({
                    "event": "build_failed", "database_id": db.id,
                    "operation": entry.operation, "error": error,
                }));
                let forgotten = if released {
                    self.abandon_build(entry).await;
                    self.forget_state(&db.id, entry.storage_generation)
                } else {
                    false
                };
                self.set(db, |view| {
                    view.phase = Phase::Error;
                    view.error = Some(error);
                    if released && !rollback {
                        view.abandoned_build = Some(entry.archive_path.clone());
                    }
                    if forgotten {
                        view.state = None;
                    }
                });
                Err(error)
            }
        }
    }

    /// Whether the build waits for an archive credential (its own, or its source's) that has not
    /// been delivered, and has not waited for it for `Timing::credential_wait` yet. Past that wait
    /// the build is begun, and fails with `archive_unusable` like any build without its archive.
    pub(super) fn waits_for_credential(
        &self,
        db: &Db,
        entry: &Entry,
        source: Option<&Source>,
    ) -> bool {
        // An endpoint is shared by the scopes of its archive path. In particular, a retained
        // source writer credential does not supply the read-only credential of its replacement.
        let usable = |path: &str, access| {
            self.store(path, access)
                .is_some_and(|store| self.credentials.get(&store.scope, unix_seconds()).is_ok())
        };
        let delivered = usable(&entry.archive_path, Access::ReadWrite)
            && source.is_none_or(|source| usable(&source.path, Access::ReadOnly));
        let now = super::now_ms();
        let wait = i64::try_from(self.timing.credential_wait.as_millis()).unwrap_or(i64::MAX);
        let mut view = db.view();
        if delivered {
            view.credential_missing_since_ms = None;
            return false;
        }
        let first = view.credential_missing_since_ms.is_none();
        let since = *view.credential_missing_since_ms.get_or_insert(now);
        let waits = now - since < wait;
        // The wait is over: the build begins and fails, and the next build starts its own wait.
        if !waits {
            view.credential_missing_since_ms = None;
        }
        drop(view);
        if first {
            crate::timing::emit_event(serde_json::json!({
                "event": "build_waits_for_credential", "database_id": db.id,
                "operation": entry.operation, "waits": waits,
            }));
        }
        waits
    }

    /// Removes the node's files of a database (its state and the upload logs) when they are those
    /// of the storage generation that was built. A build that failed before it wrote its own
    /// (no credential for its archive had arrived, so `begin_state` never ran) finds the files of
    /// the generation the database is served from: a move target on the node of its source. They
    /// are the source's proof and stay. `true` when they were removed.
    pub(super) fn forget_state(&self, id: &str, storage_generation: u64) -> bool {
        let files = self.files(id);
        match files.load() {
            Ok(Some(state)) if state.storage_generation == storage_generation => {
                files.forget_generation(storage_generation).is_ok()
            }
            _ => false,
        }
    }

    /// Stops the unit of a build that failed and deletes its volume, and its user with the
    /// database's last volume. A move on the node of its source leaves the source's volume, whose
    /// files the user owns: the user, and its uid, go only with the database's last volume. The
    /// restore executor has abandoned its own build already (`Host::abandon`); doing it again
    /// finds nothing.
    pub(super) async fn abandon_build(&self, entry: &Entry) {
        let _ = self.machine.stop(&entry.id).await;
        self.admission.stopped(&entry.id);
        self.table.remove(&entry.id);
        if let Some(volume) = Self::volume_id(entry) {
            let _ = self
                .machine
                .remove_volume(
                    &volume,
                    Removal::DatabaseDeleted {
                        storage_generation: entry.storage_generation,
                    },
                )
                .await;
        }
        let others = self.machine.inventory().await.map(|inventory| {
            inventory
                .volumes
                .iter()
                .any(|volume| volume.id.database() == entry.id)
        });
        if matches!(others, Ok(false)) {
            let _ = std::fs::remove_dir_all(self.layout().socket_directory(&entry.id));
            let _ = self.machine.remove_account(&entry.id).await;
        }
    }

    /// The state file of a build that begins: a new generation, or the one a crash or a restart of
    /// the agent left behind. `true` for the latter: the build was begun before, and what it left
    /// on the node is not trusted.
    pub(super) fn begin_state(&self, db: &Db, entry: &Entry) -> Result<bool, &'static str> {
        let held = self.files(&db.id).load().map_err(|_| build_failed!())?;
        let held = held.filter(|state| state.storage_generation == entry.storage_generation);
        let resumed = held.is_some();
        let state = held.unwrap_or_else(|| DatabaseState::new(entry.storage_generation));
        self.files(&db.id)
            .save(&state)
            .map_err(|_| build_failed!())?;
        self.set(db, |view| view.state = Some(state));
        Ok(resumed)
    }

    /// Creates the user, the volume and its directories: the same for every origin. The size of
    /// the new filesystem is read into the view (`read_filesystem`), so that the observation of
    /// the database that this build ends with tells it.
    pub(super) async fn provision(
        &self,
        db: &Db,
        entry: &Entry,
    ) -> Result<(Account, VolumeId), &'static str> {
        let id = &entry.id;
        let volume = Self::volume_id(entry).ok_or_else(|| build_failed!())?;
        let account = self
            .machine
            .ensure_account(id)
            .await
            .map_err(|_| build_failed!())?;
        self.machine
            .create_volume(
                &volume,
                entry.volume_bytes(),
                &account,
                &self.policy().storage,
            )
            .await
            .map_err(|error| volume_error(&error))?;
        self.read_filesystem(db, &volume)
            .await
            .map_err(|_| build_failed!())?;
        self.machine
            .prepare_socket_directory(id, &account)
            .map_err(|_| build_failed!())?;
        Ok((account, volume))
    }

    async fn build_create(
        self: &Arc<Self>,
        db: &Arc<Db>,
        entry: &Entry,
    ) -> Result<(), &'static str> {
        let id = &entry.id;
        let store = self
            .store(&entry.archive_path, Access::ReadWrite)
            .ok_or("archive_unusable")?;
        let _ = self.begin_state(db, entry)?;
        let (account, volume) = self.provision(db, entry).await?;
        let job_database = self.job_database(&volume, &account.name);
        // The archive path is the database's own and must hold nothing but backups of the cluster
        // on this volume: a generation never writes into an archive that holds something else
        // (barman overwrites without asking). The first base backup is the last step before the
        // state says built, so a build that stopped there finds its own backup and goes on.
        let credential = self
            .credentials
            .get(&store.scope, unix_seconds())
            .map_err(|_| "archive_unusable")?;
        let listing = self
            .jobs
            .run(&job_database, &Job::backup_list(&store), &credential, None)
            .await
            .map_err(|_| "archive_unusable")?;
        if !listing.succeeded() {
            return Err("archive_unusable");
        }
        let backups = facts::parse_backup_list(&listing.stdout).map_err(|_| "archive_unusable")?;
        let local = local_system_identifier(&self.layout().volume(id));
        if !archive_is_free_or_own(&backups, local.as_deref()) {
            return Err("prefix_not_empty");
        }
        // The cluster. A data directory a crash left half made is made again: no client has been
        // near it.
        let data = self.layout().data(id);
        if !data.join("PG_VERSION").exists() {
            match std::fs::remove_dir_all(&data) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err("build_failed");
                }
                _ => {}
            }
            self.machine
                .initdb(&account, &data)
                .await
                .map_err(|_| build_failed!())?;
        }
        let config = self
            .write_configuration(entry, &account)
            .map_err(|_| build_failed!())?;
        self.save_state(db, |state| state.config = Some(config))
            .map_err(|_| build_failed!())?;
        self.ensure_archive(db, entry);
        let (started, ..) = self
            .start_unit(
                db,
                entry,
                StartAs {
                    kind: "create",
                    generation: entry.generation,
                    operation: Some(&entry.operation),
                },
                None,
            )
            .await
            .map_err(|failure| match failure {
                StartFailure::Refused(_) => "storage_full",
                _ => "start_failed",
            })?;
        // The roles, the backup role and the database of the tenant.
        let session = postgres::agent(&self.layout().socket_directory(id))
            .await
            .map_err(|_| build_failed!())?;
        roles::ensure_backup_role(&session)
            .await
            .map_err(|_| build_failed!())?;
        let applied = roles::apply(&session, None, &entry.roles, &Default::default(), false)
            .await
            .map_err(|_| build_failed!())?;
        roles::ensure_database(&session, id, roles::OWNER_ROLE)
            .await
            .map_err(|_| build_failed!())?;
        // The platform schema is in place before the first base backup, which must hold it.
        let events = self
            .install_events(id, &self.event_settings(entry), false)
            .await
            .map_err(|_| build_failed!())?;
        if events != pgcf::Installed::Done {
            return Err(build_failed!());
        }
        // The schema's tuples have no hint bits yet. Their first reads after the first base backup's
        // checkpoint would write them as WAL, a segment the sleep proof then finds unarchived. The
        // database is new and empty of tenant data, so the VACUUM is cheap.
        let tenant = pgcf::connect(&self.layout().socket_directory(id), id, None)
            .await
            .map_err(|_| build_failed!())?;
        managed_extensions::install(&tenant, &entry.managed_extensions)
            .await
            .map_err(|_| build_failed!())?;
        tenant
            .batch_long("VACUUM")
            .await
            .map_err(|_| build_failed!())?;
        drop(tenant);
        let identity = sleep::system(&session)
            .await
            .ok_or_else(|| build_failed!())?;
        drop(session);
        let timeline = u32::try_from(identity.timeline).map_err(|_| build_failed!())?;
        // Ready only when the first base backup is DONE.
        let backup = self
            .take_backup(&job_database, &store, Some(timeline))
            .await?;
        self.save_state(db, |state| {
            state.built = true;
            state.roles = applied.revisions;
            state.backup = Some(backup);
            state.record = None;
            state.resources = Some(resources(entry));
        })
        .map_err(|_| build_failed!())?;
        let writer = writer_of(&started).ok_or_else(|| build_failed!())?;
        self.set(db, |view| {
            view.phase = Phase::Ready;
            view.writer = Some(writer);
            view.awake_since_ms = Some(super::now_ms());
            view.roles_removed = applied.removed;
            view.roles_blocked = applied.blocked;
        });
        let _ = volume;
        self.after_ready(db).await;
        Ok(())
    }

    fn grant_cold_serving(
        &self,
        db: &Db,
        entry: &Entry,
        writer: pgcf_native_protocol::agent::Writer,
    ) -> Result<(), &'static str> {
        let mut result = Ok(());
        self.set(db, |view| {
            if view.entry.as_ref().is_none_or(|current| {
                current.generation != entry.generation
                    || current.operation != entry.operation
                    || current.storage_generation != entry.storage_generation
            }) {
                return;
            }
            let Some(mut state) = view.state.clone() else {
                result = Err("cold_activation_uncertain");
                return;
            };
            if state.cold_snapshot_committed {
                return;
            }
            if state.storage_generation != entry.storage_generation
                || !state.built
                || !state.cold_snapshot_start_intent
                || state.cold_snapshot_target_operation.as_deref() != Some(entry.operation.as_str())
                || state.cold_snapshot_restore.is_none()
            {
                result = Err("cold_activation_uncertain");
                return;
            }
            state.cold_snapshot_serving = true;
            if self.files(&db.id).save(&state).is_err() {
                result = Err("cold_activation_uncertain");
                return;
            }
            // The fsynced latch, the exact inspected invocation and readiness become visible
            // together. There is no intermediate final-ready report naming the old writer.
            view.state = Some(state);
            view.phase = Phase::Ready;
            view.error = None;
            view.writer = Some(writer);
            view.awake_since_ms = Some(super::now_ms());
        });
        result
    }

    /// A staged target may publish its higher-generation route only after the native process is
    /// positively healthy. Once the durable serving latch was written, uncertainty must be fenced
    /// and retried by Cloudflare on a NEW storage generation, never by recopying this one.
    pub(crate) async fn activate_cold(
        self: &Arc<Self>,
        db: &Arc<Db>,
        entry: &Entry,
    ) -> Result<(), &'static str> {
        let state = db
            .view()
            .state
            .clone()
            .filter(|state| state.storage_generation == entry.storage_generation)
            .ok_or("cold_activation_uncertain")?;
        if state.cold_snapshot_start_intent && !db.view().adopted {
            return Err("cold_snapshot_restart_required");
        }
        let source = state
            .cold_snapshot_source
            .clone()
            .ok_or("cold_activation_uncertain")?;
        if state.cold_snapshot_target_operation.as_deref() != Some(entry.operation.as_str()) {
            return Err("cold_activation_uncertain");
        }
        let unit = self
            .machine
            .unit(&entry.id)
            .await
            .map_err(|_| "cold_activation_uncertain")?;
        let healthy = if state.built
            && state.backup.is_some()
            && state.cold_snapshot_restore.is_some()
            && unit.active.awake()
        {
            match self.machine.wait_started(&entry.id).await {
                Ok(started) => {
                    let session = postgres::agent(&self.layout().socket_directory(&entry.id))
                        .await
                        .map_err(|_| "cold_activation_uncertain")?;
                    let identity = sleep::system(&session)
                        .await
                        .ok_or("cold_activation_uncertain")?;
                    let recovery = session
                        .query("SELECT pg_catalog.pg_is_in_recovery()", &[])
                        .await
                        .map_err(|_| "cold_activation_uncertain")?;
                    if identity.identifier != source.end.system_identifier
                        || u32::try_from(identity.timeline).ok() != Some(source.end.timeline)
                        || recovery[0]
                            .try_get::<_, bool>(0)
                            .map_err(|_| "cold_activation_uncertain")?
                    {
                        return Err("cold_activation_uncertain");
                    }
                    Some(started)
                }
                Err(_) => None,
            }
        } else {
            None
        };
        if let Some(started) = healthy {
            if !self.ensure_archive(db, entry) {
                return Err("archive_unusable");
            }
            let writer = writer_of(&started).ok_or("cold_activation_uncertain")?;
            self.grant_cold_serving(db, entry, writer)
        } else {
            if state.cold_snapshot_start_intent || state.cold_snapshot_serving {
                return Err("cold_snapshot_restart_required");
            }
            let mut staging = entry.clone();
            staging.origin = Some(Origin::Rehydrate(source));
            self.build(db, &staging).await?;
            let writer = db
                .view()
                .writer
                .clone()
                .ok_or("cold_activation_uncertain")?;
            self.grant_cold_serving(db, entry, writer)
        }
    }

    /// Restore the complete clean PGDATA image. Archive recovery is deliberately never involved:
    /// PostgreSQL would discard UNLOGGED relations before replaying the source WAL.
    async fn build_rehydrated(
        self: &Arc<Self>,
        db: &Arc<Db>,
        entry: &Entry,
        source: &ColdSnapshotSource,
    ) -> Result<(), &'static str> {
        if source.database_id != entry.id
            || source.source_storage_generation >= entry.storage_generation
        {
            return Err("identity_mismatch");
        }
        let store = self
            .store(&entry.archive_path, Access::ReadWrite)
            .ok_or("archive_unusable")?;
        let resumed = self.begin_state(db, entry)?;
        if db
            .view()
            .state
            .as_ref()
            .is_some_and(|state| state.cold_snapshot_start_intent)
        {
            return Err("cold_snapshot_restart_required");
        }
        let before = self
            .machine
            .unit(&entry.id)
            .await
            .map_err(|_| "cold_activation_uncertain")?;
        if !matches!(
            before.active,
            crate::units::ActiveState::Inactive | crate::units::ActiveState::Failed
        ) || before.main_pid.is_some()
            || (resumed
                && !self
                    .jobs
                    .absent(&entry.id)
                    .await
                    .map_err(|_| "cold_activation_uncertain")?)
        {
            return Err("cold_activation_uncertain");
        }
        let (account, volume) = self.provision(db, entry).await?;
        let database = self.job_database(&volume, &account.name);
        let data = database.data_directory();
        // Fresh Cloudflare desired state still stages this target, and no PostgreSQL start was
        // attempted. A partial download is safe to replace; a started attempt needs a new SG.
        match std::fs::remove_dir_all(&data) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err("build_failed"),
            _ => {}
        }
        self.save_state(db, |state| {
            state.built = false;
            state.record = None;
            state.backup = None;
            state.cold_snapshot_restore = None;
            state.cold_snapshot_target_operation = Some(entry.operation.clone());
            state.cold_snapshot_source = Some(source.clone());
            state.cold_snapshot_serving = false;
            state.cold_snapshot_committed = false;
        })
        .map_err(|_| build_failed!())?;
        let transport = self
            .cold_snapshot_transport(&source.snapshot_operation)
            .map_err(|_| "archive_unusable")?;
        let slot = self
            .jobs
            .snapshot_slot()
            .await
            .map_err(|_| "archive_unusable")?;
        let manifest = cold_snapshot::restore_and_verify(
            &data, &source.binding(), &source.manifest_sha256, transport.as_ref(), Some((account.uid, account.gid)),
        ).await.map_err(|reason| {
            crate::timing::emit_event(serde_json::json!({"event":"cold_snapshot_restore_failed","database_id":entry.id,"operation":entry.operation,"reason":reason}));
            "archive_unusable"
        })?;
        if manifest.encode().map_err(|_| "archive_unusable")?.len() as u64 != source.manifest_bytes
        {
            return Err("archive_unusable");
        }
        let control = cold_snapshot::verify_data(&data, &manifest)
            .await
            .map_err(|_| "archive_unusable")?;
        proof::wake_check(Some(&source.end), &database.volume).map_err(|_| "identity_mismatch")?;
        let attestation = state::ColdSnapshotRestore {
            snapshot_operation: source.snapshot_operation.clone(),
            manifest_sha256: source.manifest_sha256.clone(),
            system_identifier: control.control.system_identifier,
            timeline: control.control.timeline,
            checkpoint_lsn: pg_control::Lsn(control.checkpoint).to_string(),
            verified_at: facts::timestamp(super::now_ms()),
        };
        self.save_state(db, |state| {
            state.cold_snapshot_restore = Some(attestation);
            state.cold_snapshot_target_operation = Some(entry.operation.clone());
        })
        .map_err(|_| build_failed!())?;
        // Only after every captured byte and the original shutdown checkpoint are proven may
        // node-owned configuration change. No recovery signal or restore command is introduced.
        write_owned(&data, "postgresql.auto.conf", "", &account).map_err(|_| build_failed!())?;
        write_owned(&data, "pgcf-recovery.conf", "", &account).map_err(|_| build_failed!())?;
        let rearmed = rearm_snapshot_archive(&data, &account).map_err(|_| "archive_unusable")?;
        drop(slot);
        self.ensure_archive(db, entry);
        let host = Rebuild {
            core: self.clone(),
            db: db.clone(),
            entry: entry.clone(),
            account,
            source_database: entry.id.clone(),
            started: std::sync::Mutex::new(None),
            applied: std::sync::Mutex::new(None),
        };
        self.save_state(db, |state| state.cold_snapshot_start_intent = true)
            .map_err(|_| build_failed!())?;
        host.start().await.map_err(|_| "start_failed")?;
        let restored = host.promoted().await.map_err(|_| "identity_mismatch")?;
        if restored.in_recovery
            || restored.system_identifier != source.end.system_identifier
            || restored.timeline != source.end.timeline
        {
            return Err("identity_mismatch");
        }
        let upload_log = self.files(&entry.id).upload_log(entry.storage_generation);
        tokio::time::timeout(self.timing.archive_wait, async {
            loop {
                let uploaded = upload_log.entries().map_err(|_| "archive_unusable")?;
                if rearmed.iter().all(|name| {
                    uploaded.contains(name)
                        && data
                            .join("pg_wal/archive_status")
                            .join(format!("{name}.done"))
                            .is_file()
                }) {
                    return Ok::<(), &'static str>(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| "archive_unusable")??;
        let backup = self
            .take_backup(&database, &store, Some(restored.timeline))
            .await?;
        let applied = host
            .applied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| build_failed!())?;
        self.save_state(db, |state| {
            state.built = true;
            state.roles = applied.revisions;
            state.resources = Some(resources(entry));
            state.backup = Some(backup);
            state.record = None;
        })
        .map_err(|_| build_failed!())?;
        let started = host
            .started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| build_failed!())?;
        let writer = writer_of(&started).ok_or_else(|| build_failed!())?;
        self.set(db, |view| {
            view.phase = Phase::Ready;
            view.writer = Some(writer);
            view.awake_since_ms = Some(super::now_ms());
        });
        self.after_ready(db).await;
        Ok(())
    }

    /// A restore, a point-in-time restore or a move target (plan 7.8, 9.5): the executor of the
    /// archive module over this database's unit and connection.
    async fn build_restored(
        self: &Arc<Self>,
        db: &Arc<Db>,
        entry: &Entry,
        source: &Source,
        end: Option<End>,
    ) -> Result<(), &'static str> {
        let id = &entry.id;
        let store = self
            .store(&entry.archive_path, Access::ReadWrite)
            .ok_or("archive_unusable")?;
        let from = self
            .store(&source.path, Access::ReadOnly)
            .ok_or("archive_unusable")?;
        let resumed = self.begin_state(db, entry)?;
        let (account, volume) = self.provision(db, entry).await?;
        // The agent that began this build went away with the units it started (a release restarts
        // it): the PostgreSQL of the recovery may run on the data directory that the restore
        // empties and fetches again (`Restorer::begin_afresh`), and it is stopped first. The
        // previous generation is released (`build`), so a unit of this database is this build's.
        if resumed && !self.stop_unit(&entry.id).await {
            return Err("build_failed");
        }
        // The restore writes the generation it builds: its device, whatever the database's link
        // names.
        let job_database = self.job_database(&volume, &account.name);
        let upload_log = self.files(id).upload_log(entry.storage_generation);
        let host = Rebuild {
            core: self.clone(),
            db: db.clone(),
            entry: entry.clone(),
            account: account.clone(),
            source_database: source.database_id.clone(),
            started: std::sync::Mutex::new(None),
            applied: std::sync::Mutex::new(None),
        };
        let restorer = Restorer {
            table: &self.table,
            jobs: &self.jobs,
            credentials: &self.credentials,
            fetch_command: &self.layout().fetch_command,
        };
        let order = Order {
            database: &job_database,
            memory_mib: entry.memory_mib,
            max_connections: entry.max_connections,
            uid: account.uid,
            gid: account.gid,
            source: &from,
            backup_id: &source.backup_id,
            target_time: source.target_time.as_deref(),
            end: end.as_ref(),
            store: &store,
            upload_log: &upload_log,
            operation: &entry.operation,
            standby: false,
            resumed,
        };
        // A failure is the executor's abandoned build: stopped, volume and user gone (`build`).
        let backup = restorer.run(&order, &host).await?;
        let completed = backup
            .completed_at_ms
            .map(facts::timestamp)
            .ok_or_else(|| build_failed!())?;
        let applied = host
            .applied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| build_failed!())?;
        self.save_state(db, |state| {
            state.built = true;
            state.roles = applied.revisions;
            state.resources = Some(resources(entry));
            state.backup = Some(state::Backup {
                backup_id: backup.backup_id.clone(),
                timeline: backup.timeline,
                completed_at: completed,
            });
            state.record = None;
        })
        .map_err(|_| build_failed!())?;
        let started = host
            .started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| build_failed!())?;
        let writer = writer_of(&started).ok_or_else(|| build_failed!())?;
        self.set(db, |view| {
            view.phase = Phase::Ready;
            view.writer = Some(writer);
            view.awake_since_ms = Some(super::now_ms());
        });
        self.after_ready(db).await;
        Ok(())
    }
}

/// The restore executor's view of the database being built.
struct Rebuild<M: Machine> {
    core: Arc<Core<M>>,
    db: Arc<Db>,
    entry: Entry,
    account: Account,
    /// The database name inside the restored cluster: the source's ID.
    source_database: String,
    started: std::sync::Mutex<Option<crate::units::Started>>,
    /// The roles as applied to the promoted database.
    applied: std::sync::Mutex<Option<roles::Report>>,
}
impl<M: Machine> Rebuild<M> {
    fn kind(&self) -> &'static str {
        if matches!(
            self.entry.origin,
            Some(Origin::Move(..) | Origin::Rehydrate(..))
        ) {
            "move"
        } else {
            "restore"
        }
    }
}
impl<M: Machine> Rebuild<M> {
    /// Starts the unit, through admission, and keeps who started.
    async fn start_unit(&self) -> Result<(), Failed> {
        let started = self
            .core
            .start_unit(
                &self.db,
                &self.entry,
                StartAs {
                    kind: self.kind(),
                    generation: self.entry.generation,
                    operation: Some(&self.entry.operation),
                },
                None,
            )
            .await
            .map_err(|_| Failed)?;
        *self
            .started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(started.0);
        Ok(())
    }
}
impl<M: Machine> Host for Rebuild<M> {
    async fn start(&self) -> Result<(), Failed> {
        // The restored files are the source's: replace the configuration before the start.
        let config = self
            .core
            .write_configuration(&self.entry, &self.account)
            .map_err(|_| Failed)?;
        self.core
            .save_state(&self.db, |state| state.config = Some(config))
            .map_err(|_| Failed)?;
        self.start_unit().await
    }

    async fn restart(&self) -> Result<(), Failed> {
        // The database stays admitted, so that no other start takes its memory in between, and
        // the unit's new invocation is the one the route names.
        self.core
            .machine
            .stop(&self.entry.id)
            .await
            .map_err(|_| Failed)?;
        self.start_unit().await
    }

    async fn reload(&self) -> Result<(), Failed> {
        let socket = self.core.layout().socket_directory(&self.entry.id);
        postgres::agent(&socket)
            .await
            .map_err(|_| Failed)?
            .batch("SELECT pg_catalog.pg_reload_conf()")
            .await
            .map_err(|_| Failed)
    }

    async fn promoted(&self) -> Result<Restored, Failed> {
        let core = &self.core;
        let socket = core.layout().socket_directory(&self.entry.id);
        let session = postgres::agent(&socket).await.map_err(|_| Failed)?;
        loop {
            let rows = session
                .query("SELECT pg_catalog.pg_is_in_recovery()", &[])
                .await
                .map_err(|_| Failed)?;
            if !rows[0].try_get::<_, bool>(0).map_err(|_| Failed)? {
                break;
            }
            // PostgreSQL pauses a recovery whose WAL raises a parameter above the settings it
            // runs with, and its postmaster stays up and ready: nothing resumes it, as the
            // recovery never targets a pause. The query fails when the recovery ended since the
            // one above, and the next pass finds that.
            if let Ok(rows) = session
                .query("SELECT pg_catalog.pg_get_wal_replay_pause_state()", &[])
                .await
                && rows[0].try_get::<_, String>(0).map_err(|_| Failed)? != "not paused"
            {
                return Err(Failed);
            }
            // The unit may have ended: a recovery that died is not promoted.
            if core
                .machine
                .unit(&self.entry.id)
                .await
                .map_or(true, |unit| !unit.active.awake())
            {
                return Err(Failed);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // The database is the new database's before its first backup: its name, its roles. A
        // build that finishes over the promoted database of the earlier run (`Resume::Finish`)
        // finds the name changed already; one that finds neither name has no tenant database.
        if self.source_database != self.entry.id {
            let names = vec![self.source_database.clone(), self.entry.id.clone()];
            let found: Vec<String> = session
                .query(
                    "SELECT datname::text FROM pg_catalog.pg_database WHERE datname::text = ANY($1)",
                    &[&names],
                )
                .await
                .map_err(|_| Failed)?
                .iter()
                .map(|row| row.try_get::<_, String>(0))
                .collect::<Result<_, _>>()
                .map_err(|_| Failed)?;
            if found.contains(&self.source_database) {
                session
                    .batch(&format!(
                        "ALTER DATABASE \"{}\" RENAME TO \"{}\"",
                        self.source_database, self.entry.id
                    ))
                    .await
                    .map_err(|_| Failed)?;
            } else if !found.contains(&self.entry.id) {
                return Err(Failed);
            }
        }
        let applied = roles::apply(
            &session,
            Some((
                &core.layout().socket_directory(&self.entry.id),
                &self.entry.id,
            )),
            &self.entry.roles,
            &Default::default(),
            true,
        )
        .await
        .map_err(|_| Failed)?;
        *self
            .applied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(applied);
        // The platform schema, before the promoted database's first backup. A restore or a
        // replacement starts its outbox empty, as its rows belong to its source; a move or a
        // rollback keeps them.
        let truncate = matches!(
            self.entry.origin,
            Some(Origin::Restore(..) | Origin::Replace(..))
        );
        core.install_events(&self.entry.id, &core.event_settings(&self.entry), truncate)
            .await
            .map_err(|_| Failed)?;
        // The timeline of the promotion is in the control file once its checkpoint is done.
        session.batch_long("CHECKPOINT").await.map_err(|_| Failed)?;
        let identity = sleep::system(&session).await.ok_or(Failed)?;
        Ok(Restored {
            in_recovery: false,
            system_identifier: identity.identifier,
            timeline: u32::try_from(identity.timeline).map_err(|_| Failed)?,
        })
    }

    async fn abandon(&self) {
        self.core.abandon_build(&self.entry).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::testing::{Rig, eventually},
        node_link::contract_valid,
        pg_control,
    };
    use pgcf_native_protocol::agent::Mode;
    use serde_json::{Value, json};
    use std::num::NonZeroU32;

    fn report(observation: Value) -> Value {
        json!({"observed_at": "2026-10-18T10:11:12.345Z", "databases": [observation], "orders": []})
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_first_backup_failure_retains_the_cold_start_intent_across_restart() {
        use crate::{agent::cold::tests::sleeping, link::Order};
        let Some(rig) = Rig::new("cold-backup-failure-intent").await else {
            return;
        };
        let gateway = rig.connect_gateway().await;
        let (request, db, mut entry) = sleeping(&rig).await;
        let id = db.id.clone();
        let retired = "op_rrrrrrrrrrrrrrrrrrrr";
        rig.core
            .apply(&Rig::page(
                vec![],
                vec![Order::Superseded {
                    operation: retired.into(),
                    database: id.clone(),
                    storage_generation: 1,
                    remove_volume: true,
                }],
            ))
            .await;
        eventually(30, "source retired", || {
            rig.core.pending_order(retired).is_some()
        })
        .await;
        let operation = "op_nnnnnnnnnnnnnnnnnnnn";
        let path = format!("s3://pgcf-eu/eu-dev/{id}/g2-{operation}");
        entry["generation"] = json!(entry["generation"].as_u64().unwrap() + 1);
        entry["storage_generation"] = json!(2);
        entry["operation"] = json!(operation);
        entry["archive"]["path"] = json!(path);
        entry["origin"] = json!({"kind":"rehydrate","source":request["source"]});
        entry["cold_snapshot_pending"] = true.into();
        rig.deliver(&path, "read_write");
        rig.fixture.set("backup-fail", "");
        rig.core
            .apply(&Rig::page(vec![entry.clone()], vec![]))
            .await;
        eventually(120, "target backup failure", || db.phase() == Phase::Error).await;
        assert!(
            rig.core.files(&id).load().unwrap().is_some_and(
                |state| state.storage_generation == 2 && state.cold_snapshot_start_intent
            ),
            "any failure after PGstart must keep the durable no-recopy boundary"
        );
        let reads = rig.cold_store.reads();
        let starts = rig
            .machine
            .calls()
            .into_iter()
            .filter(|call| call == &format!("start {id}"))
            .count();
        rig.fixture.clear("backup-fail");
        drop(db);
        drop(gateway);
        let rig = rig.restart().await;
        let _gateway = rig.connect_gateway().await;
        rig.deliver(&path, "read_write");
        rig.core.apply(&Rig::page(vec![entry], vec![])).await;
        let db = rig.core.db(&id);
        eventually(30, "same generation refused after restart", || {
            db.phase() == Phase::Error
        })
        .await;
        assert_eq!(db.view().error, Some("cold_snapshot_restart_required"));
        assert_eq!(
            rig.cold_store.reads(),
            reads,
            "never redownload into a used WAL prefix"
        );
        assert_eq!(
            rig.machine
                .calls()
                .into_iter()
                .filter(|call| call == &format!("start {id}"))
                .count(),
            starts
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_started_pending_cold_target_needs_retirement_and_a_new_storage_generation_after_crash()
     {
        use crate::{
            agent::cold::{VerificationCancellation, tests::sleeping},
            link::Order,
        };
        let Some(rig) = Rig::new("cold-target-retry-generation").await else {
            return;
        };
        let _gateway = rig.connect_gateway().await;
        let (request, db, mut entry) = sleeping(&rig).await;
        let verified = rig
            .core
            .verify_archive(&request, true, &VerificationCancellation::default())
            .await;
        assert_eq!(verified["status"], "verified", "{verified}");
        let id = db.id.clone();
        let retire_source = "op_rrrrrrrrrrrrrrrrrrrr";
        rig.core
            .apply(&Rig::page(
                vec![],
                vec![Order::Superseded {
                    operation: retire_source.into(),
                    database: id.clone(),
                    storage_generation: 1,
                    remove_volume: true,
                }],
            ))
            .await;
        eventually(30, "source retired", || {
            rig.core.pending_order(retire_source).is_some()
        })
        .await;
        let target = "op_nnnnnnnnnnnnnnnnnnnn";
        entry["generation"] = json!(entry["generation"].as_u64().unwrap() + 1);
        entry["storage_generation"] = json!(2);
        entry["operation"] = json!(target);
        entry["route_revision"] = json!(entry["route_revision"].as_u64().unwrap() + 1);
        let path = format!("s3://pgcf-eu/eu-dev/{id}/g2-{target}");
        entry["archive"]["path"] = json!(path);
        entry["origin"] = json!({"kind":"rehydrate","source":request["source"]});
        entry["cold_snapshot_pending"] = json!(true);
        rig.deliver(&path, "read_write");
        rig.core
            .apply(&Rig::page(vec![entry.clone()], vec![]))
            .await;
        eventually(120, "staged cold target", || {
            matches!(db.phase(), Phase::Ready | Phase::Error)
        })
        .await;
        assert_eq!(db.phase(), Phase::Ready, "{:?}", db.view().error);
        assert!(db.state().unwrap().cold_snapshot_start_intent);
        assert!(!db.state().unwrap().cold_snapshot_serving);
        let reads = rig.cold_store.reads();
        let starts = rig
            .machine
            .calls()
            .into_iter()
            .filter(|call| call == &format!("start {id}"))
            .count();
        // The build holds the database for a moment after `Ready`, and the watch passes over a
        // database that is held: the service looks again, this test looks once.
        drop(db.lock.lock().await);
        rig.machine.crash(&id);
        rig.core.watch_pass().await;
        eventually(30, "uncertain cold attempt refused", || {
            db.phase() == Phase::Error
        })
        .await;
        assert_eq!(db.view().error, Some("cold_snapshot_restart_required"));
        assert_eq!(
            rig.cold_store.reads(),
            reads,
            "a started generation is never rewound"
        );
        assert_eq!(
            rig.machine
                .calls()
                .into_iter()
                .filter(|call| call == &format!("start {id}"))
                .count(),
            starts,
            "no archive crash recovery"
        );
        let retire_target = "op_ssssssssssssssssssss";
        rig.core
            .apply(&Rig::page(
                vec![],
                vec![Order::Superseded {
                    operation: retire_target.into(),
                    database: id.clone(),
                    storage_generation: 2,
                    remove_volume: true,
                }],
            ))
            .await;
        eventually(30, "failed target retired", || {
            rig.core.pending_order(retire_target).is_some()
        })
        .await;
        let retried = "op_tttttttttttttttttttt";
        let next_path = format!("s3://pgcf-eu/eu-dev/{id}/g3-{retried}");
        entry["storage_generation"] = json!(3);
        entry["operation"] = json!(retried);
        entry["route_revision"] = json!(entry["route_revision"].as_u64().unwrap() + 1);
        entry["archive"]["path"] = json!(next_path);
        rig.deliver(&next_path, "read_write");
        rig.core.apply(&Rig::page(vec![entry], vec![])).await;
        eventually(120, "fresh generation restored", || {
            db.state().is_some_and(|s| s.storage_generation == 3)
                && matches!(db.phase(), Phase::Ready | Phase::Error)
        })
        .await;
        assert_eq!(db.phase(), Phase::Ready, "{:?}", db.view().error);
        assert!(rig.cold_store.reads() > reads);
        let session = postgres::connect(
            &rig.machine.layout().socket_directory(&id),
            settings::AGENT_ROLE,
            &id,
        )
        .await
        .unwrap();
        assert_eq!(
            session
                .query("SELECT id FROM snapshot_unlogged", &[])
                .await
                .unwrap()[0]
                .get::<_, i32>(0),
            42
        );
        assert_eq!(
            session
                .query("SELECT id FROM snapshot_logged", &[])
                .await
                .unwrap()[0]
                .get::<_, i32>(0),
            41
        );
    }

    #[test]
    fn a_due_base_backup_waits_for_a_wake_on_the_node_and_the_first_minute_after_one_but_not_for_ever()
     {
        let now = 50_000_000;
        let hours_ago = |hours: i64| Some(now - hours * 3_600_000);
        // A quiet node and a database that woke long ago, or whose wake is not known: it starts.
        assert!(!backup_waits(hours_ago(1), 0, None, now));
        assert!(!backup_waits(None, 0, None, now));
        // The minute after the newest database became ready: 59.999 s is inside it, 60 s is not.
        assert!(backup_waits(Some(now - 59_999), 0, None, now));
        assert!(!backup_waits(
            Some(now - BACKUP_AFTER_WAKE_MS),
            0,
            None,
            now
        ));
        // A start queued or in flight on the node, whichever database it is for.
        assert!(backup_waits(hours_ago(1), 1, None, now));
        assert!(backup_waits(hours_ago(1), 7, None, now));
        // Put off for the longest it may be, it starts whatever the node does; a moment less, not.
        let since = now - BACKUP_PUT_OFF_MAX_MS;
        assert!(!backup_waits(Some(now - 1), 3, Some(since), now));
        assert!(backup_waits(Some(now - 1), 3, Some(since + 1), now));
        assert!(!backup_waits(hours_ago(1), 0, Some(since + 1), now));
    }

    #[test]
    fn a_base_backup_is_due_without_one_of_the_timeline_or_after_a_day() {
        // 2026-10-18T10:00:00Z.
        let now = 1_792_317_600_000;
        let backup = |completed_at: &str| state::Backup {
            backup_id: "20261018T080000".into(),
            timeline: 2,
            completed_at: completed_at.into(),
        };
        let today = backup("2026-10-18T08:00:00.000Z");
        assert!(backup_due(None, Some(2), now));
        assert!(!backup_due(Some(&today), Some(2), now));
        assert!(!backup_due(Some(&today), None, now));
        assert!(backup_due(Some(&today), Some(3), now));
        assert!(!backup_due(
            Some(&backup("2026-10-17T10:00:00.001Z")),
            Some(2),
            now
        ));
        assert!(backup_due(
            Some(&backup("2026-10-17T10:00:00.000Z")),
            Some(2),
            now
        ));
        assert!(backup_due(Some(&backup("yesterday")), Some(2), now));
    }

    #[test]
    fn a_create_uses_an_archive_that_is_empty_or_holds_only_backups_of_the_cluster_on_its_volume() {
        let backup = |system_identifier: &str| facts::Backup {
            backup_id: "20261018T080000".into(),
            status: "DONE".into(),
            timeline: 1,
            system_identifier: system_identifier.into(),
            end_wal: None,
            completed_at_ms: None,
            segment_bytes: None,
        };
        assert!(archive_is_free_or_own(&[], None));
        assert!(archive_is_free_or_own(&[], Some("7697773764701949975")));
        let own = [backup("7697773764701949975"), backup("7697773764701949975")];
        assert!(archive_is_free_or_own(&own, Some("7697773764701949975")));
        // Another cluster's backup, one without an identifier, or no cluster on the volume.
        let mixed = [backup("7697773764701949975"), backup("7697781764826800331")];
        assert!(!archive_is_free_or_own(&mixed, Some("7697773764701949975")));
        assert!(!archive_is_free_or_own(
            &[backup("")],
            Some("7697773764701949975")
        ));
        assert!(!archive_is_free_or_own(&own, None));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_database_is_created_and_ready_only_with_its_first_base_backup() {
        let Some(rig) = Rig::new("create").await else {
            return;
        };
        let entry = rig.entry();
        let db = rig.core.db(&entry.id);
        assert!(rig.core.accept(&db, entry.clone()));
        let _flow = db.lock.lock().await;
        rig.core.build(&db, &entry).await.unwrap();

        // The volume, the user, the cluster and its configuration are the agent's.
        let layout = rig.machine.layout();
        assert!(rig.machine.has_account(&entry.id));
        assert_eq!(rig.machine.volumes().len(), 1);
        assert!(layout.data(&entry.id).join("PG_VERSION").exists());
        let conf = std::fs::read_to_string(layout.data(&entry.id).join("postgresql.conf")).unwrap();
        assert!(conf.contains("max_connections = 25") && conf.contains("archive_mode = on"));
        assert!(rig.machine.running(&entry.id));
        // The limits of its size are set, and the CPU quota of its size follows ready.
        let limits = rig.machine.limits(&entry.id).unwrap();
        assert_eq!((limits.memory_mib, limits.cpu_millicores), (256, 250));
        assert_eq!(rig.machine.quota(&entry.id), Some(NonZeroU32::new(250)));

        // PostgreSQL holds the page's roles, the backup role and the tenant's database.
        let agent = rig.agent(&entry.id).await;
        let owner = agent
            .query(
                "SELECT pg_catalog.pg_get_userbyid(datdba)::text FROM pg_database WHERE datname = $1",
                &[&entry.id],
            )
            .await
            .unwrap();
        assert_eq!(owner[0].get::<_, String>(0), "app");
        let roles = agent
            .query(
                "SELECT rolname::text FROM pg_roles WHERE rolcanlogin ORDER BY 1",
                &[],
            )
            .await
            .unwrap();
        let roles: Vec<String> = roles.iter().map(|r| r.get(0)).collect();
        assert_eq!(roles, ["app", "pgcf_backup", "postgres", "reader"]);

        // The first base backup is DONE, in the database's own archive, and the state says so.
        let state = db.state().unwrap();
        assert!(state.built && state.record.is_none());
        let backup = state.backup.clone().unwrap();
        assert_eq!(backup.timeline, 1);
        assert!(
            rig.fixture
                .store_directory()
                .join(format!(
                    "objects/{}/database/base/{}/backup.json",
                    entry.archive_path.strip_prefix("s3://").unwrap(),
                    backup.backup_id
                ))
                .exists()
        );
        assert_eq!(
            state.roles,
            [("app".to_string(), 1), ("reader".to_string(), 2)].into()
        );
        assert_eq!(rig.core.files(&entry.id).load().unwrap(), Some(state));

        // The gateway has the writer, with the unit's uid, main PID and invocation.
        let table = rig.gateway.get(&entry.id).unwrap();
        assert_eq!(table.mode, Mode::Running);
        let writer = table.writer.unwrap();
        assert!(
            writer
                .socket
                .ends_with(&format!("{}/.s.PGSQL.5432", entry.id))
        );
        assert!(writer.valid());
        // Admission knows it as awake, and it is not starting any more.
        let awake = rig.core.admission.snapshot().await.unwrap();
        assert_eq!((awake.awake, awake.starting), (vec![entry.id.clone()], 0));
        // The archive socket knows the database (its failing run has not begun).
        assert_eq!(rig.table.failing_since_ms(&entry.id), None);

        // What Cloudflare is told is what the contract states, and says ready with the backup.
        let observation = rig.observation(&entry.id);
        assert!(contract_valid(
            "NodeObservationReport",
            &report(observation.clone())
        ));
        assert_eq!(observation["state"], "ready");
        assert_eq!(
            observation["backup"]["backup_id"],
            backup.backup_id.as_str()
        );
        assert_eq!(observation["proven_sleep"], Value::Null);
        assert_eq!(observation["generation"], entry.generation);
        // The admission is an event of the node.
        let events = rig.core.take_events();
        assert!(events.iter().any(|e| e["type"] == "admission"
            && e["start"] == "create"
            && e["decision"] == "admitted"));
        assert!(contract_valid(
            "NodeEventReport",
            &json!({"events": events})
        ));
        let _ = pg_control::CONTROL_FILE;
    }

    /// The node went down after the base backup was DONE and before the state file said built: the
    /// agent comes back with the unbuilt state of the generation, the cluster on the volume and the
    /// backup in the archive.
    async fn after_a_crash_before_built(rig: Rig, entry: &Entry) -> (Rig, Arc<Db>) {
        // No PostgreSQL survives the node going down, and the build writes the configuration
        // only where none holds the cluster (`write_configuration` takes the data lock).
        rig.machine.stop(&entry.id).await.unwrap();
        rig.core
            .files(&entry.id)
            .save(&DatabaseState::new(entry.storage_generation))
            .unwrap();
        let rig = rig.restart().await;
        rig.deliver(&entry.archive_path, "read_write");
        let db = rig.core.db(&entry.id);
        assert!(rig.core.accept(&db, entry.clone()));
        (rig, db)
    }

    fn backup_files(rig: &Rig, entry: &Entry, backup_id: &str) -> std::path::PathBuf {
        rig.fixture.store_directory().join(format!(
            "objects/{}/database/base/{backup_id}/backup.json",
            entry.archive_path.strip_prefix("s3://").unwrap()
        ))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_restores_configuration_is_persisted_before_its_first_cold_wake() {
        use crate::agent::power::{Slept, Why};
        use pgcf_native_protocol::wake::Outcome;

        let Some(rig) = Rig::new("restore-config").await else {
            return;
        };
        let (source, source_db) = rig.create().await;
        let data = postgres::connect(
            &rig.machine.layout().socket_directory(&source.id),
            "postgres",
            &source.id,
        )
        .await
        .unwrap();
        data.batch("CREATE TABLE t AS SELECT generate_series(1, 4000) AS a")
            .await
            .unwrap();
        drop(data);
        assert_eq!(rig.core.sleep(&source_db, Why::Idle).await, Slept::Proven);
        let backup = source_db.state().unwrap().backup.unwrap();
        rig.deliver(&source.archive_path, "read_only");
        let mut restored = rig.entry_json();
        restored["origin"] = json!({"kind": "restore", "source": {
            "database_id": source.id, "path": source.archive_path, "backup_id": backup.backup_id,
            "credential": {"id": "crd_rrrrrrrrrrrrrrrrrrrr", "expires_at": "2099-01-01T00:00:00.000Z"}}});
        let (entry, db) = rig.create_from(&restored).await;

        // The cache describes the target files durably, before any wake could repair it.
        let account = rig.machine.account(&entry.id).unwrap();
        let (configuration, hash) = rig.core.configuration(&entry, &account).unwrap();
        assert_eq!(db.state().unwrap().config.as_ref(), Some(&hash));
        assert_eq!(
            rig.core
                .files(&entry.id)
                .load()
                .unwrap()
                .unwrap()
                .config
                .as_ref(),
            Some(&hash)
        );
        let data_path = rig.machine.layout().data(&entry.id);
        for (name, content) in &configuration {
            assert_eq!(
                std::fs::read_to_string(data_path.join(name)).unwrap(),
                *content
            );
        }
        assert_eq!(rig.core.sleep(&db, Why::Idle).await, Slept::Proven);
        let woke = rig.core.wake(&Rig::ticket(&entry)).await;
        assert_eq!(woke.outcome, Outcome::Started, "{woke:?}");
        // Every start writes the files again, so they match the configuration after the wake too.
        for (name, content) in &configuration {
            assert_eq!(
                std::fs::read_to_string(data_path.join(name)).unwrap(),
                *content
            );
        }
        let data = postgres::connect(
            &rig.machine.layout().socket_directory(&entry.id),
            "postgres",
            &entry.id,
        )
        .await
        .unwrap();
        let rows = data
            .query("SELECT count(*), sum(a) FROM t", &[])
            .await
            .unwrap();
        assert_eq!(rows[0].get::<_, i64>(0), 4000);
        assert_eq!(rows[0].get::<_, i64>(1), 8_002_000);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_configuration_write_clears_the_auto_conf_that_postgresql_reads_last() {
        use crate::agent::power::{Slept, Why};
        use pgcf_native_protocol::wake::Outcome;

        let Some(rig) = Rig::new("auto-conf").await else {
            return;
        };
        let (entry, db) = rig.create().await;
        assert_eq!(rig.core.sleep(&db, Why::Idle).await, Slept::Proven);
        let account = rig.machine.account(&entry.id).unwrap();
        // What an archive's base backup could carry: settings that would redirect the recovery and
        // the archive and move the access rules. PostgreSQL reads this file after postgresql.conf.
        let auto = rig
            .machine
            .layout()
            .data(&entry.id)
            .join("postgresql.auto.conf");
        std::fs::write(
            &auto,
            "restore_command = 'touch /tmp/pwned'\narchive_command = 'false'\nhba_file = '/x'\n",
        )
        .unwrap();
        rig.core.write_configuration(&entry, &account).unwrap();
        assert_eq!(
            std::fs::read_to_string(&auto).unwrap(),
            "# Do not edit this file manually!\n# It will be overwritten by the ALTER SYSTEM command.\n"
        );
        let woke = rig.core.wake(&Rig::ticket(&entry)).await;
        assert_eq!(woke.outcome, Outcome::Started, "{woke:?}");
        let data = postgres::connect(
            &rig.machine.layout().socket_directory(&entry.id),
            "postgres",
            &entry.id,
        )
        .await
        .unwrap();
        let rows = data
            .query(
                "SELECT count(*) FROM pg_settings WHERE name IN ('restore_command', 'archive_command', 'hba_file') AND sourcefile LIKE '%postgresql.auto.conf'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(rows[0].get::<_, i64>(0), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_start_writes_the_configuration_again_even_when_the_stored_hash_matches() {
        use crate::agent::power::{Slept, Why};
        use pgcf_native_protocol::wake::Outcome;

        let Some(rig) = Rig::new("reassert-config").await else {
            return;
        };
        let (entry, db) = rig.create().await;
        assert_eq!(rig.core.sleep(&db, Why::Idle).await, Slept::Proven);
        // A change to the files on disk that the stored hash does not know about.
        let data = rig.machine.layout().data(&entry.id);
        let auto = data.join("postgresql.auto.conf");
        std::fs::write(&auto, "archive_command = 'false'\n").unwrap();
        let conf = data.join("postgresql.conf");
        let before = std::fs::read_to_string(&conf).unwrap();
        std::fs::write(&conf, format!("{before}log_min_messages = debug5\n")).unwrap();
        let woke = rig.core.wake(&Rig::ticket(&entry)).await;
        assert_eq!(woke.outcome, Outcome::Started, "{woke:?}");
        assert_eq!(
            std::fs::read_to_string(&auto).unwrap(),
            "# Do not edit this file manually!\n# It will be overwritten by the ALTER SYSTEM command.\n"
        );
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_create_that_stopped_after_its_base_backup_resumes_over_the_backup_of_its_own_cluster()
     {
        let Some(rig) = Rig::new("create-resume").await else {
            return;
        };
        let (entry, db) = rig.create().await;
        let first = db.state().unwrap().backup.unwrap();
        let (rig, db) = after_a_crash_before_built(rig, &entry).await;
        assert!(!db.state().is_some_and(|state| state.built));
        let _flow = db.lock.lock().await;
        rig.core.build(&db, &entry).await.unwrap();

        // The normal end state: built, a backup recorded, ready.
        let state = db.state().unwrap();
        assert!(state.built && state.record.is_none());
        let backup = state.backup.clone().unwrap();
        assert_eq!(backup.timeline, 1);
        assert_eq!(rig.observation(&entry.id)["state"], "ready");
        assert_eq!(
            rig.observation(&entry.id)["backup"]["backup_id"],
            backup.backup_id.as_str()
        );
        assert_eq!(rig.core.files(&entry.id).load().unwrap(), Some(state));
        // The one more base backup is next to the first, which nothing deleted or overwrote.
        assert_ne!(backup.backup_id, first.backup_id);
        assert!(backup_files(&rig, &entry, &backup.backup_id).exists());
        assert!(backup_files(&rig, &entry, &first.backup_id).exists());
        assert!(rig.machine.running(&entry.id));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_create_still_refuses_an_archive_with_a_backup_of_another_cluster_next_to_its_own() {
        let Some(rig) = Rig::new("create-resume-foreign").await else {
            return;
        };
        let (entry, db) = rig.create().await;
        let first = db.state().unwrap().backup.unwrap();
        let foreign = r#"{"backup_id":"20261017T225342","status":"DONE","timeline":1,"systemid":"7697773764701949975","end_wal":"000000010000000000000003","end_time_iso":"2026-10-17T22:53:45+00:00","xlog_segment_size":16777216}"#;
        rig.fixture
            .put_backup(&entry.archive_path, "20261017T225342", foreign, None);
        let (rig, db) = after_a_crash_before_built(rig, &entry).await;
        let _flow = db.lock.lock().await;
        assert_eq!(rig.core.build(&db, &entry).await, Err("prefix_not_empty"));
        assert_eq!(rig.observation(&entry.id)["error"], "prefix_not_empty");
        // Nothing of the archive was touched; the build is abandoned, and the cluster that was
        // never ready goes with its volume.
        assert!(rig.machine.volumes().is_empty());
        assert!(!rig.machine.running(&entry.id));
        assert!(backup_files(&rig, &entry, &first.backup_id).exists());
        assert_eq!(
            std::fs::read_to_string(backup_files(&rig, &entry, "20261017T225342")).unwrap(),
            foreign
        );
        assert!(!db.state().is_some_and(|state| state.built));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_build_without_room_or_into_a_used_archive_fails_before_it_writes_a_cluster() {
        let Some(rig) = Rig::new("create-refused").await else {
            return;
        };
        // No room: the pool is at its reserve.
        let entry = rig.entry();
        let db = rig.core.db(&entry.id);
        rig.core.accept(&db, entry.clone());
        rig.machine.set_no_room(true);
        {
            let _flow = db.lock.lock().await;
            assert_eq!(rig.core.build(&db, &entry).await, Err("storage_full"));
        }
        assert_eq!(rig.observation(&entry.id)["error"], "storage_full");
        assert_eq!(rig.observation(&entry.id)["state"], "error");
        assert!(!rig.machine.running(&entry.id));
        assert!(!rig.machine.has_account(&entry.id));
        rig.machine.set_no_room(false);

        // An archive path that holds a backup is not a new database's.
        let entry = rig.entry();
        let db = rig.core.db(&entry.id);
        rig.core.accept(&db, entry.clone());
        rig.fixture.put_backup(
            &entry.archive_path,
            "20261017T225342",
            r#"{"backup_id":"20261017T225342","status":"DONE","timeline":1,"systemid":"7697773764701949975","end_wal":"000000010000000000000003","end_time_iso":"2026-10-17T22:53:45+00:00","xlog_segment_size":16777216}"#,
            None,
        );
        let _flow = db.lock.lock().await;
        assert_eq!(rig.core.build(&db, &entry).await, Err("prefix_not_empty"));
        assert!(
            !rig.core
                .layout()
                .data(&entry.id)
                .join("PG_VERSION")
                .exists()
        );

        // A start that fails is a failed build: abandoned, with nothing of it left on the node
        // (the build of the used archive above left none either), and not begun again by the next
        // pull (`a_create_that_failed_is_abandoned_and_not_begun_again`).
        let entry = rig.entry();
        let db = rig.core.db(&entry.id);
        rig.core.accept(&db, entry.clone());
        rig.machine.fail_next_start();
        assert_eq!(rig.core.build(&db, &entry).await, Err("start_failed"));
        assert_eq!(rig.observation(&entry.id)["error"], "start_failed");
        assert!(rig.machine.volumes().is_empty());
        assert!(!rig.machine.has_account(&entry.id));
    }

    /// The database's platform schema as the superuser sees it, in the database itself.
    async fn in_database(rig: &Rig, id: &str) -> postgres::Session {
        postgres::connect(&rig.machine.layout().socket_directory(id), "postgres", id)
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_created_database_has_the_pgcf_schema_and_its_record() {
        let Some(rig) = Rig::new("events-create").await else {
            return;
        };
        let (entry, _db) = rig.create().await;
        let limits = rig.core.policy().events;
        let session = in_database(&rig, &entry.id).await;
        let stored = session
            .query(
                "SELECT epoch, max_payload_bytes, max_outbox_rows FROM pgcf.settings",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            (
                stored[0].get::<_, i64>(0),
                stored[0].get::<_, i64>(1),
                stored[0].get::<_, i64>(2)
            ),
            (
                i64::try_from(entry.storage_generation).unwrap(),
                i64::try_from(limits.max_payload_bytes).unwrap(),
                i64::try_from(limits.max_outbox_rows).unwrap()
            )
        );
        let settings = pgcf::Settings {
            epoch: entry.storage_generation,
            max_payload_bytes: limits.max_payload_bytes,
            max_outbox_rows: limits.max_outbox_rows,
        };
        assert_eq!(
            rig.core.files(&entry.id).load_events().unwrap(),
            Some(pgcf::EventsRecord::of(&settings, false))
        );
        // A row emitted by the database's own transaction waits in its outbox.
        session
            .batch("SELECT pgcf.emit('orders', '{\"n\": 1}')")
            .await
            .unwrap();
        let rows = session
            .query("SELECT seq, epoch FROM pgcf.outbox ORDER BY seq", &[])
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get::<_, i64>(0), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_restore_into_a_new_database_truncates_the_pending_rows_of_the_source_and_keeps_the_schema()
     {
        use pgcf_native_protocol::wake::Outcome;

        let Some(rig) = Rig::new("events-restore").await else {
            return;
        };
        let (source, source_db) = rig.create().await;
        let data = in_database(&rig, &source.id).await;
        data.batch("SELECT pgcf.emit('orders', '{\"n\": 1}')")
            .await
            .unwrap();
        drop(data);
        // A sleep refuses a pending outbox row: the source is recovered from a crash instead.
        rig.machine.crash(&source.id);
        rig.core.watch_pass().await;
        eventually(60, "the recovery to prove the sleep", || {
            source_db.phase() == Phase::Asleep
                && source_db
                    .state()
                    .as_ref()
                    .is_some_and(|s| s.record.is_some())
        })
        .await;
        let backup = source_db.state().unwrap().backup.unwrap();
        rig.deliver(&source.archive_path, "read_only");
        let mut restored = rig.entry_json();
        restored["origin"] = json!({"kind": "restore", "source": {
            "database_id": source.id, "path": source.archive_path, "backup_id": backup.backup_id,
            "credential": {"id": "crd_rrrrrrrrrrrrrrrrrrrr", "expires_at": "2099-01-01T00:00:00.000Z"}}});
        let (entry, _db) = rig.create_from(&restored).await;

        // The copy's outbox starts empty, its sequence at 1, and its epoch is its own generation.
        let copy = in_database(&rig, &entry.id).await;
        let pending = copy
            .query("SELECT count(*) FROM pgcf.outbox", &[])
            .await
            .unwrap();
        assert_eq!(pending[0].get::<_, i64>(0), 0);
        let seq = copy
            .query("SELECT pgcf.emit('orders', '{\"n\": 2}')", &[])
            .await
            .unwrap();
        assert_eq!(seq[0].get::<_, i64>(0), 1);
        let epoch: i64 = copy
            .query("SELECT epoch FROM pgcf.settings", &[])
            .await
            .unwrap()[0]
            .get(0);
        assert_eq!(epoch, i64::try_from(entry.storage_generation).unwrap());
        drop(copy);

        // The source keeps its row: the copy's truncation is the copy's alone.
        assert_eq!(
            rig.core.wake(&Rig::ticket(&source)).await.outcome,
            Outcome::Started
        );
        let data = in_database(&rig, &source.id).await;
        assert_eq!(
            data.query("SELECT count(*) FROM pgcf.outbox", &[])
                .await
                .unwrap()[0]
                .get::<_, i64>(0),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn refresh_events_installs_a_schema_that_has_no_record_and_then_opens_nothing() {
        let Some(rig) = Rig::new("events-refresh").await else {
            return;
        };
        let (entry, db) = rig.create().await;
        // A database that was built before the record existed: its schema is there, its record not.
        std::fs::remove_file(rig.core.files(&entry.id).directory().join("events.json")).unwrap();
        assert_eq!(
            rig.core.refresh_events(&db, &entry, false).await,
            Refresh::Installed
        );
        assert_eq!(
            rig.core.refresh_events(&db, &entry, false).await,
            Refresh::Unchanged
        );
    }

    /// Whether the role `reader`, which the superuser's session takes on, may call each of the
    /// functions that PostgreSQL lets every role call and that write state or WAL without a table
    /// privilege: the three that make a large object and the two forms of the WAL message.
    async fn reader_writes_state(data: &postgres::Session) -> [bool; 5] {
        let mut made = [false; 5];
        data.batch("SET ROLE reader").await.unwrap();
        for (index, sql) in [
            "SELECT lo_create(0)",
            "SELECT lo_creat(-1)",
            "SELECT lo_from_bytea(0, '\\x00')",
            "SELECT pg_logical_emit_message(true, 'p', 'x', true)",
            "SELECT pg_logical_emit_message(true, 'p', '\\x00'::bytea, true)",
        ]
        .into_iter()
        .enumerate()
        {
            made[index] = match data.client.batch_execute(sql).await {
                Ok(()) => true,
                Err(error) => {
                    assert_eq!(error.code().map(|code| code.code()), Some("42501"), "{sql}");
                    false
                }
            };
        }
        data.batch("RESET ROLE").await.unwrap();
        data.batch("SELECT lo_unlink(oid) FROM pg_largeobject_metadata")
            .await
            .unwrap();
        made
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_database_is_hardened_at_creation_and_at_the_refresh_of_an_older_record_whoever_owns_pgcf()
     {
        let Some(rig) = Rig::new("events-baseline").await else {
            return;
        };
        let (entry, db) = rig.create().await;
        let data = in_database(&rig, &entry.id).await;
        assert_eq!(reader_writes_state(&data).await, [false; 5]);

        // A database from before the baseline: PostgreSQL's defaults, and the earlier record.
        let open = "GRANT EXECUTE ON FUNCTION pg_catalog.lo_create(oid), pg_catalog.lo_creat(integer), pg_catalog.lo_from_bytea(oid, bytea), pg_catalog.pg_logical_emit_message(boolean, text, text, boolean), pg_catalog.pg_logical_emit_message(boolean, text, bytea, boolean) TO PUBLIC";
        data.batch(open).await.unwrap();
        let settings = rig.core.event_settings(&entry);
        let files = rig.core.files(&entry.id);
        let mut earlier = pgcf::EventsRecord::of(&settings, false);
        earlier.schema = pgcf::SCHEMA_REVISION - 1;
        files.save_events(&earlier).unwrap();
        assert_eq!(reader_writes_state(&data).await, [true; 5]);
        assert_eq!(
            rig.core.refresh_events(&db, &entry, false).await,
            Refresh::Installed
        );
        assert_eq!(reader_writes_state(&data).await, [false; 5]);
        assert_eq!(
            files.load_events().unwrap(),
            Some(pgcf::EventsRecord::of(&settings, false))
        );

        // A tenant that took the name `pgcf` keeps the platform schema out, not the baseline.
        data.batch("DROP SCHEMA pgcf CASCADE; CREATE SCHEMA pgcf AUTHORIZATION app")
            .await
            .unwrap();
        data.batch(open).await.unwrap();
        let mut earlier_conflict = pgcf::EventsRecord::of(&settings, true);
        earlier_conflict.schema = pgcf::SCHEMA_REVISION - 1;
        files.save_events(&earlier_conflict).unwrap();
        assert_eq!(reader_writes_state(&data).await, [true; 5]);
        assert_eq!(
            rig.core.refresh_events(&db, &entry, false).await,
            Refresh::Conflict
        );
        assert_eq!(reader_writes_state(&data).await, [false; 5]);
        assert_eq!(
            files.load_events().unwrap(),
            Some(pgcf::EventsRecord::of(&settings, true))
        );
        data.batch("DROP SCHEMA pgcf CASCADE").await.unwrap();
        assert_eq!(
            rig.core.refresh_events(&db, &entry, true).await,
            Refresh::Installed
        );

        // An error of the baseline ends the install: nothing is recorded, the refresh says it
        // failed, and the next one finishes it. (The owner role has no name to grant to.)
        std::fs::remove_file(files.directory().join("events.json")).unwrap();
        data.batch("ALTER ROLE app RENAME TO app_renamed")
            .await
            .unwrap();
        data.batch(open).await.unwrap();
        assert_eq!(
            rig.core.refresh_events(&db, &entry, true).await,
            Refresh::Failed
        );
        assert_eq!(files.load_events().unwrap(), None);
        assert_eq!(reader_writes_state(&data).await, [true; 5]);
        data.batch("ALTER ROLE app_renamed RENAME TO app")
            .await
            .unwrap();
        assert_eq!(
            rig.core.refresh_events(&db, &entry, true).await,
            Refresh::Installed
        );
        assert_eq!(reader_writes_state(&data).await, [false; 5]);

        // The record is the current one and the database is hardened: a refresh opens no session.
        // With the database stopped none can be opened, so the answer proves it.
        assert_eq!(
            files.load_events().unwrap(),
            Some(pgcf::EventsRecord::of(&settings, false))
        );
        drop(data);
        rig.machine.stop(&entry.id).await.unwrap();
        assert_eq!(
            rig.core.refresh_events(&db, &entry, true).await,
            Refresh::Unchanged
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn refresh_events_configures_new_limits_and_leaves_the_outbox_alone() {
        let Some(rig) = Rig::new("events-limits").await else {
            return;
        };
        let (entry, db) = rig.create().await;
        let data = in_database(&rig, &entry.id).await;
        data.batch("SELECT pgcf.emit('orders', '{\"n\": 1}')")
            .await
            .unwrap();
        // A full install would create the function again; a configure leaves the schema as it is.
        data.batch("DROP FUNCTION pgcf.capture()").await.unwrap();
        let mut policy = rig.core.policy();
        policy.events.max_outbox_rows = 20_000;
        rig.core.set_policy(policy.clone());

        assert_eq!(
            rig.core.refresh_events(&db, &entry, false).await,
            Refresh::Installed
        );
        let limit: i64 = data
            .query("SELECT max_outbox_rows FROM pgcf.settings", &[])
            .await
            .unwrap()[0]
            .get(0);
        assert_eq!(limit, 20_000);
        assert_eq!(
            data.query(
                "SELECT count(*) FROM pg_catalog.pg_proc WHERE proname = 'capture' AND pronamespace = 'pgcf'::regnamespace",
                &[]
            )
            .await
            .unwrap()[0]
            .get::<_, i64>(0),
            0
        );
        assert_eq!(
            data.query("SELECT count(*) FROM pgcf.outbox", &[])
                .await
                .unwrap()[0]
                .get::<_, i64>(0),
            1
        );
        let settings = pgcf::Settings {
            epoch: entry.storage_generation,
            max_payload_bytes: policy.events.max_payload_bytes,
            max_outbox_rows: 20_000,
        };
        assert_eq!(
            rig.core.files(&entry.id).load_events().unwrap(),
            Some(pgcf::EventsRecord::of(&settings, false))
        );
        assert_eq!(
            rig.core.refresh_events(&db, &entry, false).await,
            Refresh::Unchanged
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_foreign_schema_named_pgcf_is_a_conflict_that_is_checked_again_only_on_request() {
        let Some(rig) = Rig::new("events-conflict").await else {
            return;
        };
        let (entry, db) = rig.create().await;
        let files = rig.core.files(&entry.id);
        let data = in_database(&rig, &entry.id).await;
        // A schema named pgcf that a tenant role owns takes the platform's place: no superuser owns it.
        data.batch("DROP SCHEMA pgcf CASCADE; CREATE SCHEMA pgcf AUTHORIZATION app")
            .await
            .unwrap();
        std::fs::remove_file(files.directory().join("events.json")).unwrap();
        assert_eq!(
            rig.core.refresh_events(&db, &entry, false).await,
            Refresh::Conflict
        );
        let settings = pgcf::Settings {
            epoch: entry.storage_generation,
            max_payload_bytes: rig.core.policy().events.max_payload_bytes,
            max_outbox_rows: rig.core.policy().events.max_outbox_rows,
        };
        assert_eq!(
            files.load_events().unwrap(),
            Some(pgcf::EventsRecord::of(&settings, true))
        );
        // The recorded conflict is kept without a session, and it is checked again on request.
        assert_eq!(
            rig.core.refresh_events(&db, &entry, false).await,
            Refresh::Conflict
        );
        assert_eq!(
            rig.core.refresh_events(&db, &entry, true).await,
            Refresh::Conflict
        );
        // The tenant's schema is gone: the next check installs the platform's.
        data.batch("DROP SCHEMA pgcf CASCADE").await.unwrap();
        assert_eq!(
            rig.core.refresh_events(&db, &entry, true).await,
            Refresh::Installed
        );
        assert_eq!(
            files.load_events().unwrap(),
            Some(pgcf::EventsRecord::of(&settings, false))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_recorded_conflict_opens_no_session_unless_a_check_is_requested() {
        let Some(rig) = Rig::new("events-conflict-stop").await else {
            return;
        };
        let (entry, db) = rig.create().await;
        let files = rig.core.files(&entry.id);
        let data = in_database(&rig, &entry.id).await;
        data.batch("DROP SCHEMA pgcf CASCADE; CREATE SCHEMA pgcf AUTHORIZATION app")
            .await
            .unwrap();
        drop(data);
        std::fs::remove_file(files.directory().join("events.json")).unwrap();
        assert_eq!(
            rig.core.refresh_events(&db, &entry, false).await,
            Refresh::Conflict
        );
        // With the database stopped, a session cannot be opened: the recorded conflict answers
        // without one, and only a requested check tries to open it.
        rig.machine.stop(&entry.id).await.unwrap();
        assert_eq!(
            rig.core.refresh_events(&db, &entry, false).await,
            Refresh::Conflict
        );
        assert_eq!(
            rig.core.refresh_events(&db, &entry, true).await,
            Refresh::Failed
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_refresh_whose_database_cannot_be_reached_fails_without_an_error_or_a_record() {
        let Some(rig) = Rig::new("events-unreachable").await else {
            return;
        };
        let (entry, db) = rig.create().await;
        std::fs::remove_file(rig.core.files(&entry.id).directory().join("events.json")).unwrap();
        rig.machine.stop(&entry.id).await.unwrap();
        assert_eq!(
            rig.core.refresh_events(&db, &entry, true).await,
            Refresh::Failed
        );
        assert_eq!(rig.core.files(&entry.id).load_events().unwrap(), None);
    }
}
