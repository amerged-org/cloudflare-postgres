// SPDX-License-Identifier: Apache-2.0
//! What the agent needs of the machine it runs on (plan 5.4, 5.6 jobs 3 and 4): the Linux users of
//! the databases, their thin volumes, their systemd units, `initdb` and the memory the kernel
//! reports. The agent's flows are written against this trait, so that they run against a real
//! PostgreSQL in a test on any machine; `Node` is the node itself, and the tests' `Local` stands
//! in for systemd and LVM only.
use crate::{
    diagnostics::probe,
    layout::Layout,
    link::NodeIdentity,
    storage::{self, Inventory, NoRoom, PoolSample, Removal, VolumeId},
    units::{
        self, Started, Timeline, UnitState,
        limits::Limits,
        slots::{Adopted, Bind, Bound, Snapshot},
    },
    update,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    future::Future,
    io,
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

/// What a boot loses, restored when the agent starts and before any page comes (plan 5.6 job 4,
/// the image's `README.md`): the CPU quota of every stopped unit is lifted, because a quota can
/// outlive a stop or an agent crash and would throttle the next start, and the socket directory of
/// every database the node has a volume of is made again, because `/run` is empty after a boot and
/// a start without it fails. What cannot be read now is left to the next time.
pub async fn restore_runtime<M: Machine>(machine: &M) {
    if let Ok(units) = machine.units().await {
        for unit in units.iter().filter(|unit| !unit.active.awake()) {
            let _ = machine.set_cpu_quota(&unit.database, None).await;
        }
    }
    if let Ok(inventory) = machine.inventory().await {
        for volume in inventory.volumes {
            if let Some(account) = machine.account(volume.id.database()) {
                let _ = machine.prepare_socket_directory(volume.id.database(), &account);
            }
        }
    }
}

/// `pgcf-agent check` makes its scratch volume and mounts it as the agent mounts every volume, in
/// the mount namespace of the process that runs it. A shell on the node has PID 1's, in which that
/// mount would stay: every unit's executor copies that namespace and reads its table again and
/// again, so a start would take longer for each volume mounted there (the image's README). The
/// check is refused there; the agent runs it from its own namespace, and a shell uses `nsenter`.
/// `own` and `init` are the two `ns/mnt` links of `/proc`.
pub fn refuse_init_mount_namespace(own: &Path, init: &Path) -> io::Result<()> {
    if std::fs::read_link(own)? == std::fs::read_link(init)? {
        return Err(io::Error::other(
            "this process has PID 1's mount namespace, in which the check would leave a volume \
             mounted for good; run it in the agent's: nsenter --target \"$(systemctl show \
             --property=MainPID --value pgcf-agent.service)\" --mount -- pgcf-agent check",
        ));
    }
    Ok(())
}

/// What the hello reports of the node's operating system (`NodeOs`, SEC-03): this boot, the running
/// kernel, the digest of the installed packages (`update::packages_digest`) and the digest of the
/// host files it holds, read from its disk (`hostfiles::observed_digest`). The agent reads it when
/// it starts and again after a maintenance cycle that did not reboot and after it wrote host
/// files, not with every sample.
pub async fn os_report<M: Machine>(machine: &M) -> Result<Value, crate::Error> {
    let boot = machine
        .boot()
        .ok_or("the boot and the kernel cannot be read")?;
    let installed =
        update::without_idle_kernels(machine.installed_packages().await?, &boot.kernel_release);
    let booted_at_ms = i64::try_from(boot.booted_at)?.saturating_mul(1000);
    let layout = machine.layout();
    let held = crate::hostfiles::State::load(&layout.host_files());
    Ok(json!({
        "boot_id": boot.id,
        "booted_at": crate::archive::facts::timestamp(booted_at_ms),
        "kernel_release": boot.kernel_release,
        "packages_sha256": update::packages_digest(&installed),
        "host_files_sha256": crate::hostfiles::observed_digest(&layout.host_root, &held, &boot.id),
    }))
}

/// How long the warm-up of the start path may take before the agent stops waiting for it.
pub const WARM_BOUND: Duration = Duration::from_secs(30);

/// After a boot the page cache is empty, and the first wake of a database would read what its
/// start runs from the disk: the helper systemd runs for every unit, `postgres`, and the libraries
/// that `postgres` loads. The kernel is asked to read the first two ahead, and `postgres -V` is
/// run once, which makes the loader map the libraries and touch the pages it needs; its answer is
/// dropped. Every step runs even when an earlier one failed, and the first failure is returned.
/// Past `bound` the warm-up is given up and `postgres` killed. The agent runs this in a task of
/// its own: a node that cannot warm its start path starts all the same.
pub async fn warm_start_path<M: Machine>(machine: &M, bound: Duration) -> io::Result<()> {
    let layout = machine.layout();
    let postgres = layout.postgres_bin.join("postgres");
    let steps = async {
        let server = read_ahead(postgres.clone()).await;
        let executor = read_ahead(layout.systemd_executor.clone()).await;
        let version = postgres_version(&postgres).await;
        server.and(executor).and(version)
    };
    tokio::time::timeout(bound, steps)
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

/// Advises the kernel to read `path` into the page cache (`POSIX_FADV_WILLNEED`). The reading is
/// the kernel's, in the background, and skipped when memory is short.
async fn read_ahead(path: PathBuf) -> io::Result<()> {
    tokio::task::spawn_blocking(move || advise_will_need(&std::fs::File::open(path)?))
        .await
        .map_err(io::Error::other)?
}
#[cfg(target_os = "linux")]
fn advise_will_need(file: &std::fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: a plain syscall on a descriptor that is open; length 0 means to the end of the
    // file. It returns the error number itself, not -1.
    let error = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_WILLNEED) };
    match error {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}
/// A laptop's tests have no such call; they run the other steps.
#[cfg(not(target_os = "linux"))]
fn advise_will_need(_file: &std::fs::File) -> io::Result<()> {
    Ok(())
}

/// `postgres -V`, killed when the future is dropped.
async fn postgres_version(program: &Path) -> io::Result<()> {
    let status = tokio::process::Command::new(program)
        .arg("-V")
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("postgres -V failed"))
    }
}

