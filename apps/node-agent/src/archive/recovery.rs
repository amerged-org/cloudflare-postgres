// SPDX-License-Identifier: Apache-2.0
//! The recovery of a restore, a point-in-time restore and a move target (plan 7.8, 9.5): a new
//! database starts from the base backup `barman-cloud-restore` wrote into its empty volume and
//! replays WAL, which `restore_command` fetches through the archive socket. The settings live in a
//! file of their own that the database's `postgresql.conf` includes with
//! `include_if_exists = 'pgcf-recovery.conf'`, so that the agent removes them without editing
//! the configuration (step 5).
use super::{facts::Backup, safe_fs};
use crate::settings::Capacity;
use std::{
    io,
    path::{Path, PathBuf},
};

/// The `restore_command` client the node image installs: it asks the archive socket for `%f` and
/// places it at `%p`.
pub const WAL_FETCH_COMMAND: &str = "/usr/libexec/pgcf/pgcf-wal-fetch";
pub const SETTINGS_FILE: &str = "pgcf-recovery.conf";
/// PostgreSQL starts archive recovery when this file exists, and removes it when it promotes.
pub const SIGNAL_FILE: &str = "recovery.signal";

/// PostgreSQL stays in recovery while this file exists, until it is told to promote.
pub const STANDBY_SIGNAL_FILE: &str = "standby.signal";
/// The port in the name of the socket the agent serves a standby its primary on, in the database's
/// own socket directory (`.s.PGSQL.<port>`); PostgreSQL itself listens on 5432 there.
pub const STREAM_PORT: u16 = 6432;

/// The settings of a standby: a recovery without an end that streams from the primary through the
/// agent and fills what the stream misses from the primary's archive. It archives every segment it
/// receives into its own path, so that its storage generation is restorable before it is promoted.
pub fn standby_settings(
    fetch_command: &str,
    capacity: &Capacity,
    socket_directory: &Path,
) -> Option<String> {
    // PostgreSQL ends a recovery whose command fails with a status above 125, as the client does
    // for a fetch that failed. A standby asks again instead: it has the stream, and it must reach
    // its promotion while R2 or the agent is away.
    let text = settings(fetch_command, None, capacity)?;
    let mut text = text.replacen(" %f %p'", " %f %p || exit 1'", 1);
    let host = socket_directory.to_str().filter(|path| {
        path.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
    })?;
    let wire = pgcf_native_protocol::wire;
    text.push_str(&format!(
        "primary_conninfo = 'host={host} port={STREAM_PORT} user={} application_name={} \
         connect_timeout=10 sslmode=disable gssencmode=disable'\n\
         archive_mode = always\n\
         wal_receiver_timeout = {timeout}s\n\
         wal_receiver_status_interval = 2s\n\
         wal_retrieve_retry_interval = 1s\n",
        wire("replicationRole"),
        wire("replicationApplication"),
        timeout = crate::settings::REPLICATION_TIMEOUT_SECONDS,
    ));
    Some(text)
}

