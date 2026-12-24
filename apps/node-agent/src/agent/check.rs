// SPDX-License-Identifier: Apache-2.0
//! `pgcf-agent check` (plan 5.6 job 10, 9.1): the node's whole local path on one scratch database,
//! without Cloudflare. The first call makes the database's user, its thin volume, its filesystem
//! and its cluster; every call writes the configuration, starts the unit, asks PostgreSQL over its
//! socket as the agent and stops the unit. The image's boot test runs it after the first boot and
//! again after a reboot and requires the same volume both times.
//!
//! The scratch database belongs to no page, so nothing of Cloudflare's reaches it: it has no
//! archive, no roles and no admission, and it is not the agent's to place, wake or delete. Its
//! user is a system account of the system's own range, so the agent's table of uids is never
//! written by a second process. It starts as every database does, in a slot, but in the slot
//! the check alone has (`slots::CHECK_SLOT`): it never takes an idle slot of the agent's pool and
//! never finds one, and a check that was killed leaves a slot that the next one adopts.
use super::build::write_owned;
use crate::{
    Error,
    machine::{Account, Machine},
    postgres, settings,
    settings::Settings,
    storage::{self, VolumeId},
    units::{limits::Limits, slots::Bind},
};
use std::time::Duration;

pub mod report;
use report::Stage;

/// The scratch database's identifier, a valid database id no placement ever draws (they are random).
pub const SCRATCH: &str = "pgcfcheckscratch0000";
/// The smallest database: a 1 GiB volume, which a thin pool commits almost nothing for.
const VOLUME_BYTES: u64 = 1 << 30;
const MEMORY_MIB: u64 = 256;
const MAX_CONNECTIONS: u32 = 10;
const ARCHIVE_TIMEOUT_SECONDS: u32 = 60;

/// What a check found.
#[derive(Debug, PartialEq, Eq)]
pub struct Checked {
    /// Whether this call made the scratch database; later calls wake it.
    pub created: bool,
    /// The uid the postmaster ran as, which is its slot's.
    pub uid: u32,
    /// The slot it ran in: the one the check has to itself.
    pub slot: Option<u32>,
}

/// The room rule for the scratch volume: the pool takes it while it takes writes at all.
fn policy() -> storage::Policy {
    storage::Policy {
        reserve_bytes: 0,
        metadata_no_room_percent: 100,
        sample_max_age: Duration::from_secs(60),
    }
}