/// What the gateway's caps follow: the node's memory (`MemTotal`) and its cores.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeSize {
    pub memory_bytes: u64,
    pub cores: u32,
}
#[cfg(any(target_os = "linux", test))]
impl NodeSize {
    /// The gateway's caps for a node of this size, as the variables the gateway reads
    /// (`apps/native-gateway/README.md`). The accounted buffer memory is a thirty-second of the
    /// node's memory (192 MiB is the least, what the gateway has without a variable, and 2 GiB the
    /// most) and its reserve half of that; the sessions of all databases are as many as those
    /// buffers hold at 144 KiB a session (2,000 at the least, 24,000 at the most, which the
    /// gateway's descriptor limit allows beside its queues); and 32 connections for each core may
    /// have their request read at once (128 at the least, 1,024 at the most).
    pub(crate) fn gateway_limits(self) -> [(&'static str, u64); 4] {
        const MIB: u64 = 1 << 20;
        // The gateway's accounted memory for one session (`SESSION_MEMORY_BYTES` of its transport).
        const SESSION_BYTES: u64 = 144 * 1024;
        let memory = (self.memory_bytes / 32 / MIB).clamp(192, 2_048) * MIB;
        let reserve = memory / MIB / 2 * MIB;
        [
            ("PGCF_GATEWAY_MEMORY_BYTES", memory),
            ("PGCF_GATEWAY_RESERVE_BYTES", reserve),
            (
                "PGCF_GATEWAY_TOTAL_SESSIONS",
                (memory / SESSION_BYTES).clamp(2_000, 24_000),
            ),
            (
                "PGCF_GATEWAY_HANDSHAKES",
                (u64::from(self.cores) * 32).clamp(128, 1_024),
            ),
        ]
    }
}

/// The gateway's environment file (`EnvironmentFile=` of `pgcf-gateway.service`): the node's
/// region and ID, the caps that follow the node's size when it is known (without them the gateway
/// runs with its defaults), and the keyring derived for the node, which verifies only the routes
/// made for it. The keyring is one line in single quotes, which an environment file takes
/// literally.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn gateway_environment(
    node: &NodeIdentity,
    credentials: &serde_json::Value,
    size: Option<NodeSize>,
) -> io::Result<String> {
    let keyring = serde_json::to_string(&crate::node_link::route_keyring(credentials))?;
    if keyring.contains(['\'', '\n'])
        || !crate::valid_region(&node.region_id)
        || !pgcf_native_protocol::valid_pattern("node", &node.id)
    {
        return Err(io::Error::other("credentials that cannot be written"));
    }
    let limits: String = size
        .map(NodeSize::gateway_limits)
        .into_iter()
        .flatten()
        .map(|(name, value)| format!("{name}={value}\n"))
        .collect();
    Ok(format!(
        "PGCF_REGION_ID={}\nPGCF_NODE_ID={}\n{limits}PGCF_ROUTE_KEY='{keyring}'\n",
        node.region_id, node.id
    ))
}

/// The Linux user and group of a database: a fixed uid from the agent's range, named
/// `pgcf-<id>` (plan 5.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
}

#[cfg(test)]
pub(crate) mod local;
#[cfg(target_os = "linux")]
mod node;
#[cfg(target_os = "linux")]
pub use node::Node;

/// The arguments of `initdb` for a database cluster at `data`: the agent is the cluster's
/// superuser, and nobody logs in until the agent has written `pg_hba.conf` (a start without it
/// would refuse every login). Fresh clusters use PostgreSQL's built-in C.UTF-8 provider, so
/// their Unicode case behavior does not depend on the host libc. Existing and restored clusters
/// never run initdb and retain their own provider, locale and collation version.
pub fn initdb_arguments(data: &std::path::Path) -> Vec<String> {
    [
        "-D",
        &data.to_string_lossy(),
        "-U",
        crate::settings::AGENT_ROLE,
        "--auth-local=reject",
        "--auth-host=reject",
        "-E",
        "UTF8",
        "--no-instructions",
        "--locale-provider=builtin",
        "--locale=C.UTF-8",
    ]
    .map(String::from)
    .into()
}