/// The recovery settings: fetch through the archive socket, follow the latest timeline, run with
/// `capacity`, and for a point in time (`target_time`, a contract timestamp) stop there and
/// promote. Without a target the recovery ends where the archive does, and PostgreSQL promotes.
///
/// Replayed WAL stays in `pg_wal` until a restartpoint has passed it. On the class's own
/// checkpoint settings that is more than the source kept: on 2026-12-23 a source with 293 MB in
/// the 500 MB class filled its restore's volume. The recovery asks for a restartpoint after two
/// segments and writes it without a pause, so that it fits where its source did.
///
/// `None` for a time that is not a contract timestamp. PostgreSQL 18 refuses `Z` here, which it
/// reads as a time zone abbreviation, so the time is written with a numeric offset.
///
/// A recovery with hot standby aborts when any of the five settings of `Capacity` is below the
/// value its source's control file records ("recovery aborted because of insufficient parameter
/// settings"). The caller passes the larger of the source's and the target class's, and the
/// database restarts on the class's own once the recovery is over (`restore`).
pub fn settings(
    fetch_command: &str,
    target_time: Option<&str>,
    capacity: &Capacity,
) -> Option<String> {
    let plain_path = fetch_command.starts_with('/')
        && fetch_command
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'));
    if !plain_path {
        return None;
    }
    let mut settings = format!(
        "restore_command = '{fetch_command} %f %p'\nrecovery_target_timeline = 'latest'\n\
         max_wal_size = 32MB\ncheckpoint_completion_target = 0\n\
         max_connections = {}\nmax_worker_processes = {}\nmax_wal_senders = {}\n\
         max_prepared_transactions = {}\nmax_locks_per_transaction = {}\n",
        capacity.max_connections,
        capacity.max_worker_processes,
        capacity.max_wal_senders,
        capacity.max_prepared_transactions,
        capacity.max_locks_per_transaction,
    );
    if let Some(time) = target_time {
        let contract_timestamp = time.len() == 24
            && time.ends_with('Z')
            && time::OffsetDateTime::parse(time, &time::format_description::well_known::Rfc3339)
                .is_ok();
        if !contract_timestamp {
            return None;
        }
        settings.push_str(&format!(
            "recovery_target_time = '{} {}+00'\nrecovery_target_action = 'promote'\n",
            &time[..10],
            &time[11..23]
        ));
    }
    Some(settings)
}
/// The spool of one operation's `barman-cloud-wal-restore -p`: a directory of its own, never
/// barman's shared default, where two restores could receive each other's WAL.
pub fn spool_directory(volume: &Path, operation: &str) -> PathBuf {
    volume.join(format!("spool-{operation}"))
}
/// An entry that is not there is as good as removed.
fn absent_is_done(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
/// Writes the settings and the signal file into the restored data directory, readable by the
/// database's user alone.
///
/// The directory is the source database's, and its user can leave anything under either name,
/// while the agent runs as root. An entry that is there is unlinked, which follows nothing and
/// does not wait on a pipe. The file is then created exclusively, which fails on a link that
/// appears in between instead of following it, and is handed over by its descriptor.
pub fn prepare(data_directory: &Path, settings: &str, uid: u32, gid: u32) -> io::Result<()> {
    prepare_as(SIGNAL_FILE, data_directory, settings, uid, gid)
}
/// `prepare` for a standby.
pub fn prepare_standby(
    data_directory: &Path,
    settings: &str,
    uid: u32,
    gid: u32,
) -> io::Result<()> {
    prepare_as(STANDBY_SIGNAL_FILE, data_directory, settings, uid, gid)
}
fn prepare_as(
    signal: &str,
    data_directory: &Path,
    settings: &str,
    uid: u32,
    gid: u32,
) -> io::Result<()> {
    let dir = safe_fs::open_dir_root_nofollow(data_directory)?;
    // The backup of a standby may carry its signal, which PostgreSQL obeys before the other: a
    // restore would follow a primary for ever.
    safe_fs::unlink_at(&dir, SIGNAL_FILE)?;
    safe_fs::unlink_at(&dir, STANDBY_SIGNAL_FILE)?;
    for (file, content) in [(SETTINGS_FILE, settings), (signal, "")] {
        safe_fs::write_owned_at(&dir, file, content, uid, gid)?;
    }
    dir.sync_all()
}
/// Removes the settings, the signal file and the operation's spool.
pub fn finish(data_directory: &Path, spool: &Path) -> io::Result<()> {
    let dir = safe_fs::open_dir_root_nofollow(data_directory)?;
    safe_fs::unlink_at(&dir, SETTINGS_FILE)?;
    safe_fs::unlink_at(&dir, SIGNAL_FILE)?;
    safe_fs::unlink_at(&dir, STANDBY_SIGNAL_FILE)?;
    match std::fs::symlink_metadata(spool) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the recovery spool is a symlink",
        )),
        Ok(_) => absent_is_done(std::fs::remove_dir_all(spool)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// What the promoted database says of itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restored {
    pub in_recovery: bool,
    pub system_identifier: String,
    pub timeline: u32,
}
/// Whether the database is the one the backup came from and has left recovery on a later
/// timeline (plan 7.8 step 4). A move target must also be the database of the source's
/// proven-sleep record, `end` (system identifier and timeline), on a timeline after it (9.5).
/// The error is the node contract's `identity_mismatch` or `no_recovery_point`.
pub fn verify_restored(
    backup: &Backup,
    end: Option<(&str, u32)>,
    restored: &Restored,
) -> Result<(), &'static str> {
    let identity = |system_identifier: &str| restored.system_identifier == system_identifier;
    if !identity(&backup.system_identifier) || end.is_some_and(|(id, _)| !identity(id)) {
        return Err("identity_mismatch");
    }
    let later = |timeline: u32| restored.timeline > timeline;
    if restored.in_recovery || !later(backup.timeline) || end.is_some_and(|(_, tl)| !later(tl)) {
        return Err("no_recovery_point");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn recovery_fetches_through_the_socket_runs_with_the_capacity_and_stops_where_the_order_says() {
        let capacity = Capacity {
            max_connections: 200,
            max_worker_processes: 8,
            max_wal_senders: 10,
            max_prepared_transactions: 4,
            max_locks_per_transaction: 128,
        };
        let head = "restore_command = '/usr/libexec/pgcf/pgcf-wal-fetch %f %p'\nrecovery_target_timeline = 'latest'\nmax_wal_size = 32MB\ncheckpoint_completion_target = 0\nmax_connections = 200\nmax_worker_processes = 8\nmax_wal_senders = 10\nmax_prepared_transactions = 4\nmax_locks_per_transaction = 128\n";
        assert_eq!(settings(WAL_FETCH_COMMAND, None, &capacity).unwrap(), head);
        assert_eq!(
            settings(
                WAL_FETCH_COMMAND,
                Some("2026-10-17T22:53:45.664Z"),
                &capacity
            )
            .unwrap(),
            format!(
                "{head}recovery_target_time = '2026-10-17 22:53:45.664+00'\nrecovery_target_action = 'promote'\n"
            )
        );
        for bad in [
            "",
            "2026-10-17 22:53:45",
            "2026-10-17T22:53:45Z",
            "2026-10-17T22:53:45.664+02:00",
            "2026-10-17T22:53:45.664Z'\nrestore_command = 'x",
            "2026-13-17T22:53:45.664Z",
            "'; DROP",
        ] {
            assert_eq!(
                settings(WAL_FETCH_COMMAND, Some(bad), &capacity),
                None,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_fetch_command_is_a_plain_absolute_path() {
        let capacity = Capacity::of_class(256, 20);
        assert!(settings("/opt/pgcf/bin/wal-fetch_2", None, &capacity).is_some());
        for bad in ["", "wal-fetch", "/a b", "/a'; touch /x; '", "/a%f", "/a\nb"] {
            assert_eq!(settings(bad, None, &capacity), None, "{bad:?}");
        }
    }

    #[test]
    fn the_spool_of_an_operation_is_beside_the_data_directory_and_named_for_the_operation() {
        let operation = format!("op_{}", "b".repeat(20));
        assert_eq!(
            spool_directory(Path::new("/var/lib/pgcf/db/abc"), &operation),
            Path::new("/var/lib/pgcf/db/abc").join(format!("spool-{operation}"))
        );
    }

    #[test]
    fn prepare_makes_the_directory_recover_and_finish_leaves_nothing_of_it() {
        let volume = crate::archive::test_support::directory("recovery");
        let data = volume.join("data");
        let spool = spool_directory(&volume, "op_cccccccccccccccccccc");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&spool).unwrap();
        std::fs::write(spool.join("000000010000000000000009"), b"prefetched").unwrap();
        let text = settings(
            WAL_FETCH_COMMAND,
            Some("2026-10-17T22:53:45.664Z"),
            &Capacity::of_class(256, 20),
        )
        .unwrap();
        // The directory's own user and group, here the test's.
        let owner = std::fs::metadata(&data).unwrap();
        prepare(&data, &text, owner.uid(), owner.gid()).unwrap();
        assert_eq!(
            std::fs::read_to_string(data.join(SETTINGS_FILE)).unwrap(),
            text
        );
        assert!(data.join(SIGNAL_FILE).exists());
        for file in [SETTINGS_FILE, SIGNAL_FILE] {
            assert_eq!(
                std::fs::metadata(data.join(file))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
                "{file}"
            );
        }
        finish(&data, &spool).unwrap();
        assert!(!data.join(SETTINGS_FILE).exists());
        assert!(!data.join(SIGNAL_FILE).exists());
        assert!(!spool.exists());
        // Finishing twice, or after PostgreSQL removed its signal file, is not an error.
        finish(&data, &spool).unwrap();
    }

    /// Runs `prepare` where a pipe could block it, and gives it five seconds.
    fn prepare_within_five_seconds(data: &Path, text: &str) -> io::Result<()> {
        let owner = std::fs::metadata(data).unwrap();
        let (data, text) = (data.to_path_buf(), text.to_string());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(prepare(&data, &text, owner.uid(), owner.gid()));
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("prepare blocked on an entry of the restored directory")
    }

    /// The restored directory is the source database's: its user can leave a link or a pipe under
    /// either name for the agent, which prepares the directory as root.
    #[test]
    fn prepare_replaces_a_link_or_a_pipe_of_the_restored_directory_and_follows_none() {
        let volume = crate::archive::test_support::directory("planted");
        let data = volume.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let state = volume.join("agent-state");
        std::fs::write(&state, "fence").unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o640)).unwrap();
        let created = volume.join("created-by-a-link");
        // One link to a file of the node, one to a file that does not exist.
        std::os::unix::fs::symlink("../agent-state", data.join(SETTINGS_FILE)).unwrap();
        std::os::unix::fs::symlink(&created, data.join(SIGNAL_FILE)).unwrap();
        prepare_within_five_seconds(&data, "restore_command = 'x %f %p'\n").unwrap();
        assert_eq!(std::fs::read_to_string(&state).unwrap(), "fence");
        assert_eq!(
            std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert!(!created.exists());
        for file in [SETTINGS_FILE, SIGNAL_FILE] {
            let metadata = std::fs::symlink_metadata(data.join(file)).unwrap();
            assert!(metadata.file_type().is_file(), "{file}");
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600, "{file}");
        }
        assert_eq!(
            std::fs::read_to_string(data.join(SETTINGS_FILE)).unwrap(),
            "restore_command = 'x %f %p'\n"
        );

        // A pipe would block an agent that opens it.
        let piped = volume.join("piped");
        std::fs::create_dir_all(&piped).unwrap();
        for file in [SETTINGS_FILE, SIGNAL_FILE] {
            let made = std::process::Command::new("mkfifo")
                .arg(piped.join(file))
                .status()
                .unwrap();
            assert!(made.success());
        }
        prepare_within_five_seconds(&piped, "a = 1\n").unwrap();
        for file in [SETTINGS_FILE, SIGNAL_FILE] {
            let metadata = std::fs::symlink_metadata(piped.join(file)).unwrap();
            assert!(metadata.file_type().is_file(), "{file}");
        }
        assert_eq!(
            std::fs::read_to_string(piped.join(SETTINGS_FILE)).unwrap(),
            "a = 1\n"
        );
    }

    #[test]
    fn prepare_refuses_a_data_directory_that_is_a_link_and_a_directory_in_place_of_a_file() {
        let volume = crate::archive::test_support::directory("planted-directory");
        let elsewhere = volume.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, volume.join("data")).unwrap();
        assert!(prepare_within_five_seconds(&volume.join("data"), "a = 1\n").is_err());
        assert!(std::fs::read_dir(&elsewhere).unwrap().next().is_none());

        let data = volume.join("real");
        std::fs::create_dir_all(data.join(SETTINGS_FILE)).unwrap();
        std::fs::write(data.join(SETTINGS_FILE).join("kept"), "x").unwrap();
        assert!(prepare_within_five_seconds(&data, "a = 1\n").is_err());
        assert!(data.join(SETTINGS_FILE).join("kept").exists());

        // finish must also refuse a symlinked data directory and leave its target untouched.
        std::fs::write(elsewhere.join(SETTINGS_FILE), "other-tenant").unwrap();
        assert!(finish(&volume.join("data"), &volume.join("spool-none")).is_err());
        assert_eq!(
            std::fs::read_to_string(elsewhere.join(SETTINGS_FILE)).unwrap(),
            "other-tenant"
        );
    }

    fn backup() -> Backup {
        Backup {
            backup_id: "20261017T225342".into(),
            status: "DONE".into(),
            timeline: 1,
            system_identifier: "7697773764701949975".into(),
            end_wal: Some("000000010000000000000003".into()),
            completed_at_ms: Some(1),
            segment_bytes: Some(1 << 20),
        }
    }
    fn restored(in_recovery: bool, system_identifier: &str, timeline: u32) -> Restored {
        Restored {
            in_recovery,
            system_identifier: system_identifier.into(),
            timeline,
        }
    }

    #[test]
    fn a_restore_counts_only_as_the_backups_database_promoted_onto_a_later_timeline() {
        let id = "7697773764701949975";
        assert_eq!(
            verify_restored(&backup(), None, &restored(false, id, 2)),
            Ok(())
        );
        assert_eq!(
            verify_restored(&backup(), None, &restored(false, "7697773764701949976", 2)),
            Err("identity_mismatch")
        );
        // Still replaying, or promoted without leaving the backup's timeline: no recovery point.
        assert_eq!(
            verify_restored(&backup(), None, &restored(true, id, 2)),
            Err("no_recovery_point")
        );
        assert_eq!(
            verify_restored(&backup(), None, &restored(false, id, 1)),
            Err("no_recovery_point")
        );
    }

    /// PostgreSQL 18 aborts an archive recovery with hot standby whose `max_worker_processes` or
    /// `max_wal_senders` is below the values its source's control file records (checked against a
    /// real server). A small database runs fewer than the defaults, so the restore of a larger
    /// class's backup and archive, here a cold copy of its cluster and the WAL it archived
    /// afterwards, runs with the larger of each setting, and the database runs as the agent
    /// configured it once the settings are removed and it has restarted.
    #[tokio::test]
    async fn a_small_database_recovers_the_backup_and_archive_of_a_larger_one() {
        use crate::testpg::{self, Cluster};
        use std::{os::unix::fs::PermissionsExt, process::Command, time::Duration};
        let root = testpg::directory("recover");
        let store = root.join("store");
        std::fs::create_dir_all(&store).unwrap();
        let script = |name: &str, body: String| {
            let path = root.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let archive = script(
            "archive.sh",
            format!("cp \"$1\" '{}'/\"$(basename \"$1\")\"", store.display()),
        );
        let fetch = script(
            "fetch.sh",
            format!("cp '{}'/\"$1\" \"$2\"", store.display()),
        );
        let Some(source) = Cluster::with_archive("recover-source", Some(&archive)) else {
            return;
        };
        // A 1 GiB database keeps the defaults of the settings this test is about.
        source.configure(1024, archive.to_str());
        source.start();
        let session = source.agent().await;
        session
            .batch("CREATE TABLE t AS SELECT generate_series(1, 100) AS a")
            .await
            .unwrap();
        drop(session);
        source.stop();

        // The backup: the stopped cluster, copied into the small database's directory.
        let target = Cluster::create("recover-target").unwrap();
        std::fs::remove_dir_all(target.data()).unwrap();
        let copied = Command::new("cp")
            .arg("-R")
            .arg(source.data())
            .arg(target.data())
            .status()
            .unwrap();
        assert!(copied.success());

        // The source goes on and archives what the restore replays.
        source.start();
        let session = source.agent().await;
        session
            .batch("INSERT INTO t SELECT generate_series(101, 200)")
            .await
            .unwrap();
        let rows = session
            .query("SELECT pg_walfile_name(pg_switch_wal())", &[])
            .await
            .unwrap();
        let segment: String = rows[0].get(0);
        drop(session);
        let started = std::time::Instant::now();
        while !store.join(&segment).exists() {
            assert!(started.elapsed() < Duration::from_secs(30), "{segment}");
            std::thread::sleep(Duration::from_millis(50));
        }
        source.stop();

        // The source's dump of its shared buffers came with the backup. In a restore it also
        // names what the backup does not have (a relation that was dropped since, a database
        // that was never there): two entries more, which a start of the restore must survive.
        let dump = target.data().join("autoprewarm.blocks");
        let text = std::fs::read_to_string(&dump).unwrap();
        let mut blocks: Vec<&str> = text.lines().skip(1).collect();
        assert!(!blocks.is_empty(), "the source wrote no dump");
        blocks.extend(["5,1663,999999,0,0", "999999,1663,999999,0,0"]);
        std::fs::write(
            &dump,
            format!("<<{}>>\n{}\n", blocks.len(), blocks.join("\n")),
        )
        .unwrap();

        // The restore: the agent's files of the small database, and the recovery settings.
        target.configure(256, None);
        let data = target.data();
        let owner = std::fs::metadata(&data).unwrap();
        // The settings of the source, read from the control file of its backup.
        let source_capacity = crate::pg_control::parse_capacity(
            &crate::proof::read_control(&target.volume()).unwrap(),
        )
        .unwrap();
        assert_eq!(source_capacity, Capacity::of_class(1024, 25));
        let capacity = Capacity::of_class(256, 25).at_least(source_capacity);
        let text = settings(fetch.to_str().unwrap(), None, &capacity).unwrap();
        prepare(&data, &text, owner.uid(), owner.gid()).unwrap();
        target.start();
        let session = target.agent().await;
        // Socket readiness includes hot standby: rows committed after the backup need not have
        // replayed yet. Assert the recovered contents only after the same promotion boundary
        // the restore executor requires, rather than racing the startup process.
        let began_replay_wait = std::time::Instant::now();
        while session
            .query("SELECT pg_catalog.pg_is_in_recovery()", &[])
            .await
            .unwrap()[0]
            .get::<_, bool>(0)
        {
            assert!(began_replay_wait.elapsed() < Duration::from_secs(30));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let rows = session.query("SELECT count(*) FROM t", &[]).await.unwrap();
        assert_eq!(rows[0].get::<_, i64>(0), 200);
        drop(session);
        // Autoprewarm read the dump during the replay, at the consistent state, and loaded some
        // of it.
        let (loaded, of) = target.prewarmed().await;
        assert!(loaded >= 1 && of == blocks.len() as u64, "{loaded} of {of}");

        // Recovery is over: the settings go, and the next start is the small database's own.
        target.stop();
        finish(
            &data,
            &spool_directory(&target.volume(), "op_cccccccccccccccccccc"),
        )
        .unwrap();
        target.start();
        let session = target.agent().await;
        for (name, value) in [("max_worker_processes", "4"), ("max_wal_senders", "0")] {
            let rows = session.query(&format!("SHOW {name}"), &[]).await.unwrap();
            assert_eq!(rows[0].get::<_, String>(0), value, "{name}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_move_target_must_also_be_the_source_on_a_timeline_after_its_last() {
        let id = "7697773764701949975";
        // The source slept on timeline 2; the target promoted onto 3.
        assert_eq!(
            verify_restored(&backup(), Some((id, 2)), &restored(false, id, 3)),
            Ok(())
        );
        // A target on timeline 2 stopped short of, or at, the source's end.
        assert_eq!(
            verify_restored(&backup(), Some((id, 2)), &restored(false, id, 2)),
            Err("no_recovery_point")
        );
        assert_eq!(
            verify_restored(
                &backup(),
                Some(("7697773764701949999", 2)),
                &restored(false, id, 3)
            ),
            Err("identity_mismatch")
        );
    }
}