/// Makes or wakes the scratch database, queries it and stops it. `account` is the database's user.
/// The unit is stopped when this returns, whether the database answered or not.
pub async fn run<M: Machine>(machine: &M, account: &Account) -> Result<Checked, Error> {
    let volume =
        VolumeId::new(SCRATCH, 1).map_err(|error| report::at(Stage::VolumeIdentity, error))?;
    let layout = machine.layout();
    let data = layout.data(SCRATCH);
    // A call that was killed left its slot running; the files are rewritten only while it is down.
    machine
        .adopt_slots()
        .await
        .map_err(|error| report::at(Stage::AdoptSlots, error))?;
    machine
        .stop(SCRATCH)
        .await
        .map_err(|error| report::at(Stage::StopPrevious, error))?;
    machine
        .poll_pool()
        .await
        .map_err(|error| report::at(Stage::PoolSample, error))?;
    // Finishes what an earlier call left: it makes the volume and its filesystem, or only mounts it.
    let create_needs_repair = match machine
        .create_volume(&volume, VOLUME_BYTES, account, &policy())
        .await
    {
        Ok(()) => false,
        Err(storage::Error::NeedsRepair) => true,
        Err(error) => return Err(report::at(Stage::VolumeCreate, error)),
    };
    // A mounted suspect can make create succeed with its start link withheld. Only this fixed
    // scratch volume is repaired, after its unit stopped, using storage's offline holder guards.
    let suspect = machine
        .needs_repair(&volume)
        .await
        .map_err(|error| report::at(Stage::VolumeCreate, error))?;
    if create_needs_repair || suspect {
        machine
            .recover_volume(&volume, &policy())
            .await
            .map_err(|error| report::at(Stage::VolumeCreate, error))?;
        // Repair keeps an existing cluster. A missing marker must never turn it into initdb.
        if !data.join("PG_VERSION").exists() {
            return Err(report::invariant(Stage::VolumeCreate));
        }
    }
    let created = !data.join("PG_VERSION").exists();
    if created {
        machine
            .initdb(account, &data)
            .await
            .map_err(|error| report::at(Stage::Initdb, error))?;
    }
    let conf = settings::postgresql_conf(&Settings {
        socket_directory: &layout.socket_directory(SCRATCH),
        memory_mib: MEMORY_MIB,
        volume_bytes: VOLUME_BYTES,
        max_connections: MAX_CONNECTIONS,
        archive_timeout_seconds: ARCHIVE_TIMEOUT_SECONDS,
        archive_command: None,
        replicated: false,
    })
    .ok_or_else(|| report::invariant(Stage::SettingsBuild))?;
    let ident = settings::pg_ident(&machine.agent_user(), &account.name)
        .ok_or_else(|| report::invariant(Stage::SettingsBuild))?;
    for (name, content) in [
        ("postgresql.conf", conf.as_str()),
        ("pg_hba.conf", settings::PG_HBA),
        ("pg_ident.conf", ident.as_str()),
    ] {
        write_owned(&data, name, content, account)
            .map_err(|error| report::at(Stage::SettingsWrite, error))?;
    }
    machine
        .prepare_socket_directory(SCRATCH, account)
        .map_err(|error| report::at(Stage::SocketPrepare, error))?;
    let answered = answer(machine, account, &data).await;
    let stopped = machine.stop(SCRATCH).await;
    let (uid, slot) = answered?;
    stopped.map_err(|error| report::at(Stage::StopAfter, error))?;
    Ok(Checked { created, uid, slot })
}