pub trait Machine: Send + Sync + 'static {
    fn layout(&self) -> &Layout;

    // ---- the users of the databases
    /// The database's user: made with the uid the agent handed it, or found.
    fn ensure_account(&self, database: &str) -> impl Future<Output = io::Result<Account>> + Send;
    /// The user of a database the node has, if it has one.
    fn account(&self, database: &str) -> Option<Account>;
    /// Removes the user and gives its uid back, once the volume is gone (plan 5.10).
    fn remove_account(&self, database: &str) -> impl Future<Output = io::Result<()>> + Send;

    // ---- the thin volumes
    /// Creates the volume, its filesystem and its mount, or finishes what an earlier call left;
    /// the mount point belongs to `account` afterwards.
    fn create_volume(
        &self,
        id: &VolumeId,
        size_bytes: u64,
        account: &Account,
        policy: &storage::Policy,
    ) -> impl Future<Output = Result<(), storage::Error>> + Send;
    /// Whether the volume exists on the node.
    fn has_volume(
        &self,
        id: &VolumeId,
    ) -> impl Future<Output = Result<bool, storage::Error>> + Send;
    /// Whether the agent has the volume attached: mounted in its own mount namespace and linked
    /// for the database's unit, which starts on it and on no other volume. Not so after the
    /// agent restarted, until `mount_volumes` has attached it again, nor for a volume that is
    /// suspect or being repaired, nor for one whose link is missing though it is mounted.
    fn attached(&self, id: &VolumeId) -> bool;
    /// The volume a running unit of `database` has mounted: what it serves, whichever volume the
    /// agent has attached or ever has. `None` when no unit of the database runs. An error when a
    /// unit runs and its volume cannot be told: the agent's mount table is no witness of it, as
    /// the unit mounts the volume itself.
    fn unit_volume(
        &self,
        database: &str,
    ) -> impl Future<Output = Result<Option<VolumeId>, storage::Error>> + Send;
    /// After a boot: mounts the volume of every database in `current` that is formatted.
    fn mount_volumes(
        &self,
        current: &[VolumeId],
    ) -> impl Future<Output = Result<Vec<(VolumeId, storage::Error)>, storage::Error>> + Send;
    /// Unmounts the volume, which the next storage generation of its database needs: a database has
    /// one directory.
    fn unmount_volume(
        &self,
        id: &VolumeId,
    ) -> impl Future<Output = Result<(), storage::Error>> + Send;
    fn grow_volume(
        &self,
        id: &VolumeId,
        size_bytes: u64,
    ) -> impl Future<Output = Result<(), storage::Error>> + Send;
    /// The size of the volume's filesystem in bytes, as its superblock says: what a growth made it,
    /// and not what the volume has.
    fn filesystem_bytes(
        &self,
        id: &VolumeId,
    ) -> impl Future<Output = Result<u64, storage::Error>> + Send;
    fn remove_volume(
        &self,
        id: &VolumeId,
        removal: Removal,
    ) -> impl Future<Output = Result<(), storage::Error>> + Send;
    /// Returns the filesystem's free blocks to the pool (after every clean sleep).
    fn trim_volume(&self, id: &VolumeId)
    -> impl Future<Output = Result<(), storage::Error>> + Send;
    /// Whether the volume must be repaired before its database starts again.
    fn needs_repair(
        &self,
        id: &VolumeId,
    ) -> impl Future<Output = Result<bool, storage::Error>> + Send;
    /// The volumes a pool without writes tagged as suspect and no repair has cleared since.
    fn suspect_volumes(&self)
    -> impl Future<Output = Result<Vec<VolumeId>, storage::Error>> + Send;
    /// Full-pool recovery of one volume whose unit is stopped (plan 4.3).
    fn recover_volume(
        &self,
        id: &VolumeId,
        policy: &storage::Policy,
    ) -> impl Future<Output = Result<(), storage::Error>> + Send;
    fn inventory(&self) -> impl Future<Output = Result<Inventory, storage::Error>> + Send;
    /// Reads the pool (every 5 s) and keeps the reading for `room`.
    fn poll_pool(&self) -> impl Future<Output = Result<PoolSample, storage::Error>> + Send;
    /// The room rule of plan 4.6 on the latest reading of the pool.
    fn room(&self, policy: &storage::Policy) -> Result<(), NoRoom>;
    /// The device-mapper node of a volume, where its unit's write limits are set.
    fn device(&self, id: &VolumeId) -> String;

    // ---- the databases' directories and clusters
    /// The `archive_command` client of a database's PostgreSQL (plan 7.5).
    fn archive_command(&self, database: &str) -> String;
    /// The Linux user that reaches the databases as the agent role: the node's root.
    fn agent_user(&self) -> String;
    /// The Linux user of the gateway, who streams to a standby as the replication role.
    fn gateway_user(&self) -> String;
    /// `/run/pgcf/<id>`: owned by the database's user, readable by the gateway's group, mode 0750.
    /// It is gone after a boot, so the agent makes it for every database when it starts.
    fn prepare_socket_directory(&self, database: &str, account: &Account) -> io::Result<()>;
    /// Runs `initdb` as the database's user into `data`.
    fn initdb(
        &self,
        account: &Account,
        data: &std::path::Path,
    ) -> impl Future<Output = io::Result<()>> + Send;

    // ---- the units: slots, and the units of their own that an earlier agent started
    /// The database's unit: the slot that holds it, or its unit of its own.
    fn unit(&self, database: &str) -> impl Future<Output = Result<UnitState, units::Error>> + Send;
    /// Every database a slot holds, and every loaded unit of its own, whatever its state.
    fn units(&self) -> impl Future<Output = Result<Vec<UnitState>, units::Error>> + Send;
    /// The first half of every start of PostgreSQL: takes an idle slot or builds one, and binds the
    /// database to it (its limits and its two mounts). Nothing runs in it yet; the caller makes the
    /// archive socket know it, then calls `exec`. `Held` while any slot, or its unit of its own,
    /// holds the database.
    fn bind(
        &self,
        database: &str,
        bind: &Bind,
    ) -> impl Future<Output = Result<Bound, units::Error>> + Send;
    /// The second half: the order to execute PostgreSQL, and the wait for it to accept
    /// connections.
    fn exec(&self, bound: &Bound) -> impl Future<Output = Result<Started, units::Error>> + Send;
    /// What systemd and the journal recorded of the start that gave `started`: empty where the
    /// unit started again since.
    fn start_timeline(
        &self,
        database: &str,
        started: &Started,
    ) -> impl Future<Output = Result<Timeline, units::Error>> + Send;
    /// Waits for PostgreSQL that is starting, one the agent found coming up when it started.
    fn wait_started(
        &self,
        database: &str,
    ) -> impl Future<Output = Result<Started, units::Error>> + Send;
    /// A fast shutdown, returning when the unit is over; the slot that held the database is free
    /// again then.
    fn stop(&self, database: &str) -> impl Future<Output = Result<(), units::Error>> + Send;
    /// Ends the database's PostgreSQL by force, for a database that is being deleted and whose
    /// clean stop failed: every process of its unit is killed and the unit is stopped. A database
    /// with no unit is already ended.
    fn kill(&self, database: &str) -> impl Future<Output = Result<(), units::Error>> + Send;
    /// Sets the limits of the database's size on the slot that holds it, now. A database that is
    /// asleep holds nothing; its limits are those of the entry at its next bind.
    fn set_limits(
        &self,
        database: &str,
        limits: &Limits,
    ) -> impl Future<Output = Result<(), units::Error>> + Send;
    fn set_cpu_quota(
        &self,
        database: &str,
        millicores: Option<NonZeroU32>,
    ) -> impl Future<Output = Result<(), units::Error>> + Send;
    /// The memory ceiling of all databases together.
    fn set_slice_memory(
        &self,
        awake_budget_mib: u64,
    ) -> impl Future<Output = Result<(), units::Error>> + Send;

    // ---- the pool of slots
    /// When the agent starts, before anything is admitted: reads the slots back from the kernel
    /// (`slots::Pool::adopt`) and the units of their own that run.
    fn adopt_slots(&self) -> impl Future<Output = Result<Adopted, units::Error>> + Send;
    /// Builds one idle slot if fewer than `target` are idle; its number.
    fn refill_slot(
        &self,
        target: usize,
    ) -> impl Future<Output = Result<Option<u32>, units::Error>> + Send;
    /// Makes the user of the lowest slot number that has none, ahead of any wake (a wake never
    /// makes one); its number, or `None` when every number has one.
    fn make_slot_user(&self) -> impl Future<Output = Result<Option<u32>, units::Error>> + Send;
    /// Stops every idle slot: a fence, a maintenance order, a release of the slot's unit.
    fn drain_idle_slots(&self) -> impl Future<Output = usize> + Send;
    /// What the pool holds.
    fn slots(&self) -> Snapshot;
    /// The database a caller of the archive socket runs for: the process `pid` of uid `uid`, from
    /// the slot that holds it (its uid, its cgroup and its invocation) or, for a unit of its own
    /// that is still running, from its uid.
    fn caller(&self, uid: u32, pid: u32) -> Option<String>;

    // ---- the node's credentials
    /// Applies what Cloudflare delivered (`NodeCredentials`): the route keyring for the gateway and
    /// the Tunnel token for cloudflared, each where its unit reads it, and starts the units, or
    /// restarts them when `restart` (the credentials changed). The token is stored as an encrypted
    /// systemd credential and never appears on a command line.
    fn apply_credentials(
        &self,
        node: &NodeIdentity,
        credentials: &serde_json::Value,
        restart: bool,
    ) -> impl Future<Output = io::Result<()>> + Send;

    // ---- updates (plan 9.3)
    /// Restarts one of the image's own services and waits for the job.
    fn restart_service(&self, unit: &str) -> impl Future<Output = Result<(), units::Error>> + Send;
    /// The sha256 of the binary that the gateway's process runs, which is not the `current` one
    /// after a release switched the link and the gateway still serves its sessions. `None` while
    /// no gateway runs: one that starts takes the current binary.
    fn gateway_binary(&self) -> impl Future<Output = Option<String>> + Send;
    /// Starts one of the image's own services and waits for the job, which one that is up ends at
    /// once.
    fn start_service(&self, unit: &str) -> impl Future<Output = Result<(), units::Error>> + Send;
    /// Has systemd read its unit files again (`systemctl daemon-reload`), once a release has
    /// written host files (`hostfiles`). No unit restarts for it.
    fn daemon_reload(&self) -> impl Future<Output = Result<(), units::Error>> + Send;
    /// Runs `systemd-sysusers <file>`: makes the users and groups the file lists, as the postinst
    /// of a package does. It changes nothing for a user that exists. A boot does not do this for a
    /// file that changed (systemd-sysusers.service runs at a boot only when /usr is newer than
    /// /etc/.updated, which a file in /usr/lib/sysusers.d does not make it).
    fn run_sysusers(&self, file: &str) -> impl Future<Output = io::Result<()>> + Send;
    /// Runs `systemd-tmpfiles --create --remove <file>`: makes the directories and files the file
    /// lists and removes the files its `r` lines name (`--create` alone leaves them).
    fn run_tmpfiles(&self, file: &str) -> impl Future<Output = io::Result<()>> + Send;
    /// The installed Debian packages and their versions.
    fn installed_packages(
        &self,
    ) -> impl Future<Output = io::Result<BTreeMap<String, String>>> + Send;
    /// Installs these package files, each already checked against the lock's digest, with apt and
    /// without asking anything. The private archive directory holds those files under their
    /// canonical APT cache names. APT downloads nothing (`--no-download`).
    fn install_packages(
        &self,
        snapshot: &str,
        archive_dir: &Path,
        files: &[PathBuf],
    ) -> impl Future<Output = io::Result<()>> + Send;
    /// Purges these packages (`update::purgeable`) with dpkg, which refuses one that an installed
    /// package depends on. A package that is essential or protected is left alone. The names have been checked
    /// as package names: they are words of a command line.
    fn purge_packages(&self, names: &[String]) -> impl Future<Output = io::Result<()>> + Send;
    /// Reboots the node. The databases are asleep with their proofs when this is called.
    fn reboot(&self) -> impl Future<Output = io::Result<()>> + Send;
    /// The health check (`pgcf-agent check`, plan 5.6 job 10) of the release that is installed:
    /// ok only when the scratch database answered.
    fn health_check(&self) -> impl Future<Output = io::Result<()>> + Send;

    // ---- the kernel's facts
    /// This boot and the running kernel.
    fn boot(&self) -> Option<Boot>;
    /// The journal of the boot before this one as `journalctl` prints it with `--output=json`, one
    /// object a line (`diagnostics::boot_report::previous_boot_arguments`), or `None` when the journal
    /// holds no earlier boot.
    fn previous_boot_journal(&self) -> impl Future<Output = io::Result<Option<String>>> + Send;
    /// Runs a command of a probe on request (`diagnostics::probe`, SEC-09) to its end: a program of
    /// the system with the arguments the agent built, no shell, `LC_ALL=C`, nothing on its stdin.
    fn diagnostic(&self, argv: &probe::Argv) -> impl Future<Output = io::Result<Output>> + Send;
    /// The text of a file of `/proc` that the pressure probe reads.
    fn proc_file(&self, file: probe::ProcFile) -> io::Result<String>;
    /// `MemTotal` and `MemAvailable` now.
    fn memory(&self) -> Option<Memory>;
    /// The CPU times since boot, summed over the cores.
    fn cpu(&self) -> Option<CpuTimes>;
    /// The throttling of the database's unit since it started; `None` where it has no cgroup.
    fn throttle(&self, database: &str) -> Option<Throttle>;
}

/// This boot of the node and the kernel it runs (SEC-03).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Boot {
    /// `/proc/sys/kernel/random/boot_id`: a new one with every boot.
    pub id: String,
    /// `btime` of `/proc/stat`: the boot, in seconds since the epoch.
    pub booted_at: u64,
    /// `uname -r`, which `/proc/sys/kernel/osrelease` holds.
    pub kernel_release: String,
}
impl Boot {
    /// The boot of the texts of the three files, whose contents end in a newline. `None` if one
    /// is not what its file holds, or the kernel's release does not fit the contract.
    pub fn parse(boot_id: &str, stat: &str, osrelease: &str) -> Option<Self> {
        let (id, kernel_release) = (boot_id.trim(), osrelease.trim());
        let fits = (1..=64).contains(&kernel_release.len())
            && kernel_release.bytes().all(|byte| byte.is_ascii_graphic());
        if id.is_empty() || !fits {
            return None;
        }
        Some(Self {
            id: id.into(),
            booted_at: crate::sample::boot_time(stat)?,
            kernel_release: kernel_release.into(),
        })
    }
}

/// `MemTotal` and `MemAvailable` of `/proc/meminfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Memory {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

/// How often a unit's CPU quota stopped it, and for how long: `nr_throttled` and `throttled_usec`
/// of its `cpu.stat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Throttle {
    pub nr_throttled: u64,
    pub throttled_usec: u64,
}