/// Starts the unit and asks it: the postmaster runs as the database's user on the volume's data
/// directory, and PostgreSQL answers the agent over the socket.
async fn answer<M: Machine>(
    machine: &M,
    account: &Account,
    data: &std::path::Path,
) -> Result<(u32, Option<u32>), Error> {
    let volume =
        VolumeId::new(SCRATCH, 1).map_err(|error| report::at(Stage::VolumeIdentity, error))?;
    let bind = Bind {
        device: machine.device(&volume).into(),
        data: machine.layout().data(SCRATCH),
        properties: Limits {
            memory_mib: MEMORY_MIB,
            cpu_millicores: 1000,
            tasks_max: crate::units::limits::tasks_max(MAX_CONNECTIONS),
            io: None,
        }
        .properties(),
        volume,
        account: account.clone(),
    };
    // The check's slot is built like the pool's, here and not in the bind: its user is made by the
    // refill, never by a start.
    machine
        .refill_slot(1)
        .await
        .map_err(|error| report::at(Stage::SlotRefill, error))?;
    let bound = machine
        .bind(SCRATCH, &bind)
        .await
        .map_err(|error| report::at(Stage::SlotBind, error))?;
    let started = machine
        .exec(&bound)
        .await
        .map_err(|error| report::at(Stage::SlotExec, error))?;
    if started.slot.is_none() {
        return Err(report::invariant(Stage::SlotExec));
    }
    let session = postgres::agent(&machine.layout().socket_directory(SCRATCH))
        .await
        .map_err(|error| report::at(Stage::SqlConnect, error))?;
    let rows = session
        .query(
            "SELECT 1::int4 AS answer, current_setting('data_directory') AS data",
            &[],
        )
        .await
        .map_err(|error| report::at(Stage::SqlQuery, error))?;
    let row = rows
        .first()
        .ok_or_else(|| report::invariant(Stage::SqlValidate))?;
    if row.get::<_, i32>("answer") != 1 {
        return Err(report::invariant(Stage::SqlValidate));
    }
    let reported = row.get::<_, String>("data");
    if std::fs::canonicalize(&reported).map_err(|error| report::at(Stage::SqlValidate, error))?
        != std::fs::canonicalize(data).map_err(|error| report::at(Stage::SqlValidate, error))?
    {
        return Err(report::invariant(Stage::SqlValidate));
    }
    Ok((started.uid, started.slot.map(|report| report.slot)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{machine::local::Local, proof::read_control};

    fn identity(machine: &Local) -> Vec<u8> {
        let bytes = read_control(&machine.layout().volume(SCRATCH)).unwrap();
        // The first eight bytes of pg_control are the cluster's system identifier.
        bytes[..8].to_vec()
    }

    #[tokio::test]
    async fn the_first_check_makes_the_scratch_database_and_the_next_wakes_the_same_one() {
        let Some(machine) = Local::new("check") else {
            return;
        };
        let account = machine.ensure_account(SCRATCH).await.unwrap();

        let first = run(&machine, &account).await.unwrap();
        assert!(first.created);
        assert_eq!(first.uid, account.uid);
        assert!(!machine.running(SCRATCH), "the check leaves the unit down");
        let made = identity(&machine);
        let volume = VolumeId::new(SCRATCH, 1).unwrap();
        let sentinel = machine.layout().data(SCRATCH).join("check-sentinel");
        std::fs::write(&sentinel, b"same scratch cluster").unwrap();
        let other = VolumeId::new("b1c2d3e4f5g6h7i8j9k0", 1).unwrap();
        let other_account = machine.ensure_account(other.database()).await.unwrap();
        machine
            .create_volume(&other, VOLUME_BYTES, &other_account, &policy())
            .await
            .unwrap();
        let other_sentinel = machine.layout().volume(other.database()).join("kept");
        std::fs::write(&other_sentinel, b"another volume is untouched").unwrap();
        machine.mark_suspect(&other);

        // A mounted suspect can make create succeed while its start link stays withheld.
        machine.mark_suspect(&volume);
        let second = run(&machine, &account).await.unwrap();
        assert!(!second.created);
        assert!(!machine.running(SCRATCH));
        assert!(!machine.is_suspect(&volume));
        assert_eq!(identity(&machine), made, "the same cluster, not a new one");
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"same scratch cluster");

        // After the mount namespace is gone, create refuses this existing suspect volume.
        machine.forget_mounts();
        machine.mark_suspect(&volume);
        machine.fail_next_volume_creation(storage::Error::NeedsRepair);
        assert!(!run(&machine, &account).await.unwrap().created);
        assert!(!machine.is_suspect(&volume));
        assert!(!machine.running(SCRATCH));
        assert_eq!(identity(&machine), made);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"same scratch cluster");
        assert!(machine.is_suspect(&other));
        assert_eq!(
            std::fs::read(&other_sentinel).unwrap(),
            b"another volume is untouched"
        );
        assert_eq!(machine.volumes().len(), 2);
        let calls = machine.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| **call == format!("recover {SCRATCH}"))
                .count(),
            2
        );
        assert!(
            !calls
                .iter()
                .any(|call| call == &format!("recover {}", other.database())
                    || call.starts_with("remove "))
        );
    }

    /// The check starts the scratch database as every database starts, in a slot, but in the one
    /// that is its own: the process of `pgcf-agent check` has no other, so it can neither take an
    /// idle slot of the agent's pool nor leave one behind.
    #[tokio::test]
    async fn the_check_runs_in_the_slot_of_its_own_and_no_other() {
        let Some(machine) = Local::for_check("check-slot") else {
            return;
        };
        let account = machine.ensure_account(SCRATCH).await.unwrap();
        let checked = run(&machine, &account).await.unwrap();
        assert_eq!(checked.slot, Some(crate::units::slots::CHECK_SLOT));
        assert_eq!(
            machine.slots(),
            crate::units::slots::Snapshot::default(),
            "the slot is free again"
        );
    }

    #[tokio::test]
    async fn a_database_that_does_not_start_fails_the_check_and_the_next_call_recovers() {
        let Some(machine) = Local::new("check-fail") else {
            return;
        };
        let account = machine.ensure_account(SCRATCH).await.unwrap();
        run(&machine, &account).await.unwrap();

        machine.fail_next_start();
        let failure = run(&machine, &account).await.unwrap_err();
        let cli = report::Failure::for_cli(&failure);
        let failure = failure.downcast_ref::<report::Failure>().unwrap();
        assert_eq!(failure.stage, report::Stage::SlotExec);
        assert_eq!(failure.class, report::Class::UnitsRefused);
        assert_eq!(cli, *failure);
        assert!(!machine.running(SCRATCH));

        assert!(!run(&machine, &account).await.unwrap().created);
    }

    #[tokio::test]
    async fn busy_or_unrepairable_scratch_stays_stopped_and_keeps_its_cluster() {
        let Some(machine) = Local::new("check-repair-refused") else {
            return;
        };
        let account = machine.ensure_account(SCRATCH).await.unwrap();
        run(&machine, &account).await.unwrap();
        let volume = VolumeId::new(SCRATCH, 1).unwrap();
        let made = identity(&machine);
        let sentinel = machine.layout().data(SCRATCH).join("check-sentinel");
        std::fs::write(&sentinel, b"repair must keep this").unwrap();
        let starts = || {
            machine
                .calls()
                .iter()
                .filter(|call| **call == format!("start {SCRATCH}"))
                .count()
        };
        let before = starts();
        machine.mark_suspect(&volume);
        machine.hold_volume(&volume);
        let error = run(&machine, &account).await.unwrap_err();
        let report = error.downcast_ref::<report::Failure>().unwrap();
        assert_eq!(report.stage, Stage::VolumeCreate);
        assert_eq!(report.class, report::Class::StorageBusy);
        assert!(machine.is_suspect(&volume));
        assert!(!machine.running(SCRATCH));
        assert_eq!(starts(), before, "a held volume never reaches PostgreSQL");
        machine.release_volume(&volume);

        machine.fail_next_volume_repair(storage::Error::Fsck(4));
        let error = run(&machine, &account).await.unwrap_err();
        let report = error.downcast_ref::<report::Failure>().unwrap();
        assert_eq!(report.stage, Stage::VolumeCreate);
        assert_eq!(report.class, report::Class::StorageFsckFailed);
        assert_eq!(report.exit_code, Some(4));
        assert!(machine.is_suspect(&volume));
        assert!(!machine.running(SCRATCH));
        assert_eq!(
            starts(),
            before,
            "a refused repair never reaches PostgreSQL"
        );
        assert_eq!(identity(&machine), made);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"repair must keep this");
        assert!(!run(&machine, &account).await.unwrap().created);
        assert_eq!(identity(&machine), made);
        assert_eq!(machine.volumes().len(), 1);
        assert!(
            !machine
                .calls()
                .iter()
                .any(|call| call.starts_with("remove "))
        );
    }

    #[tokio::test]
    async fn repaired_existing_scratch_without_cluster_marker_is_not_initialized_again() {
        let Some(machine) = Local::new("check-repair-no-reset") else {
            return;
        };
        let account = machine.ensure_account(SCRATCH).await.unwrap();
        run(&machine, &account).await.unwrap();
        let made = identity(&machine);
        let data = machine.layout().data(SCRATCH);
        std::fs::rename(data.join("PG_VERSION"), data.join("PG_VERSION.kept")).unwrap();
        machine.mark_suspect(&VolumeId::new(SCRATCH, 1).unwrap());
        let error = run(&machine, &account).await.unwrap_err();
        let report = error.downcast_ref::<report::Failure>().unwrap();
        assert_eq!(report.stage, Stage::VolumeCreate);
        assert_eq!(report.class, report::Class::Invariant);
        assert!(!data.join("PG_VERSION").exists());
        assert_eq!(identity(&machine), made);
        assert!(!machine.running(SCRATCH));
    }
}