/// The first line of `/proc/stat` and the cores it sums.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTimes {
    /// Time not idle (user, nice, system, irq, softirq, steal), in clock ticks.
    pub busy: u64,
    /// All time, in clock ticks.
    pub total: u64,
    /// Time the hypervisor ran something else while this machine wanted the CPU, in clock ticks,
    /// summed over the cores. It is part of `busy`.
    pub steal: u64,
    pub cores: u32,
    /// Clock ticks per second.
    pub ticks_per_second: u64,
}

#[cfg(test)]
mod tests {
    use super::{local::Local, *};
    use serde_json::json;

    fn node() -> NodeIdentity {
        NodeIdentity {
            id: "nod_nnnnnnnnnnnnnnnnnnnn".into(),
            uid: "0f6c2d8e-5b7a-4c1e-9a3b-2d4e6f8a0b1c".into(),
            hostname: "eu1".into(),
            region_id: "eu-dev".into(),
        }
    }

    #[test]
    fn a_boot_is_the_kernels_boot_id_the_boot_time_and_the_release_of_the_running_kernel() {
        let stat = "cpu  4705 150 1120 16250 520 10 55 20 0 0\nctxt 999\nbtime 1792318800\nprocesses 4242\n";
        assert_eq!(
            Boot::parse(
                "2f1c8a6e-3b57-4d0a-9c1e-7a4b5d6e8f90\n",
                stat,
                "6.12.111+deb13-amd64\n"
            ),
            Some(Boot {
                id: "2f1c8a6e-3b57-4d0a-9c1e-7a4b5d6e8f90".into(),
                booted_at: 1_792_318_800,
                kernel_release: "6.12.111+deb13-amd64".into(),
            })
        );
        let (id, kernel) = ("2f1c8a6e-3b57-4d0a-9c1e-7a4b5d6e8f90\n", "6.12.111\n");
        for broken in [
            Boot::parse("\n", stat, kernel),
            Boot::parse(id, "ctxt 1\n", kernel),
            Boot::parse(id, stat, "\n"),
            Boot::parse(id, stat, &"k".repeat(65)),
            Boot::parse(id, stat, "6.12 amd64\n"),
        ] {
            assert_eq!(broken, None);
        }
    }

    #[tokio::test]
    async fn a_fresh_native_database_uses_builtin_utf8_without_changing_existing_database_locales()
    {
        use crate::{agent::testing::Rig, postgres, roles};
        let Some(rig) = Rig::new("builtin-locale").await else {
            return;
        };
        let (entry, _) = rig.create().await;
        let socket = rig.machine.layout().socket_directory(&entry.id);
        let session = postgres::connect(&socket, crate::settings::AGENT_ROLE, &entry.id)
            .await
            .unwrap();
        let row = session.query(
            "SELECT datlocprovider::text,datlocale,datcollversion,pg_encoding_to_char(encoding) FROM pg_database WHERE datname=current_database()",
            &[],
        ).await.unwrap().remove(0);
        assert_eq!(row.get::<_, String>(0), "b");
        assert_eq!(row.get::<_, String>(1), "C.UTF-8");
        assert_eq!(row.get::<_, String>(2), "1");
        assert_eq!(row.get::<_, String>(3), "UTF8");
        let row = session.query(
            "SELECT lower('ÄÖẞİΣ'),upper('äößıſς'), 'İstanbul' ILIKE 'i%', ARRAY(SELECT value FROM unnest(ARRAY['Ä','a','A','é','é','東京','😀']) value ORDER BY value)",
            &[],
        ).await.unwrap().remove(0);
        assert_eq!(row.get::<_, String>(0), "äößiσ");
        assert_eq!(row.get::<_, String>(1), "ÄÖßISΣ");
        assert!(row.get::<_, bool>(2));
        assert_eq!(
            row.get::<_, Vec<String>>(3),
            ["A", "a", "é", "Ä", "é", "東京", "😀"]
        );

        // Reconciliation must never rewrite a database's existing provider or locale.
        let agent = rig.agent(&entry.id).await;
        agent
            .batch_long(
                "CREATE DATABASE legacy_locale TEMPLATE template0 LOCALE_PROVIDER libc LOCALE 'C'",
            )
            .await
            .unwrap();
        roles::ensure_database(&agent, "legacy_locale", "app")
            .await
            .unwrap();
        let row = agent.query("SELECT datlocprovider::text,datcollate,datctype FROM pg_database WHERE datname='legacy_locale'", &[]).await.unwrap().remove(0);
        assert_eq!(row.get::<_, String>(0), "c");
        assert_eq!(row.get::<_, String>(1), "C");
        assert_eq!(row.get::<_, String>(2), "C");
    }

    #[tokio::test]
    async fn the_os_report_names_the_boot_the_kernel_and_the_installed_packages() {
        use crate::{machine::local::Local, node_link::contract_valid, update::packages_digest};
        let Some(machine) = Local::new("os-report") else {
            return;
        };
        machine.set_packages(&[("bash", "5.2"), ("libc6", "2.41-1")]);
        let hello = |os: &serde_json::Value| json!({"type": "hello", "protocol": 1, "agent_version": "0.1.0", "release_id": null, "os": os});
        let first = os_report(&machine).await.unwrap();
        assert!(
            contract_valid("AgentLinkMessage", &hello(&first)),
            "{first}"
        );
        assert_eq!(
            first["packages_sha256"],
            packages_digest(&machine.installed_packages().await.unwrap())
        );
        // A reboot is another boot ID, and a kernel installed before it is the kernel after it.
        // The previous kernel stays installed, and of the kernels the running one counts alone.
        machine.set_packages(&[
            ("bash", "5.2"),
            ("linux-image-6.12.111+deb13-amd64", "6.12.111-1"),
            ("linux-image-6.12.113+deb13-amd64", "6.12.113-1"),
        ]);
        machine.reboot().await.unwrap();
        let second = os_report(&machine).await.unwrap();
        assert!(
            contract_valid("AgentLinkMessage", &hello(&second)),
            "{second}"
        );
        assert_ne!(second["boot_id"], first["boot_id"]);
        assert_eq!(second["kernel_release"], "6.12.113+deb13-amd64");
        assert_ne!(first["kernel_release"], second["kernel_release"]);
        assert_eq!(
            second["packages_sha256"],
            packages_digest(&BTreeMap::from([
                ("bash".to_string(), "5.2".to_string()),
                (
                    "linux-image-6.12.113+deb13-amd64".to_string(),
                    "6.12.113-1".to_string()
                ),
            ]))
        );
    }

    #[tokio::test]
    async fn a_boot_starts_the_highest_kernel_version_not_the_last_name() {
        use crate::machine::local::Local;
        let Some(machine) = Local::new("os-kernel-order") else {
            return;
        };
        // 6.12.99 sorts after 6.12.113 as text, and 6.9 after 6.12: GRUB orders by version.
        for (images, newest) in [
            (
                ["6.12.99-amd64", "6.12.113+deb13-amd64"],
                "6.12.113+deb13-amd64",
            ),
            (["6.9.12-amd64", "6.12.1-amd64"], "6.12.1-amd64"),
        ] {
            let packages: Vec<(String, &str)> = images
                .iter()
                .map(|abi| (format!("linux-image-{abi}"), "1"))
                .collect();
            let packages: Vec<(&str, &str)> = packages
                .iter()
                .map(|(name, v)| (name.as_str(), *v))
                .collect();
            machine.set_packages(&packages);
            machine.reboot().await.unwrap();
            assert_eq!(machine.boot().unwrap().kernel_release, newest);
        }
    }

    #[test]
    fn the_gateways_caps_follow_the_nodes_memory_and_cores_and_never_fall_below_its_defaults() {
        let environment = |size: NodeSize| {
            let keyring = json!({"active": "k1", "keys": {"k1": "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc"}});
            gateway_environment(&node(), &json!({"route_keyring": keyring}), Some(size)).unwrap()
        };
        let value = |text: &str, name: &str| -> u64 {
            text.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
                .unwrap()
                .parse()
                .unwrap()
        };
        const GIB: u64 = 1 << 30;
        // A node of 12 GiB and 6 cores: a thirty-second of its memory for the gateway's buffers,
        // half of that for the reserve, the sessions those buffers hold, 32 handshakes a core.
        let text = environment(NodeSize {
            memory_bytes: 12 * GIB,
            cores: 6,
        });
        assert_eq!(value(&text, "PGCF_GATEWAY_MEMORY_BYTES"), 384 << 20);
        assert_eq!(value(&text, "PGCF_GATEWAY_RESERVE_BYTES"), 192 << 20);
        assert_eq!(value(&text, "PGCF_GATEWAY_TOTAL_SESSIONS"), 2_730);
        assert_eq!(value(&text, "PGCF_GATEWAY_HANDSHAKES"), 192);
        // A small node gets what the gateway has without them, and a very large one is capped.
        let small = environment(NodeSize {
            memory_bytes: GIB,
            cores: 1,
        });
        assert_eq!(
            [
                value(&small, "PGCF_GATEWAY_MEMORY_BYTES"),
                value(&small, "PGCF_GATEWAY_RESERVE_BYTES"),
                value(&small, "PGCF_GATEWAY_TOTAL_SESSIONS"),
                value(&small, "PGCF_GATEWAY_HANDSHAKES"),
            ],
            [192 << 20, 96 << 20, 2_000, 128]
        );
        let large = environment(NodeSize {
            memory_bytes: 512 * GIB,
            cores: 128,
        });
        assert_eq!(value(&large, "PGCF_GATEWAY_MEMORY_BYTES"), 2 * GIB);
        assert_eq!(value(&large, "PGCF_GATEWAY_HANDSHAKES"), 1_024);
        // The gateway takes every value of every size: its own parser and byte-budget check.
        for size in [(GIB, 1), (12 * GIB, 6), (64 * GIB, 16), (512 * GIB, 128)] {
            let text = environment(NodeSize {
                memory_bytes: size.0,
                cores: size.1,
            });
            let read = |name: &str| {
                text.lines()
                    .find_map(|line| line.strip_prefix(name)?.strip_prefix('=').map(String::from))
            };
            pgcf_native_gateway::transport::Limits::from_environment(read).unwrap();
            let bytes = |name| value(&text, name) as usize;
            pgcf_native_gateway::budget::check_bounds(
                bytes("PGCF_GATEWAY_MEMORY_BYTES"),
                96 << 20,
                bytes("PGCF_GATEWAY_RESERVE_BYTES"),
                3 << 20,
            )
            .unwrap();
        }
    }

    #[test]
    fn the_gateways_environment_names_its_region_its_node_and_the_nodes_keyring() {
        let keyring =
            json!({"active": "k1", "keys": {"k1": "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc"}});
        let text = gateway_environment(&node(), &json!({"route_keyring": keyring}), None).unwrap();
        assert_eq!(
            text,
            format!(
                "PGCF_REGION_ID=eu-dev\nPGCF_NODE_ID=nod_nnnnnnnnnnnnnnnnnnnn\nPGCF_ROUTE_KEY='{keyring}'\n"
            )
        );
        // What the gateway reads is what the file says: its three variables parse as it parses them.
        let value = text.lines().last().unwrap();
        let ring = value
            .strip_prefix("PGCF_ROUTE_KEY='")
            .and_then(|rest| rest.strip_suffix('\''))
            .unwrap();
        assert!(pgcf_native_protocol::route::Keyring::parse(ring).is_ok());
    }

    /// A boot loses what lived in memory and in `/run`: the CPU quota of a unit that stopped, and
    /// the socket directories of the databases. The agent restores both when it starts, before a
    /// page comes (the image's boot test requires the directory of a database it made).
    #[tokio::test]
    async fn the_agent_restores_the_quotas_and_the_socket_directories_a_boot_lost() {
        use crate::{agent::check::SCRATCH, machine::local::Local, storage::VolumeId};
        use std::os::unix::fs::PermissionsExt;
        let Some(machine) = Local::new("restore") else {
            return;
        };
        let account = machine.ensure_account(SCRATCH).await.unwrap();
        let volume = VolumeId::new(SCRATCH, 1).unwrap();
        let policy = crate::storage::Policy {
            reserve_bytes: 0,
            metadata_no_room_percent: 100,
            sample_max_age: std::time::Duration::from_secs(60),
        };
        machine
            .create_volume(&volume, 1 << 30, &account, &policy)
            .await
            .unwrap();
        // The unit stopped, and a quota outlived the stop; /run is empty.
        machine.add_stopped_unit(SCRATCH);
        machine
            .set_cpu_quota(SCRATCH, std::num::NonZeroU32::new(250))
            .await
            .unwrap();
        let directory = machine.layout().socket_directory(SCRATCH);
        let _ = std::fs::remove_dir_all(&directory);
        restore_runtime(&machine).await;
        assert_eq!(machine.quota(SCRATCH), Some(None));
        assert_eq!(
            std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    /// A machine whose `postgres` records its arguments in the returned file, and with `stays`
    /// its process ID too, and then becomes a `sleep`; the executor of systemd is a file of the
    /// test. `None` where there is no PostgreSQL 18 (the tests skip).
    fn fake_start_path(label: &str, stays: bool) -> Option<(Local, PathBuf)> {
        use std::os::unix::fs::PermissionsExt;
        let machine = Local::new(label)?;
        let directory = crate::testpg::directory(label);
        let bin = directory.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let marker = directory.join("marker");
        let stay = if stays {
            format!("echo $$ >> '{}'\nexec sleep 60\n", marker.display())
        } else {
            String::new()
        };
        let program = bin.join("postgres");
        std::fs::write(
            &program,
            format!("#!/bin/sh\necho \"$@\" > '{}'\n{stay}", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let executor = directory.join("systemd-executor");
        std::fs::write(&executor, vec![0u8; 1 << 20]).unwrap();
        let machine = machine.with_layout(|layout| {
            layout.postgres_bin = bin;
            layout.systemd_executor = executor;
        });
        Some((machine, marker))
    }

    /// After a boot the page cache is empty. The agent asks `postgres` for its version, which
    /// makes the loader read the server's libraries, and has the kernel read the server and the
    /// executor of systemd ahead, so that the first wake finds them in memory.
    #[tokio::test]
    async fn the_agent_asks_postgres_for_its_version_and_reads_the_start_path_ahead() {
        let Some((machine, marker)) = fake_start_path("warm", false) else {
            return;
        };
        warm_start_path(&machine, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "-V\n");

        // A file that is not there is that step's failure, and the other steps still run.
        let Some((machine, marker)) = fake_start_path("warm-missing", false) else {
            return;
        };
        let machine = machine.with_layout(|layout| {
            layout.systemd_executor = layout.systemd_executor.with_file_name("missing");
        });
        let error = warm_start_path(&machine, Duration::from_secs(10))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "-V\n");
    }

    /// Advice for a file that is there, and the error of one that is not; no machine is needed.
    #[tokio::test]
    async fn the_kernel_is_advised_to_read_a_file_that_is_there() {
        let file = crate::testpg::directory("read-ahead").join("file");
        std::fs::write(&file, vec![0u8; 1 << 20]).unwrap();
        read_ahead(file.clone()).await.unwrap();
        let error = read_ahead(file.with_file_name("missing"))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    /// A start path that does not answer is waited for as long as the bound, and its process
    /// does not outlive it.
    #[tokio::test]
    async fn a_warm_up_that_does_not_finish_ends_at_its_bound_and_leaves_no_process() {
        let Some((machine, marker)) = fake_start_path("warm-stuck", true) else {
            return;
        };
        let started = std::time::Instant::now();
        let warm =
            tokio::spawn(async move { warm_start_path(&machine, Duration::from_secs(3)).await });
        // The process is running once it has written its ID, the second line.
        let pid = loop {
            let text = std::fs::read_to_string(&marker).unwrap_or_default();
            if let Some(pid) = text.lines().nth(1) {
                break pid.to_string();
            }
            assert!(started.elapsed() < Duration::from_secs(3), "it never ran");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let error = warm.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        for _ in 0..100 {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid])
                .output()
                .unwrap()
                .status
                .success();
            if !alive {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the process {pid} of the warm-up is still running");
    }

    /// The check refuses PID 1's mount namespace and runs in any other, whose link differs.
    #[test]
    fn the_check_is_refused_in_the_mount_namespace_of_pid_1_and_runs_in_another() {
        let directory = crate::testpg::directory("namespaces");
        let link = |name: &str, target: &str| {
            let path = directory.join(name);
            std::os::unix::fs::symlink(target, &path).unwrap();
            path
        };
        let init = link("init", "mnt:[4026531841]");
        let shell = link("shell", "mnt:[4026531841]");
        let agent = link("agent", "mnt:[4026532612]");
        let refused = refuse_init_mount_namespace(&shell, &init).unwrap_err();
        assert!(refused.to_string().contains("nsenter"), "{refused}");
        refuse_init_mount_namespace(&agent, &init).unwrap();
        // A namespace that cannot be read is no answer.
        assert!(refuse_init_mount_namespace(&directory.join("missing"), &init).is_err());
    }

    /// The credentials may carry a property this build does not name, in the keyring too. The
    /// gateway parses its keyring strictly, so only what the contract names reaches its environment:
    /// a property of a later release must not keep the gateway from starting.
    #[test]
    fn a_property_the_keyring_has_that_this_build_does_not_name_is_not_written_to_the_gateway() {
        let keyring =
            json!({"active": "k1", "keys": {"k1": "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc"}});
        let mut later = keyring.clone();
        later["a_property_of_a_later_release"] = 1.into();
        assert_eq!(
            gateway_environment(&node(), &json!({"route_keyring": later}), None).unwrap(),
            gateway_environment(&node(), &json!({"route_keyring": keyring}), None).unwrap()
        );
    }

    #[test]
    fn credentials_that_could_break_out_of_the_line_are_not_written() {
        let credentials = json!({"route_keyring": {"active": "it's"}});
        assert!(gateway_environment(&node(), &credentials, None).is_err());
        let credentials = json!({"route_keyring": {"active": "k1"}});
        for broken in [
            NodeIdentity {
                id: "nod_short".into(),
                ..node()
            },
            NodeIdentity {
                region_id: "EU\nPGCF_X=1".into(),
                ..node()
            },
        ] {
            assert!(gateway_environment(&broken, &credentials, None).is_err());
        }
    }
}
