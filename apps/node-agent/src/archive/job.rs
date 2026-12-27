// SPDX-License-Identifier: Apache-2.0
//! The barman-cloud jobs of a database (plan 7.4-7.8): each runs as the database's own Linux user
//! in `pgcfbackup.slice`, as a transient unit the agent starts with `systemd-run`. The unit has
//! network access and a memory limit of its own; it sees its database's volume and nothing else of
//! the node's state, and it holds the one credential scoped to its database's archive prefix.
//!
//! A job mounts the volume itself (`MountImages=` of the device it is given), like the database's
//! unit does: the agent's own mount of the volume is in the agent's mount namespace, which the
//! executor of a job never copies, and a start that has to copy the namespace of PID 1 grows with
//! the number of mounts there (plan Appendix C).
use crate::credentials::{Access, Credential, Scope};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::Semaphore,
    time::Instant,
};

/// The slice of all backup jobs (`infra/node-image`): CPU and IO weight 20, `MemoryMax=512M`. It has
/// no dash, because systemd nests `pgcf-backup.slice` inside `pgcf.slice`, under the databases'
/// memory ceiling; a name the image has no unit for gets a slice without these limits.
pub const BACKUP_SLICE: &str = "pgcfbackup.slice";
/// What every job's unit name starts with: `pgcf-job-<kind>-<database>-<sequence>`. Its lines in
/// the journal carry the job's whole command line, and the boot report leaves them out by it.
pub const UNIT_PREFIX: &str = "pgcf-job-";
/// Barman's server name for every database; the archive prefix already makes it unique.
pub const SERVER_NAME: &str = "database";
/// What the agent hides from a job: every other database's volume and the agent's own state. The
/// job's own volume is mounted again inside what is left (`MOUNT_OPTIONS`).
pub const STATE_DIRECTORY: &str = "/var/lib/pgcf";
/// The mount options of every mount of a volume, the unit's and a job's alike
/// (`pgcf-pg@.service`; `storage::host` mounts with the same attributes): a database's user can
/// leave anything in its volume. Never `ro`: a second mount of a filesystem that is mounted
/// read-write fails with it (status 226/NAMESPACE), so a read-only job uses `ReadOnlyPaths=`.
pub const MOUNT_OPTIONS: &str = "nosuid,nodev,noexec,noatime";
pub const AGENT_RUN_DIRECTORY: &str = "/run/pgcf/agent";
/// Barman's temporary files go to a tmpfs of the job's own (`Kind::scratch_mib`).
pub const TEMPORARY_DIRECTORY: &str = "/var/tmp";
/// The scratch space of a job. It counts towards the job's memory limit.
pub const SCRATCH_MIB: u64 = 16;
/// `barman-cloud-backup` writes every part of the upload to a file before it sends it, and holds
/// several at once. With 5.4 MB parts (`BACKUP_ARCHIVE_SIZE`) a 147 MB database over a slow store
/// peaked at 25.6 MiB on 2026-12-22. With 16 MiB every backup above 16 MiB compressed failed with
/// `No space left on device`.
pub const BASE_BACKUP_SCRATCH_MIB: u64 = 64;
/// `--max-archive-size`: barman derives the size of an upload part from it. The default of 100 GB
/// makes parts of 21.5 MB, 25 GB makes parts of 5.4 MB. A larger cluster becomes several tars.
pub const BACKUP_ARCHIVE_SIZE: &str = "25GB";
/// The role of a base backup (plan 7.6) and the database it connects to. barman 3.20 refuses the
/// backup unless the role has `pg_checkpoint`, `pg_monitor` and `EXECUTE` on `pg_backup_start`,
/// `pg_backup_stop`, `pg_switch_wal` and `pg_create_restore_point` (the lab's `roles.sql`); the
/// last two are not in the role list of plan 7.6.
pub const BACKUP_ROLE: &str = "pgcf_backup";
pub const BACKUP_DATABASE: &str = "postgres";

// The limits below are plan defaults from the Stage 1 lab on EU1 (plan 7.5, 4.5). The node policy
// of the desired page sets them in operation (`Limits::from_policy`); all of them sit here.

/// Uploads and fetches of WAL that run at once. Plan 4.5 gives the backup jobs 512 MiB: two WAL
/// calls and one base backup or restore.
pub const WAL_JOBS: usize = 2;
/// Base backups, restores and backup listings that run at once.
pub const BIG_JOBS: usize = 1;
/// Lab, one `barman-cloud-wal-archive` call: 0.45-1.04 CPU-s and about 75 MiB cgroup peak (110
/// calls: RSS 61-73 MiB, cgroup peak 46-76 MiB). 128 MiB leaves the margin of a Python/boto3
/// process; page cache beyond it is reclaimed by the kernel.
pub const WAL_UPLOAD_MEMORY_MIB: u64 = 128;
/// Lab, `barman-cloud-wal-restore -p 4`: RSS 59-65 MiB, cgroup peak 45-118 MiB (98 calls).
pub const WAL_FETCH_MEMORY_MIB: u64 = 128;
/// Lab, `barman-cloud-backup -J 2` and `barman-cloud-restore`: about 72 MiB RSS (63 MiB for the
/// restore). The cgroup peak of a 557 MB cluster grew to the limit of 400 MiB through page cache
/// and the job still succeeded, so the limit is not the working set. 128 + 128 + 256 fills the
/// slice's 512 MiB exactly.
pub const BASE_BACKUP_MEMORY_MIB: u64 = 256;
/// Parallel workers of a base backup (`-J`); the lab used 2 for every measurement above.
pub const BACKUP_WORKERS: u32 = 2;
/// WAL files `barman-cloud-wal-restore` fetches ahead into the operation's spool (`-p`, plan 7.8).
pub const WAL_PREFETCH: u32 = 4;
/// The free segments of a volume below which nothing is fetched ahead. The spool is on the volume
/// of the database that recovers: near its end the space is for the data and the WAL that replay
/// still holds.
const WAL_PREFETCH_ROOM: u64 = 12;
/// The `-p` of a fetch into a volume with `available_bytes`.
pub fn wal_prefetch(available_bytes: u64, segment_bytes: u64) -> u32 {
    if available_bytes >= WAL_PREFETCH_ROOM * segment_bytes {
        WAL_PREFETCH
    } else {
        0
    }
}
/// A base backup, restore or listing may run this long. The lab moved 557 MB in 65 s (about
/// 8.5 MB/s); this bound is that rate over 180 GB. Stage 5 measures a large database.
pub const BIG_JOB_BOUND: Duration = Duration::from_secs(6 * 3600);
/// How long a job that outlived its `RuntimeMaxSec` may take to be reported before the agent
/// kills its `systemd-run` client.
const KILL_GRACE: Duration = Duration::from_secs(10);
/// How long `systemctl` may take to list the units of earlier jobs or to stop one: a unit gets
/// `TimeoutStopSec` (5 s) before it is killed.
const SYSTEMCTL_BOUND: Duration = Duration::from_secs(30);
/// The status of a `systemctl stop` whose unit is not loaded (systemd 257 on Debian 13).
const NOT_LOADED: i32 = 5;
/// What the agent keeps of a job's output.
const STDOUT_LIMIT: usize = 4 << 20;
const STDERR_TAIL: usize = 4 << 10;

/// The kinds of job and their limits, as the node policy sets them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    pub wal_jobs: usize,
    pub big_jobs: usize,
    pub wal_upload_mib: u64,
    pub wal_fetch_mib: u64,
    pub base_backup_mib: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            wal_jobs: WAL_JOBS,
            big_jobs: BIG_JOBS,
            wal_upload_mib: WAL_UPLOAD_MEMORY_MIB,
            wal_fetch_mib: WAL_FETCH_MEMORY_MIB,
            base_backup_mib: BASE_BACKUP_MEMORY_MIB,
        }
    }
}
impl Limits {
    /// The limits of `NodePolicy.backup` in the node contract.
    pub fn from_policy(backup: &Value) -> Option<Self> {
        let positive = |value: &Value| value.as_u64().filter(|value| *value > 0);
        let memory = &backup["memory_mib"];
        Some(Self {
            wal_jobs: usize::try_from(positive(&backup["wal_uploads"])?).ok()?,
            big_jobs: usize::try_from(positive(&backup["base_backups"])?).ok()?,
            wal_upload_mib: positive(&memory["wal_upload"])?,
            wal_fetch_mib: positive(&memory["wal_fetch"])?,
            base_backup_mib: positive(&memory["base_backup"])?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    WalArchive,
    WalFetch,
    BaseBackup,
    Restore,
    BackupList,
}
impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::WalArchive => "wal-archive",
            Self::WalFetch => "wal-fetch",
            Self::BaseBackup => "backup",
            Self::Restore => "restore",
            Self::BackupList => "backup-list",
        }
    }
    fn wal(self) -> bool {
        matches!(self, Self::WalArchive | Self::WalFetch)
    }
    fn scratch_mib(self) -> u64 {
        match self {
            Kind::BaseBackup => BASE_BACKUP_SCRATCH_MIB,
            _ => SCRATCH_MIB,
        }
    }
    pub fn memory_mib(self, limits: &Limits) -> u64 {
        match self {
            Self::WalArchive => limits.wal_upload_mib,
            Self::WalFetch => limits.wal_fetch_mib,
            Self::BaseBackup | Self::Restore | Self::BackupList => limits.base_backup_mib,
        }
    }
}

/// The database a job serves: its Linux user (and group of the same name), its volume, the device
/// the job mounts it from and the directory of its PostgreSQL socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Database {
    pub id: String,
    pub user: String,
    pub volume: PathBuf,
    /// The device of the storage generation the job reads or writes, named by the generation and
    /// not through the database's link: a restore writes the generation it builds, which no
    /// link needs to name, and a link exists only for a volume the agent has attached.
    pub device: PathBuf,
    pub socket_directory: PathBuf,
}
impl Database {
    pub fn data_directory(&self) -> PathBuf {
        self.volume.join("data")
    }
}

/// One archive path in R2 and the credential scope that reaches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Store {
    /// `s3://<bucket>/<region>/<database>/g<generation>-<operation>`.
    pub destination: String,
    pub endpoint_url: String,
    pub scope: Scope,
}
impl Store {
    pub fn new(archive_path: &str, endpoint_url: &str, access: Access) -> Option<Self> {
        Some(Self {
            scope: Scope::for_archive(archive_path, access)?,
            destination: archive_path.into(),
            endpoint_url: endpoint_url.into(),
        })
    }
}

/// A barman-cloud command line and how long it may run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub kind: Kind,
    pub program: &'static str,
    pub arguments: Vec<String>,
    pub timeout: Duration,
    /// Whether the job writes into its database's volume (a restore, a fetch).
    pub writable: bool,
}
fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
impl Job {
    /// Uploads `pg_wal/<name>` of the database, gzip-compressed; barman answers 0 once R2 holds
    /// the object.
    pub fn wal_archive(store: &Store, db: &Database, name: &str, timeout: Duration) -> Self {
        Self {
            kind: Kind::WalArchive,
            program: "barman-cloud-wal-archive",
            arguments: [
                "--gzip",
                "--endpoint-url",
                &store.endpoint_url,
                &store.destination,
                SERVER_NAME,
                &text(&db.data_directory().join("pg_wal").join(name)),
            ]
            .map(String::from)
            .into(),
            timeout,
            writable: false,
        }
    }
    /// Fetches `name` to `destination`, with the next `prefetch` files fetched ahead into
    /// `spool`, a directory of this operation alone.
    pub fn wal_fetch(
        store: &Store,
        spool: &Path,
        name: &str,
        destination: &Path,
        prefetch: u32,
        timeout: Duration,
    ) -> Self {
        Self {
            kind: Kind::WalFetch,
            program: "barman-cloud-wal-restore",
            arguments: [
                "-p",
                &prefetch.to_string(),
                "--spool-dir",
                &text(spool),
                "--endpoint-url",
                &store.endpoint_url,
                &store.destination,
                SERVER_NAME,
                name,
                &text(destination),
            ]
            .map(String::from)
            .into(),
            timeout,
            writable: true,
        }
    }
    /// A gzip base backup over the database's socket as the backup role (plan 7.6).
    pub fn base_backup(store: &Store, db: &Database) -> Self {
        Self {
            kind: Kind::BaseBackup,
            program: "barman-cloud-backup",
            arguments: [
                "--gzip",
                "--immediate-checkpoint",
                "-J",
                &BACKUP_WORKERS.to_string(),
                "--max-archive-size",
                BACKUP_ARCHIVE_SIZE,
                "--host",
                &text(&db.socket_directory),
                "-U",
                BACKUP_ROLE,
                "-d",
                BACKUP_DATABASE,
                "--endpoint-url",
                &store.endpoint_url,
                &store.destination,
                SERVER_NAME,
            ]
            .map(String::from)
            .into(),
            timeout: BIG_JOB_BOUND,
            writable: false,
        }
    }
    /// Restores `backup_id` into the empty `destination`.
    pub fn restore(store: &Store, backup_id: &str, destination: &Path) -> Self {
        Self {
            kind: Kind::Restore,
            program: "barman-cloud-restore",
            arguments: [
                "--endpoint-url",
                &store.endpoint_url,
                &store.destination,
                SERVER_NAME,
                backup_id,
                &text(destination),
            ]
            .map(String::from)
            .into(),
            timeout: BIG_JOB_BOUND,
            writable: true,
        }
    }
    /// Lists the backups of the archive as JSON.
    pub fn backup_list(store: &Store) -> Self {
        Self {
            kind: Kind::BackupList,
            program: "barman-cloud-backup-list",
            arguments: [
                "--format",
                "json",
                "--endpoint-url",
                &store.endpoint_url,
                &store.destination,
                SERVER_NAME,
            ]
            .map(String::from)
            .into(),
            timeout: BIG_JOB_BOUND,
            writable: false,
        }
    }
}

/// The `systemd-run` arguments (without the program) of `job` as the unit `unit`.
pub fn systemd_run_arguments(
    unit: &str,
    db: &Database,
    job: &Job,
    memory_mib: u64,
    environment_file: &Path,
    barman: &Path,
) -> Vec<String> {
    let volume = text(&db.volume);
    let device = text(&db.device);
    let property = |value: String| ["-p".to_string(), value];
    let mut arguments: Vec<String> = [
        "--wait",
        "--pipe",
        "--collect",
        &format!("--unit={unit}"),
        &format!("--uid={}", db.user),
        &format!("--gid={}", db.user),
        &format!("--slice={BACKUP_SLICE}"),
    ]
    .map(String::from)
    .into();
    // The unit ends itself at the bound, so that no job outlives the answer the agent gave.
    let seconds = job.timeout.as_secs() + u64::from(job.timeout.subsec_nanos() > 0);
    let mut properties = vec![
        format!("MemoryMax={memory_mib}M"),
        "MemorySwapMax=0".into(),
        format!("RuntimeMaxSec={seconds}"),
        "TimeoutStopSec=5".into(),
        format!("EnvironmentFile={}", text(environment_file)),
        "ProtectSystem=strict".into(),
        "ProtectHome=yes".into(),
        "ProtectProc=invisible".into(),
        "ProcSubset=pid".into(),
        "PrivateIPC=yes".into(),
        "PrivateDevices=yes".into(),
        "ProtectKernelTunables=yes".into(),
        "ProtectKernelModules=yes".into(),
        "ProtectKernelLogs=yes".into(),
        "ProtectControlGroups=yes".into(),
        "ProtectClock=yes".into(),
        "ProtectHostname=yes".into(),
        "RestrictNamespaces=yes".into(),
        "RestrictRealtime=yes".into(),
        "RestrictSUIDSGID=yes".into(),
        "LockPersonality=yes".into(),
        "CapabilityBoundingSet=".into(),
        "SystemCallFilter=@system-service".into(),
        "NoNewPrivileges=yes".into(),
        "UMask=0077".into(),
        "IPAddressDeny=localhost".into(),
        // R2 over IPv4 alone, as every connection of the node (`link::request::Transport`).
        "RestrictAddressFamilies=AF_UNIX AF_INET".into(),
        // Bounded private tmpfs scratch space so a job cannot fill the node's root filesystem.
        "TemporaryFileSystem=/tmp:size=16M,nr_inodes=1024,mode=1777,noexec,nosuid,nodev".into(),
        format!(
            "TemporaryFileSystem={TEMPORARY_DIRECTORY}:size={}M,nr_inodes=1024,mode=1777,noexec,nosuid,nodev",
            job.kind.scratch_mib()
        ),
        // Every other database and the agent's state vanish; the job mounts its own volume.
        format!("TemporaryFileSystem={STATE_DIRECTORY}:ro"),
        format!("InaccessiblePaths=-{AGENT_RUN_DIRECTORY}"),
        "InaccessiblePaths=-/run/lock -/dev/mqueue -/dev/pts -/var/log/journal -/run/log/journal"
            .into(),
    ];
    if job.kind == Kind::Restore {
        // Reclaim dirty restore output before the hard limit can kill the extractor.
        properties.push(format!("MemoryHigh={}M", memory_mib.saturating_mul(9) / 10));
    }
    properties.push(format!(
        "MountImages={device}:{volume}:root:{MOUNT_OPTIONS}"
    ));
    if !job.writable {
        properties.push(format!("ReadOnlyPaths={volume}"));
    }
    arguments.extend(properties.into_iter().flat_map(property));
    arguments.push("--".into());
    arguments.push(text(&barman.join(job.program)));
    arguments.extend(job.arguments.iter().cloned());
    arguments
}
/// The environment file of a job: the credential and the temporary directory.
pub fn environment_file(credential: &Credential) -> String {
    credential
        .environment()
        .iter()
        .map(|(name, value)| format!("{name}={value}\n"))
        .chain([format!("TMPDIR={TEMPORARY_DIRECTORY}\n")])
        .collect()
}

/// How a job ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The command's own exit status (`systemd-run --wait` passes it on).
    Code(i32),
    /// The job outlived its bound.
    TimedOut,
    /// The client was killed from outside.
    Signal,
    /// The agent could not start it.
    Unstartable,
}
impl Exit {
    /// The end of a job as a token, which is what an event may carry off the node: barman names
    /// the network (`code_2`) and everything else, a full volume among it, (`code_4`) apart.
    pub fn token(self) -> String {
        match self {
            Self::Code(code) => format!("code_{code}"),
            Self::TimedOut => "timed_out".into(),
            Self::Signal => "signal".into(),
            Self::Unstartable => "unstartable".into(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct Outcome {
    pub exit: Exit,
    pub stdout: String,
    /// The last of what the command wrote to stderr.
    pub stderr: String,
    pub elapsed: Duration,
}
impl Outcome {
    pub fn succeeded(&self) -> bool {
        self.exit == Exit::Code(0)
    }
}

/// Starts the units of the jobs.
pub struct Runner {
    systemd_run: PathBuf,
    barman: PathBuf,
    scratch: PathBuf,
    grace: Duration,
    sequence: AtomicU64,
}
impl Runner {
    /// `systemd_run` is the program, `barman` the directory of the barman-cloud commands and
    /// `scratch` a directory only the agent reads, where each job's environment file lives while
    /// it runs.
    pub fn new(
        systemd_run: impl Into<PathBuf>,
        barman: impl Into<PathBuf>,
        scratch: impl Into<PathBuf>,
    ) -> Self {
        let start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        Self {
            systemd_run: systemd_run.into(),
            barman: barman.into(),
            scratch: scratch.into(),
            grace: KILL_GRACE,
            // Unit names stay unique across agent restarts.
            sequence: AtomicU64::new(start),
        }
    }
    /// How long after a job's bound the agent kills its client.
    pub fn with_grace(self, grace: Duration) -> Self {
        Self { grace, ..self }
    }
    /// Stops the units of the jobs of `kind` that earlier runs of the agent started for `database`
    /// and that still run: a job is a unit of its own and outlives the agent that started it, and
    /// the agent that began again what the job was doing must not share the files with it.
    pub async fn stop_earlier(&self, database: &str, kind: Kind) -> Result<(), Unstopped> {
        let prefix = format!("{UNIT_PREFIX}{}-{database}-", kind.label());
        let systemctl = self.systemd_run.with_file_name("systemctl");
        let listed = systemctl_output(
            &systemctl,
            &[
                "list-units",
                "--all",
                "--plain",
                "--no-legend",
                "--no-pager",
                &format!("{prefix}*.service"),
            ],
        )
        .await?;
        // The first word of a line is the unit. Only a name of the shape a job's unit has is
        // stopped: `<prefix><sequence>.service`.
        for unit in listed
            .lines()
            .filter_map(|line| line.split_whitespace().next())
        {
            let sequence = unit
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".service"));
            if !sequence.is_some_and(|sequence| {
                !sequence.is_empty() && sequence.bytes().all(|b| b.is_ascii_digit())
            }) {
                continue;
            }
            systemctl_output(&systemctl, &["stop", unit]).await?;
        }
        // Cancellation can drop run() before its environment-file cleanup. Only directories of
        // this exact database and kind are ours, and their services have now stopped.
        let directories = match std::fs::read_dir(&self.scratch) {
            Ok(directories) => Some(directories),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(Unstopped),
        };
        for directory in directories.into_iter().flatten() {
            let directory = directory.map_err(|_| Unstopped)?;
            let name = directory.file_name();
            let Some(sequence) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
                continue;
            };
            if sequence.is_empty() || !sequence.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            if !directory.file_type().map_err(|_| Unstopped)?.is_dir() {
                return Err(Unstopped);
            }
            match std::fs::remove_dir_all(directory.path()) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(Unstopped);
                }
                _ => {}
            }
        }
        Ok(())
    }
    /// Readback for a never-delivered cancellation: do not stop an unowned process merely
    /// because its deterministic name resembles this operation's scratch runtime.
    pub async fn absent(&self, database: &str) -> Result<bool, Unstopped> {
        if !pgcf_native_protocol::valid_pattern("database", database) {
            return Err(Unstopped);
        }
        let systemctl = self.systemd_run.with_file_name("systemctl");
        for kind in [
            Kind::BackupList,
            Kind::Restore,
            Kind::WalFetch,
            Kind::WalArchive,
            Kind::BaseBackup,
        ] {
            let prefix = format!("{UNIT_PREFIX}{}-{database}-", kind.label());
            let listed = systemctl_output(
                &systemctl,
                &[
                    "list-units",
                    "--all",
                    "--plain",
                    "--no-legend",
                    "--no-pager",
                    &format!("{prefix}*.service"),
                ],
            )
            .await?;
            if listed
                .lines()
                .filter_map(|line| line.split_whitespace().next())
                .any(|unit| {
                    unit.strip_prefix(&prefix)
                        .and_then(|rest| rest.strip_suffix(".service"))
                        .is_some_and(|sequence| {
                            !sequence.is_empty()
                                && sequence.bytes().all(|byte| byte.is_ascii_digit())
                        })
                })
            {
                return Ok(false);
            }
            let directories = match std::fs::read_dir(&self.scratch) {
                Ok(directories) => Some(directories),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return Err(Unstopped),
            };
            for directory in directories.into_iter().flatten() {
                let directory = directory.map_err(|_| Unstopped)?;
                if directory
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix(&prefix))
                    .is_some_and(|sequence| {
                        !sequence.is_empty() && sequence.bytes().all(|byte| byte.is_ascii_digit())
                    })
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Runs `job` as the database with `credential`, and returns when the unit has ended.
    pub async fn run(
        &self,
        db: &Database,
        job: &Job,
        memory_mib: u64,
        credential: &Credential,
    ) -> Outcome {
        let started = std::time::Instant::now();
        let unit = format!(
            "{UNIT_PREFIX}{}-{}-{}",
            job.kind.label(),
            db.id,
            self.sequence.fetch_add(1, Ordering::Relaxed)
        );
        let directory = self.scratch.join(&unit);
        let environment = directory.join("environment");
        let (exit, stdout, stderr) =
            match write_private(&directory, &environment, &environment_file(credential)) {
                Ok(()) => {
                    let arguments = systemd_run_arguments(
                        &unit,
                        db,
                        job,
                        memory_mib,
                        &environment,
                        &self.barman,
                    );
                    self.start(arguments, job.timeout).await
                }
                Err(error) => (Exit::Unstartable, String::new(), error.to_string()),
            };
        let _ = std::fs::remove_dir_all(&directory);
        Outcome {
            exit,
            stdout,
            stderr,
            elapsed: started.elapsed(),
        }
    }
    async fn start(&self, arguments: Vec<String>, timeout: Duration) -> (Exit, String, String) {
        let mut child = match tokio::process::Command::new(&self.systemd_run)
            .args(arguments)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => return (Exit::Unstartable, String::new(), error.to_string()),
        };
        let stdout = tokio::spawn(capture(
            child.stdout.take().expect("piped"),
            STDOUT_LIMIT,
            false,
        ));
        let stderr = tokio::spawn(capture(
            child.stderr.take().expect("piped"),
            STDERR_TAIL,
            true,
        ));
        // The unit ends itself at its bound (`RuntimeMaxSec`) and the client reports it; a client
        // that does not is killed, with the unit it left to that timer.
        let waited = match tokio::time::timeout(timeout + self.grace, child.wait()).await {
            Ok(waited) => waited,
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                stdout.abort();
                stderr.abort();
                return (Exit::TimedOut, String::new(), String::new());
            }
        };
        let text = |bytes: Result<Vec<u8>, tokio::task::JoinError>| {
            String::from_utf8_lossy(&bytes.unwrap_or_default()).into_owned()
        };
        // A command that left a process holding its pipes does not hold the agent too.
        let end = Duration::from_secs(2);
        let stdout = text(
            tokio::time::timeout(end, stdout)
                .await
                .unwrap_or(Ok(Vec::new())),
        );
        let stderr = text(
            tokio::time::timeout(end, stderr)
                .await
                .unwrap_or(Ok(Vec::new())),
        );
        let (stderr, result) = unit_report(&stderr);
        let exit = match waited {
            // The client's status is the command's, except that a unit the bound ended is
            // status 1 like a command that failed with 1.
            Ok(status) => match status.code() {
                Some(code) if code != 0 && result == Some(TIMEOUT_RESULT) => Exit::TimedOut,
                Some(code) => Exit::Code(code),
                None => Exit::Signal,
            },
            Err(_) => Exit::Unstartable,
        };
        (exit, stdout, stderr.to_string())
    }
}

/// What `systemctl` printed for `arguments`; `Unstopped` when it did not run, failed or took
/// longer than `SYSTEMCTL_BOUND`.
async fn systemctl_output(systemctl: &Path, arguments: &[&str]) -> Result<String, Unstopped> {
    let output = tokio::time::timeout(
        SYSTEMCTL_BOUND,
        tokio::process::Command::new(systemctl)
            .args(arguments)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| Unstopped)?
    .map_err(|_| Unstopped)?;
    // A job that ended by itself after it was listed has no unit any more (`--collect`).
    let gone = arguments.first() == Some(&"stop") && output.status.code() == Some(NOT_LOADED);
    if !output.status.success() && !gone {
        return Err(Unstopped);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The units of earlier jobs could not be listed or stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unstopped;

/// What `systemd-run --wait` reports on stderr unless it is `--quiet`: a line `Running as unit:`
/// first and, after the command's own output, `Finished with result: <result>` and the unit's
/// accounting (systemd 257 on Debian 13). The result is `success`, `exit-code`, `signal`,
/// `oom-kill` or, for a unit `RuntimeMaxSec` ended, `timeout`.
const REPORT_RESULT: &str = "Finished with result: ";
const TIMEOUT_RESULT: &str = "timeout";
/// The command's stderr without the report, and the result the report names. The report is the
/// last thing on stderr, so the last such line is systemd's and not the command's.
fn unit_report(stderr: &str) -> (&str, Option<&str>) {
    let stderr = match stderr.strip_prefix("Running as unit: ") {
        Some(rest) => rest.split_once('\n').map_or("", |(_, rest)| rest),
        None => stderr,
    };
    let at = stderr
        .rfind(REPORT_RESULT)
        .filter(|at| *at == 0 || stderr.as_bytes()[*at - 1] == b'\n');
    match at {
        Some(at) => (
            &stderr[..at],
            stderr[at + REPORT_RESULT.len()..]
                .lines()
                .next()
                .map(str::trim),
        ),
        None => (stderr, None),
    }
}

/// A private directory with one file in it: the directory 0700, the file 0600.
fn write_private(directory: &Path, file: &Path, content: &str) -> std::io::Result<()> {
    use std::{
        io::Write,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    };
    if let Some(parent) = directory.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(directory)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)?
        .write_all(content.as_bytes())
}
/// Removes what an earlier run of the agent left in `directory`: a job's directory outlives the
/// agent only when the agent died during the job, and a job unit that has started has read its
/// environment file already. Called at start, before any job runs.
pub fn remove_leftovers(directory: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}
/// Reads a pipe to its end and keeps its first or last `limit` bytes.
async fn capture(mut reader: impl AsyncRead + Unpin, limit: usize, tail: bool) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 8192];
    while let Ok(read @ 1..) = reader.read(&mut chunk).await {
        if tail {
            kept.extend_from_slice(&chunk[..read]);
            if kept.len() > limit {
                kept.drain(..kept.len() - limit);
            }
        } else if kept.len() < limit {
            kept.extend_from_slice(&chunk[..read.min(limit - kept.len())]);
        }
    }
    kept
}

/// No slot for the job before its deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Busy;

/// The jobs of a node, within the limits of its policy.
pub struct Jobs {
    runner: Runner,
    limits: Limits,
    wal: Semaphore,
    big: Semaphore,
}
impl Jobs {
    pub fn new(runner: Runner, limits: Limits) -> Self {
        Self {
            wal: Semaphore::new(limits.wal_jobs),
            big: Semaphore::new(limits.big_jobs),
            runner,
            limits,
        }
    }
    /// Stops the jobs of `kind` of `database` that an earlier agent started and that still run.
    pub async fn stop_earlier(&self, database: &str, kind: Kind) -> Result<(), Unstopped> {
        self.runner.stop_earlier(database, kind).await
    }
    /// Rust snapshot transfers share the same background big-job budget as Barman.
    pub async fn snapshot_slot(&self) -> Result<tokio::sync::SemaphorePermit<'_>, Busy> {
        self.big.acquire().await.map_err(|_| Busy)
    }

    /// Confirms that no transient job of this runtime remains, without mutating an unowned job.
    pub async fn absent(&self, database: &str) -> Result<bool, Unstopped> {
        self.runner.absent(database).await
    }
    /// Waits for a slot of the job's kind, then runs it. Both the wait and the run end at
    /// `deadline`, when there is one.
    pub async fn run(
        &self,
        db: &Database,
        job: &Job,
        credential: &Credential,
        deadline: Option<Instant>,
    ) -> Result<Outcome, Busy> {
        let slots = if job.kind.wal() { &self.wal } else { &self.big };
        let permit = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, slots.acquire())
                .await
                .map_err(|_| Busy)?,
            None => slots.acquire().await,
        }
        .map_err(|_| Busy)?;
        let mut job = job.clone();
        if let Some(deadline) = deadline {
            let left = deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .ok_or(Busy)?;
            job.timeout = job.timeout.min(left);
        }
        let memory = job.kind.memory_mib(&self.limits);
        let outcome = self.runner.run(db, &job, memory, credential).await;
        drop(permit);
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{archive::protocol::AGENT_BOUND, credentials::Credential};

    fn database() -> Database {
        Database {
            id: "abcdefghijklmnopqrst".into(),
            user: "pgcf-abcdefghijklmnopqrst".into(),
            volume: "/var/lib/pgcf/db/abcdefghijklmnopqrst".into(),
            device: "/dev/mapper/pgcf-db_abcdefghijklmnopqrst_g1".into(),
            socket_directory: "/run/pgcf/abcdefghijklmnopqrst".into(),
        }
    }
    fn store(operation: char) -> Store {
        Store::new(
            &format!(
                "s3://pgcf-eu/eu-dev/abcdefghijklmnopqrst/g1-op_{}",
                operation.to_string().repeat(20)
            ),
            "https://account.r2.cloudflarestorage.com",
            Access::ReadWrite,
        )
        .unwrap()
    }
    fn args(job: &Job) -> Vec<&str> {
        job.arguments.iter().map(String::as_str).collect()
    }
    const DEST: &str = "s3://pgcf-eu/eu-dev/abcdefghijklmnopqrst/g1-op_aaaaaaaaaaaaaaaaaaaa";
    const ENDPOINT: &str = "https://account.r2.cloudflarestorage.com";
    /// The memory the busiest mix of jobs holds at once: the WAL calls of the larger kind and the
    /// big jobs (plan 4.5).
    fn busiest_mib(limits: &Limits) -> u64 {
        limits.wal_jobs as u64 * limits.wal_upload_mib.max(limits.wal_fetch_mib)
            + limits.big_jobs as u64 * limits.base_backup_mib
    }

    #[test]
    fn the_limits_fill_the_backup_budget_of_the_plan_and_no_more() {
        let limits = Limits::default();
        assert_eq!((limits.wal_jobs, limits.big_jobs), (2, 1));
        // Plan 4.5: two WAL calls and one base backup or restore in 512 MiB.
        assert_eq!(busiest_mib(&limits), 512);
        assert_eq!(Kind::WalArchive.memory_mib(&limits), 128);
        assert_eq!(Kind::WalFetch.memory_mib(&limits), 128);
        for kind in [Kind::BaseBackup, Kind::Restore, Kind::BackupList] {
            assert_eq!(kind.memory_mib(&limits), 256);
        }
    }

    #[test]
    fn the_node_policy_sets_the_limits() {
        let policy = serde_json::json!({
            "wal_uploads": 3, "base_backups": 2,
            "memory_mib": {"wal_upload": 96, "wal_fetch": 160, "base_backup": 300}
        });
        assert_eq!(
            Limits::from_policy(&policy),
            Some(Limits {
                wal_jobs: 3,
                big_jobs: 2,
                wal_upload_mib: 96,
                wal_fetch_mib: 160,
                base_backup_mib: 300
            })
        );
        for broken in [
            serde_json::json!({}),
            serde_json::json!({"wal_uploads": 0, "base_backups": 1, "memory_mib": {"wal_upload": 1, "wal_fetch": 1, "base_backup": 1}}),
            serde_json::json!({"wal_uploads": 1, "base_backups": 1, "memory_mib": {"wal_upload": 96}}),
        ] {
            assert_eq!(Limits::from_policy(&broken), None);
        }
    }

    #[test]
    fn the_backup_policy_of_the_contracts_example_page_is_the_default_limits() {
        // In operation the agent takes its limits from the node policy, so a policy that fills more
        // than the backup slice holds (`busiest_mib`) overflows its `MemoryMax`.
        let vectors: Value = serde_json::from_str(include_str!(
            "../../../../packages/contracts/native/node-vectors.generated.json"
        ))
        .unwrap();
        let page = vectors["schemas"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| {
                v["schema"] == "NodeDesiredPage" && v["name"] == "full-page" && v["valid"] == true
            })
            .expect("the valid full desired page");
        let limits = Limits::from_policy(&page["value"]["policy"]["backup"]).unwrap();
        assert_eq!(limits, Limits::default());
        assert_eq!(busiest_mib(&limits), 512);
    }

    #[test]
    fn a_fetch_takes_files_ahead_only_while_the_volume_has_room() {
        let segment = 16 * 1024 * 1024;
        assert_eq!(wal_prefetch(12 * segment, segment), WAL_PREFETCH);
        assert_eq!(wal_prefetch(12 * segment - 1, segment), 0);
    }

    #[test]
    fn the_barman_commands_are_the_ones_the_lab_ran() {
        let db = database();
        let store = store('a');
        let wal = Job::wal_archive(&store, &db, "000000010000000000000003", AGENT_BOUND);
        assert_eq!(wal.program, "barman-cloud-wal-archive");
        assert_eq!(
            args(&wal),
            [
                "--gzip",
                "--endpoint-url",
                ENDPOINT,
                DEST,
                "database",
                "/var/lib/pgcf/db/abcdefghijklmnopqrst/data/pg_wal/000000010000000000000003"
            ]
        );
        assert!(!wal.writable);
        let fetch = Job::wal_fetch(
            &store,
            Path::new("/var/lib/pgcf/db/abcdefghijklmnopqrst/spool-op_bbbbbbbbbbbbbbbbbbbb"),
            "00000002.history",
            Path::new("/var/lib/pgcf/db/abcdefghijklmnopqrst/data/pg_wal/RECOVERYHISTORY"),
            WAL_PREFETCH,
            AGENT_BOUND,
        );
        assert_eq!(fetch.program, "barman-cloud-wal-restore");
        assert_eq!(
            args(&fetch),
            [
                "-p",
                "4",
                "--spool-dir",
                "/var/lib/pgcf/db/abcdefghijklmnopqrst/spool-op_bbbbbbbbbbbbbbbbbbbb",
                "--endpoint-url",
                ENDPOINT,
                DEST,
                "database",
                "00000002.history",
                "/var/lib/pgcf/db/abcdefghijklmnopqrst/data/pg_wal/RECOVERYHISTORY"
            ]
        );
        assert!(fetch.writable);
        let backup = Job::base_backup(&store, &db);
        assert_eq!(backup.program, "barman-cloud-backup");
        assert_eq!(
            args(&backup),
            [
                "--gzip",
                "--immediate-checkpoint",
                "-J",
                "2",
                "--max-archive-size",
                "25GB",
                "--host",
                "/run/pgcf/abcdefghijklmnopqrst",
                "-U",
                "pgcf_backup",
                "-d",
                "postgres",
                "--endpoint-url",
                ENDPOINT,
                DEST,
                "database"
            ]
        );
        assert!(!backup.writable);
        let restore = Job::restore(
            &store,
            "20261017T225342",
            Path::new("/var/lib/pgcf/db/abcdefghijklmnopqrst/data"),
        );
        assert_eq!(restore.program, "barman-cloud-restore");
        assert_eq!(
            args(&restore),
            [
                "--endpoint-url",
                ENDPOINT,
                DEST,
                "database",
                "20261017T225342",
                "/var/lib/pgcf/db/abcdefghijklmnopqrst/data"
            ]
        );
        assert!(restore.writable);
        let list = Job::backup_list(&store);
        assert_eq!(list.program, "barman-cloud-backup-list");
        assert_eq!(
            args(&list),
            [
                "--format",
                "json",
                "--endpoint-url",
                ENDPOINT,
                DEST,
                "database"
            ]
        );
        // The agent never deletes in R2: no job is a delete command.
        for job in [&wal, &fetch, &backup, &restore, &list] {
            assert!(!job.program.contains("delete") && !job.program.contains("keep"));
        }
        // The long jobs have a bound of their own; the WAL jobs the protocol's.
        assert_eq!(wal.timeout, AGENT_BOUND);
        assert_eq!(backup.timeout, BIG_JOB_BOUND);
        assert_eq!(restore.timeout, BIG_JOB_BOUND);
        assert_eq!(list.timeout, BIG_JOB_BOUND);
    }

    #[test]
    fn a_job_runs_in_the_backup_slice_the_node_image_ships_with_the_limits_the_jobs_fill() {
        let db = database();
        let wal = Job::wal_archive(
            &store('a'),
            &db,
            "000000010000000000000003",
            Duration::from_secs(60),
        );
        let arguments = systemd_run_arguments(
            "unit",
            &db,
            &wal,
            128,
            Path::new("/e"),
            Path::new("/usr/bin"),
        );
        let slice = arguments
            .iter()
            .find_map(|argument| argument.strip_prefix("--slice="))
            .expect("a job names its slice");
        // The image's units are the source of the name. systemd starts a job in a slice it has no
        // unit file for in a slice it creates on the spot, without the image's limits.
        let units = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../infra/node-image/mkosi.extra/usr/lib/systemd/system");
        let mut shipped: Vec<String> = std::fs::read_dir(&units)
            .expect("the node image's units")
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.ends_with(".slice"))
            .collect();
        shipped.sort();
        assert!(
            shipped.iter().any(|name| name == slice),
            "a backup job is started in {slice}; the node image ships {shipped:?}"
        );
        // The slice holds the jobs to the budget they are sized for (plan 4.5), which is not the
        // databases' slice with its share of the RAM.
        let unit = std::fs::read_to_string(units.join(slice)).unwrap();
        let memory_max = unit
            .lines()
            .find_map(|line| line.strip_prefix("MemoryMax="))
            .expect("the backup slice limits memory");
        assert_eq!(
            memory_max,
            format!("{}M", busiest_mib(&Limits::default())),
            "{slice}"
        );
    }

    #[test]
    fn a_restore_sets_reclaim_pressure_below_its_unchanged_hard_limit() {
        let db = database();
        let restore = Job::restore(&store('a'), "20261017T225342", &db.data_directory());
        let arguments = systemd_run_arguments(
            "unit",
            &db,
            &restore,
            BASE_BACKUP_MEMORY_MIB,
            Path::new("/e"),
            Path::new("/usr/bin"),
        );
        assert!(arguments.contains(&"MemoryHigh=230M".to_string()));
        assert!(arguments.contains(&"MemoryMax=256M".to_string()));
        assert!(arguments.contains(&"MemorySwapMax=0".to_string()));
        assert_eq!(busiest_mib(&Limits::default()), 512);
    }

    /// Barman writes every part of an upload to the scratch directory before it sends it. Larger
    /// parts than the directory holds end the backup of any database above it.
    #[test]
    fn a_base_backup_has_scratch_space_for_the_parts_its_workers_hold() {
        let db = database();
        let scratch = |job: &Job| {
            systemd_run_arguments(
                "unit",
                &db,
                job,
                256,
                Path::new("/e"),
                Path::new("/usr/bin"),
            )
            .into_iter()
            .find(|argument| argument.starts_with("TemporaryFileSystem=/var/tmp:"))
            .unwrap()
        };
        assert_eq!(
            scratch(&Job::base_backup(&store('a'), &db)),
            "TemporaryFileSystem=/var/tmp:size=64M,nr_inodes=1024,mode=1777,noexec,nosuid,nodev"
        );
        // Every other job keeps the small one.
        assert_eq!(
            scratch(&Job::backup_list(&store('a'))),
            "TemporaryFileSystem=/var/tmp:size=16M,nr_inodes=1024,mode=1777,noexec,nosuid,nodev"
        );
    }

    #[test]
    fn a_unit_runs_as_the_database_in_the_backup_slice_and_sees_only_its_volume() {
        let db = database();
        let store = store('a');
        let wal = Job::wal_archive(
            &store,
            &db,
            "000000010000000000000003",
            Duration::from_secs(60),
        );
        let arguments = systemd_run_arguments(
            "pgcf-job-wal-archive-abcdefghijklmnopqrst-7",
            &db,
            &wal,
            128,
            Path::new("/run/pgcf/agent/jobs/7/environment"),
            Path::new("/usr/bin"),
        );
        let expected: Vec<String> = [
            "--wait",
            "--pipe",
            "--collect",
            "--unit=pgcf-job-wal-archive-abcdefghijklmnopqrst-7",
            "--uid=pgcf-abcdefghijklmnopqrst",
            "--gid=pgcf-abcdefghijklmnopqrst",
            &format!("--slice={BACKUP_SLICE}"),
            "-p",
            "MemoryMax=128M",
            "-p",
            "MemorySwapMax=0",
            "-p",
            "RuntimeMaxSec=60",
            "-p",
            "TimeoutStopSec=5",
            "-p",
            "EnvironmentFile=/run/pgcf/agent/jobs/7/environment",
            "-p",
            "ProtectSystem=strict",
            "-p",
            "ProtectHome=yes",
            "-p",
            "ProtectProc=invisible",
            "-p",
            "ProcSubset=pid",
            "-p",
            "PrivateIPC=yes",
            "-p",
            "PrivateDevices=yes",
            "-p",
            "ProtectKernelTunables=yes",
            "-p",
            "ProtectKernelModules=yes",
            "-p",
            "ProtectKernelLogs=yes",
            "-p",
            "ProtectControlGroups=yes",
            "-p",
            "ProtectClock=yes",
            "-p",
            "ProtectHostname=yes",
            "-p",
            "RestrictNamespaces=yes",
            "-p",
            "RestrictRealtime=yes",
            "-p",
            "RestrictSUIDSGID=yes",
            "-p",
            "LockPersonality=yes",
            "-p",
            "CapabilityBoundingSet=",
            "-p",
            "SystemCallFilter=@system-service",
            "-p",
            "NoNewPrivileges=yes",
            "-p",
            "UMask=0077",
            "-p",
            "IPAddressDeny=localhost",
            "-p",
            "RestrictAddressFamilies=AF_UNIX AF_INET",
            "-p",
            "TemporaryFileSystem=/tmp:size=16M,nr_inodes=1024,mode=1777,noexec,nosuid,nodev",
            "-p",
            "TemporaryFileSystem=/var/tmp:size=16M,nr_inodes=1024,mode=1777,noexec,nosuid,nodev",
            "-p",
            "TemporaryFileSystem=/var/lib/pgcf:ro",
            "-p",
            "InaccessiblePaths=-/run/pgcf/agent",
            "-p",
            "InaccessiblePaths=-/run/lock -/dev/mqueue -/dev/pts -/var/log/journal -/run/log/journal",
            "-p",
            "MountImages=/dev/mapper/pgcf-db_abcdefghijklmnopqrst_g1:/var/lib/pgcf/db/abcdefghijklmnopqrst:root:nosuid,nodev,noexec,noatime",
            "-p",
            "ReadOnlyPaths=/var/lib/pgcf/db/abcdefghijklmnopqrst",
            "--",
            "/usr/bin/barman-cloud-wal-archive",
        ]
        .iter()
        .map(|argument| argument.to_string())
        .chain(wal.arguments.iter().cloned())
        .collect();
        assert_eq!(arguments, expected);
        // A job that writes gets its volume read-write and nothing else, from the device it was
        // given: the restore's is the target generation's, whatever the database's link says.
        let restore = Job::restore(&store, "20261017T225342", &db.data_directory());
        let target = Database {
            device: "/dev/mapper/pgcf-db_abcdefghijklmnopqrst_g7".into(),
            ..database()
        };
        let writing = systemd_run_arguments(
            "unit",
            &target,
            &restore,
            256,
            Path::new("/e"),
            Path::new("/usr/bin"),
        );
        assert!(writing.contains(&"MemoryMax=256M".to_string()));
        assert!(writing.contains(
            &"MountImages=/dev/mapper/pgcf-db_abcdefghijklmnopqrst_g7:/var/lib/pgcf/db/abcdefghijklmnopqrst:root:nosuid,nodev,noexec,noatime"
                .to_string()
        ));
        // The job mounts the volume itself: nothing of the host's namespace is bound in, and a
        // read-only job gets its read-only view from `ReadOnlyPaths=`. A `ro` mount option would
        // make the second mount of the device's filesystem fail (226/NAMESPACE).
        for arguments in [&writing, &arguments] {
            assert!(!arguments.iter().any(|a| a.starts_with("Bind")));
            assert!(!arguments.iter().any(|a| a.starts_with("ReadWritePaths")));
            let mounts: Vec<_> = arguments
                .iter()
                .filter_map(|a| a.strip_prefix("MountImages="))
                .collect();
            assert_eq!(mounts.len(), 1);
            let options = mounts[0].rsplit(':').next().unwrap();
            assert!(
                !options.split(',').any(|option| option == "ro"),
                "{options}"
            );
            assert!(arguments.contains(&"TemporaryFileSystem=/var/lib/pgcf:ro".to_string()));
            assert!(arguments.contains(&"InaccessiblePaths=-/run/pgcf/agent".to_string()));
        }
        assert!(!writing.iter().any(|a| a.starts_with("ReadOnlyPaths")));
        // A bound is whole seconds, rounded up.
        let short = Job {
            timeout: Duration::from_millis(1500),
            ..wal
        };
        let bound = systemd_run_arguments(
            "u",
            &db,
            &short,
            128,
            Path::new("/e"),
            Path::new("/usr/bin"),
        );
        assert!(bound.contains(&"RuntimeMaxSec=2".to_string()));
    }

    #[test]
    fn the_report_of_systemd_run_is_cut_off_and_the_result_it_names_is_read() {
        // As systemd 257 printed it for a unit that `RuntimeMaxSec` ended.
        let report = "Finished with result: timeout\nMain processes terminated with: code=killed, status=15/TERM\nService runtime: 2.233s\nCPU time consumed: 7ms\nMemory peak: 1.7M (swap: 0B)\n";
        let stderr = format!(
            "Running as unit: pgcf-job-backup-x-7.service; invocation ID: ab\ncommand said this\n{report}"
        );
        assert_eq!(
            unit_report(&stderr),
            ("command said this\n", Some("timeout"))
        );
        // The end of a long stderr: the first line is cut, the report is whole.
        assert_eq!(
            unit_report(&format!("ng said this\n{report}")),
            ("ng said this\n", Some("timeout"))
        );
        assert_eq!(
            unit_report("Finished with result: exit-code\nService runtime: 1s\n"),
            ("", Some("exit-code"))
        );
        // No report: a command alone, or a client that never got to print one.
        assert_eq!(
            unit_report("only the command\n"),
            ("only the command\n", None)
        );
        assert_eq!(unit_report(""), ("", None));
        // A command's line is not the report, wherever it stands, since the report comes last.
        let forged = "Finished with result: timeout\n";
        assert_eq!(
            unit_report(&format!(
                "{forged}x {forged}Finished with result: exit-code\nService runtime: 1s\n"
            )),
            (format!("{forged}x {forged}").as_str(), Some("exit-code"))
        );
        assert_eq!(unit_report("x Finished with result: timeout\n").1, None);
    }

    #[test]
    fn the_credential_travels_in_the_environment_file_and_never_in_an_argument() {
        let credential =
            Credential::delivered("keyid", "secret/value+1=", "token.part-2_~", 9).unwrap();
        assert_eq!(
            environment_file(&credential),
            "AWS_ACCESS_KEY_ID=keyid\nAWS_SECRET_ACCESS_KEY=secret/value+1=\nAWS_SESSION_TOKEN=token.part-2_~\nAWS_DEFAULT_REGION=auto\nTMPDIR=/var/tmp\n"
        );
        let db = database();
        let job = Job::wal_archive(&store('a'), &db, "000000010000000000000003", AGENT_BOUND);
        let arguments =
            systemd_run_arguments("u", &db, &job, 128, Path::new("/e"), Path::new("/usr/bin"));
        let all = arguments.join(" ");
        for secret in ["secret/value+1=", "token.part-2_~"] {
            assert!(!all.contains(secret));
        }
    }

    #[test]
    fn a_crashed_run_leaves_no_environment_file_for_the_next_start() {
        let jobs = crate::archive::test_support::directory("stale-jobs");
        let credential =
            Credential::delivered("fixturekeyid", "fixturesecret", "fixturetoken", 1 << 40)
                .unwrap();
        // The directory of a run the agent died in: its environment file was never removed.
        let stale = jobs.join("pgcf-wal-abcdefghijklmnopqrst-7");
        write_private(
            &stale,
            &stale.join("environment"),
            &environment_file(&credential),
        )
        .unwrap();
        remove_leftovers(&jobs).unwrap();
        assert!(jobs.is_dir(), "the jobs directory itself stays");
        assert_eq!(std::fs::read_dir(&jobs).unwrap().count(), 0);
    }

    mod running {
        use super::*;
        use crate::archive::test_support::{Fixture, database as database_in, directory};
        use std::os::unix::fs::PermissionsExt;

        fn credential() -> Credential {
            Credential::delivered("fixturekeyid", "fixturesecret", "fixturetoken", 1 << 40).unwrap()
        }
        fn wal_job(volume: &Path, timeout: Duration) -> (Database, Job) {
            let db = database_in(volume);
            let job = Job::wal_archive(&store('a'), &db, "000000010000000000000001", timeout);
            (db, job)
        }
        /// A volume with the segment `000000010000000000000001` in its `pg_wal`.
        fn volume() -> PathBuf {
            let volume = directory("volume");
            std::fs::create_dir_all(volume.join("data/pg_wal")).unwrap();
            std::fs::write(
                volume.join("data/pg_wal/000000010000000000000001"),
                vec![7u8; 4096],
            )
            .unwrap();
            volume
        }

        /// A job is a unit of its own and outlives the agent that started it. The agent that
        /// begins its work again stops it, and only it: a job of another kind (the source's base
        /// backup of a move on one node) or of another database goes on.
        #[tokio::test]
        async fn the_running_jobs_of_a_kind_and_a_database_are_stopped_and_no_others() {
            let fixture = Fixture::new("stop-earlier");
            let runner = std::sync::Arc::new(fixture.runner());
            let volume = volume();
            let (db, wal) = wal_job(&volume, Duration::from_secs(60));
            let other = Database {
                id: "zyxwvutsrqponmlkjihg".into(),
                ..db.clone()
            };
            let files = directory("stop-earlier-files");
            std::fs::write(files.join("PG_VERSION"), "18\n").unwrap();
            let archive = "s3://pgcf-eu/eu-dev/abcdefghijklmnopqrst/g1-op_aaaaaaaaaaaaaaaaaaaa";
            fixture.put_backup(archive, "20261017T225342", "{}", Some(&files));
            // The restore of each database writes part of its destination and takes its time; the
            // upload takes its time too.
            fixture.set("restore-slow", "30");
            fixture.set("delay", "30");
            let restore =
                |name: &str| Job::restore(&store('a'), "20261017T225342", &volume.join(name));
            let runs: Vec<_> = [
                (db.clone(), restore("a")),
                (other.clone(), restore("b")),
                (db.clone(), wal),
            ]
            .into_iter()
            .map(|(database, job)| {
                let runner = runner.clone();
                tokio::spawn(async move { runner.run(&database, &job, 128, &credential()).await })
            })
            .collect();
            for _ in 0..200 {
                if fixture.running_units().len() == 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let units = fixture.running_units();
            assert_eq!(units.len(), 3, "{units:?}");

            runner.stop_earlier(&db.id, Kind::Restore).await.unwrap();
            let left = fixture.running_units();
            assert_eq!(left.len(), 2, "{left:?}");
            assert!(
                left.iter()
                    .all(|unit| { !unit.starts_with(&format!("{UNIT_PREFIX}restore-{}-", db.id)) })
            );
            assert!(
                left.iter()
                    .any(|unit| unit.contains("restore-zyxwvutsrqponmlkjihg-"))
            );
            assert!(
                left.iter()
                    .any(|unit| unit.contains("wal-archive-abcdefghijklmnopqrst-"))
            );
            // The client of the stopped unit saw it end: the job did not succeed.
            let stopped = runs.into_iter().next().unwrap().await.unwrap();
            assert!(!stopped.succeeded(), "{stopped:?}");
            // Nothing running is nothing to stop.
            runner.stop_earlier(&db.id, Kind::Restore).await.unwrap();
        }

        #[tokio::test]
        async fn a_job_that_ends_after_it_was_listed_counts_as_stopped() {
            let fixture = Fixture::new("stop-ended");
            let runner = std::sync::Arc::new(fixture.runner());
            let volume = volume();
            let (db, job) = wal_job(&volume, Duration::from_secs(60));
            fixture.set("delay", "30");
            fixture.set("ends-once-listed", "1");
            let run = tokio::spawn({
                let (runner, db) = (runner.clone(), db.clone());
                async move { runner.run(&db, &job, 128, &credential()).await }
            });
            for _ in 0..200 {
                if fixture.running_units().len() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(fixture.running_units().len(), 1);
            runner.stop_earlier(&db.id, Kind::WalArchive).await.unwrap();
            assert!(fixture.running_units().is_empty());
            assert!(!run.await.unwrap().succeeded());
        }

        /// The run that started a job removes the job's directory as well, once it sees it end.
        #[tokio::test]
        async fn directories_that_go_while_the_jobs_are_stopped_are_no_failure() {
            const COUNT: usize = 1000;
            let fixture = Fixture::new("stop-directories");
            let runner = fixture.runner();
            let scratch = fixture.jobs_directory();
            let id = database_in(&volume()).id;
            let directories: Vec<_> = (0..COUNT)
                .map(|sequence| scratch.join(format!("{UNIT_PREFIX}wal-archive-{id}-{sequence}")))
                .collect();
            for directory in &directories {
                std::fs::create_dir_all(directory).unwrap();
            }
            let run = std::thread::spawn(move || {
                while std::fs::read_dir(&scratch).unwrap().count() == COUNT {}
                for directory in directories {
                    let _ = std::fs::remove_dir_all(directory);
                }
            });
            runner.stop_earlier(&id, Kind::WalArchive).await.unwrap();
            run.join().unwrap();
        }

        #[tokio::test]
        async fn a_job_runs_with_the_credential_in_a_private_file_that_is_gone_afterwards() {
            let fixture = Fixture::new("runs");
            let runner = fixture.runner();
            let volume = volume();
            let (db, job) = wal_job(&volume, Duration::from_secs(30));
            fixture.set("delay", "0.5");
            let run = tokio::spawn({
                let (db, job) = (db.clone(), job.clone());
                async move { runner.run(&db, &job, 128, &credential()).await }
            });
            // While the job runs, its credential is a 0600 file in a 0700 directory of the agent.
            let mut seen = None;
            for _ in 0..100 {
                if let Some(unit) = std::fs::read_dir(fixture.jobs_directory()).unwrap().next() {
                    let unit = unit.unwrap().path();
                    if unit.join("environment").exists() {
                        seen = Some((
                            std::fs::metadata(&unit).unwrap().permissions().mode() & 0o777,
                            std::fs::metadata(unit.join("environment"))
                                .unwrap()
                                .permissions()
                                .mode()
                                & 0o777,
                            std::fs::read_to_string(unit.join("environment")).unwrap(),
                        ));
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let (directory_mode, file_mode, content) =
                seen.expect("an environment file while the job runs");
            assert_eq!((directory_mode, file_mode), (0o700, 0o600));
            assert!(content.starts_with("AWS_ACCESS_KEY_ID=fixturekeyid\n"));
            let outcome = run.await.unwrap();
            assert!(outcome.succeeded(), "{outcome:?}");
            assert_eq!(fixture.key_id().as_deref(), Some("fixturekeyid"));
            assert_eq!(
                std::fs::read_dir(fixture.jobs_directory()).unwrap().count(),
                0
            );
            assert!(
                fixture
                    .object(&job.arguments[3], "000000010000000000000001")
                    .exists()
            );
        }

        #[tokio::test]
        async fn a_failed_job_reports_its_exit_status_and_the_end_of_its_stderr() {
            let fixture = Fixture::new("fails");
            let volume = volume();
            let (db, job) = wal_job(&volume, Duration::from_secs(30));
            fixture.set("fail", "");
            let outcome = fixture.runner().run(&db, &job, 128, &credential()).await;
            assert_eq!(outcome.exit, Exit::Code(4));
            assert!(outcome.stderr.contains("simulated R2 outage"));
            assert!(
                !fixture
                    .object(&job.arguments[3], "000000010000000000000001")
                    .exists()
            );
            // A command that does not exist is not started.
            let missing = Runner::new(
                fixture.jobs_directory().join("no-such-systemd-run"),
                fixture.jobs_directory(),
                fixture.jobs_directory(),
            );
            assert_eq!(
                missing.run(&db, &job, 128, &credential()).await.exit,
                Exit::Unstartable
            );
        }

        /// systemd-run reports a unit that `RuntimeMaxSec` ended and a command that failed with
        /// the same exit status 1 (measured on systemd 257), so the status cannot tell them
        /// apart, and the time a job took can only guess.
        #[tokio::test]
        async fn a_unit_the_bound_ended_timed_out_and_a_command_that_failed_near_it_did_not() {
            let fixture = Fixture::new("near-bound");
            let volume = volume();
            let runner = fixture.runner();
            // A unit still running at its bound is ended by systemd.
            let (db, job) = wal_job(&volume, Duration::from_secs(1));
            fixture.set("delay", "3");
            let started = std::time::Instant::now();
            let outcome = runner.run(&db, &job, 128, &credential()).await;
            assert_eq!(outcome.exit, Exit::TimedOut, "{outcome:?}");
            assert!(started.elapsed() < Duration::from_secs(3));
            // A command that fails in the last seconds of its bound failed.
            let (db, job) = wal_job(&volume, Duration::from_secs(4));
            fixture.set("fail", "");
            let outcome = runner.run(&db, &job, 128, &credential()).await;
            assert_eq!(outcome.exit, Exit::Code(4), "{outcome:?}");
            assert!(outcome.stderr.contains("simulated R2 outage"));
        }

        #[tokio::test]
        async fn what_systemd_run_says_of_the_unit_stays_out_of_the_commands_stderr() {
            let fixture = Fixture::new("report");
            let volume = volume();
            let (db, job) = wal_job(&volume, Duration::from_secs(30));
            fixture.set("fail", "");
            let outcome = fixture.runner().run(&db, &job, 128, &credential()).await;
            assert_eq!(outcome.stderr, "simulated R2 outage\n");
        }

        #[tokio::test]
        async fn a_job_over_its_bound_is_killed_and_does_not_finish() {
            let fixture = Fixture::new("bound");
            let volume = volume();
            let (db, job) = wal_job(&volume, Duration::from_millis(200));
            // The unit's own bound is whole seconds: it ends at one second, before the upload.
            fixture.set("delay", "1.5");
            let started = std::time::Instant::now();
            let runner = fixture.runner().with_grace(Duration::ZERO);
            let outcome = runner.run(&db, &job, 128, &credential()).await;
            assert_eq!(outcome.exit, Exit::TimedOut);
            assert!(
                started.elapsed() < Duration::from_millis(900),
                "{:?}",
                started.elapsed()
            );
            tokio::time::sleep(Duration::from_millis(1700)).await;
            assert!(!fixture.finished(), "the killed upload went on");
            assert_eq!(
                std::fs::read_dir(fixture.jobs_directory()).unwrap().count(),
                0
            );
        }

        #[tokio::test]
        async fn jobs_of_a_kind_run_within_their_slots_and_a_late_one_is_busy() {
            let fixture = Fixture::new("slots");
            let volume = volume();
            let jobs = Jobs::new(fixture.runner(), Limits::default());
            let (db, job) = wal_job(&volume, Duration::from_secs(30));
            fixture.set("delay", "0.3");
            let credential = credential();
            // Five different segments, so that no two uploads write the same object.
            let segments: Vec<Job> = (2..7)
                .map(|n| {
                    let name = format!("00000001000000000000000{n}");
                    std::fs::write(volume.join("data/pg_wal").join(&name), vec![n as u8; 512])
                        .unwrap();
                    Job::wal_archive(&store('a'), &db, &name, Duration::from_secs(30))
                })
                .collect();
            let outcomes = futures_util::future::join_all(
                segments
                    .iter()
                    .map(|job| jobs.run(&db, job, &credential, None)),
            )
            .await;
            assert!(
                outcomes
                    .iter()
                    .all(|outcome| outcome.as_ref().unwrap().succeeded())
            );
            // Never more than the two WAL slots, and both used.
            assert_eq!(fixture.concurrency().into_iter().max(), Some(2));
            assert_eq!(fixture.concurrency().len(), 5);

            let one = Jobs::new(
                fixture.runner(),
                Limits {
                    wal_jobs: 1,
                    ..Limits::default()
                },
            );
            fixture.set("delay", "1");
            let running = one.run(&db, &job, &credential, None);
            let late = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                one.run(
                    &db,
                    &job,
                    &credential,
                    Some(Instant::now() + Duration::from_millis(200)),
                )
                .await
            };
            let (running, late) = tokio::join!(running, late);
            assert!(running.unwrap().succeeded());
            assert_eq!(late.unwrap_err(), Busy);
        }

        #[tokio::test]
        async fn the_deadline_bounds_the_run_after_the_wait() {
            let fixture = Fixture::new("deadline");
            let volume = volume();
            let jobs = Jobs::new(
                fixture.runner().with_grace(Duration::ZERO),
                Limits::default(),
            );
            let (db, job) = wal_job(&volume, Duration::from_secs(30));
            fixture.set("delay", "2");
            let started = std::time::Instant::now();
            let outcome = jobs
                .run(
                    &db,
                    &job,
                    &credential(),
                    Some(Instant::now() + Duration::from_millis(300)),
                )
                .await
                .unwrap();
            assert_eq!(outcome.exit, Exit::TimedOut);
            assert!(started.elapsed() < Duration::from_secs(1));
        }
    }
}

/// A job against a real systemd: the unit mounts its volume itself, from the device of the
/// generation it is given. They run as root in the lab of `units::lab` (systemd as PID 1, the
/// image's units and slices, run under `unshare --mount --propagation slave`), with `--ignored`.
#[cfg(test)]
mod lab {
    use super::*;
    use crate::{credentials::Credential, units::DB_ROOT, units::lab::Database as LabDatabase};

    fn job(program: &'static str, arguments: &[&str], writable: bool) -> Job {
        Job {
            kind: if writable {
                Kind::WalFetch
            } else {
                Kind::WalArchive
            },
            program,
            arguments: arguments
                .iter()
                .map(|argument| argument.to_string())
                .collect(),
            timeout: Duration::from_secs(30),
            writable,
        }
    }

    #[tokio::test]
    #[ignore = "needs systemd as PID 1, root and the node image's units and slices (lab)"]
    async fn a_job_mounts_the_volume_it_is_given_and_sees_no_other_database() {
        if !Path::new("/run/systemd/system").is_dir() {
            eprintln!("skipped: systemd is not PID 1 on this host");
            return;
        }
        let (own, other) = (LabDatabase::new(21), LabDatabase::new(22));
        let db = Database {
            id: own.id.clone(),
            user: crate::units::users::account_name(&own.id),
            volume: own.root.clone(),
            device: own.volume.device().into(),
            socket_directory: Path::new("/run/pgcf").join(&own.id),
        };
        let scratch = Path::new("/var/tmp/pgcf-lab-jobs");
        let _ = std::fs::remove_dir_all(scratch);
        crate::link::file::create_private_directory(scratch).unwrap();
        let runner = Runner::new("/usr/bin/systemd-run", "/usr/bin", scratch);
        let credential =
            Credential::delivered("fixturekeyid", "fixturesecret", "fixturetoken", 1 << 40)
                .unwrap();
        let written = own.root.join("written");

        // A job that writes reaches the volume the agent has mounted too: one superblock.
        let write = job("touch", &[written.to_str().unwrap()], true);
        let outcome = runner.run(&db, &write, 128, &credential).await;
        assert_eq!(outcome.exit, Exit::Code(0), "{}", outcome.stderr);
        assert!(written.exists());

        // A job that only reads does not write, whatever its user could: `ReadOnlyPaths=` makes the
        // mount read-only for the job alone, which a `ro` mount option could not.
        let read = job(
            "touch",
            &[written.with_extension("more").to_str().unwrap()],
            false,
        );
        let outcome = runner.run(&db, &read, 128, &credential).await;
        assert_eq!(outcome.exit, Exit::Code(1));
        assert!(
            outcome.stderr.contains("Read-only file system"),
            "{}",
            outcome.stderr
        );
        assert!(!written.with_extension("more").exists());
        // And the agent can still write: the superblock is read-write for everyone else.
        std::fs::write(written.with_extension("agent"), "a").unwrap();

        // What it sees of the node: its own volume and nothing of the other database's.
        let list = job("ls", &["/var/lib/pgcf", DB_ROOT], false);
        let outcome = runner.run(&db, &list, 128, &credential).await;
        assert_eq!(outcome.exit, Exit::Code(0), "{}", outcome.stderr);
        assert_eq!(
            outcome.stdout.split_whitespace().collect::<Vec<_>>(),
            ["/var/lib/pgcf:", "db", "/var/lib/pgcf/db:", own.id.as_str()],
            "{}",
            other.id
        );

        // A device that is not the volume's is not mounted: the job fails instead of running on
        // an empty directory.
        let wrong = Database {
            device: "/dev/mapper/pgcflab-gone".into(),
            ..db.clone()
        };
        let outcome = runner.run(&wrong, &read, 128, &credential).await;
        assert_ne!(outcome.exit, Exit::Code(0));
        let _ = std::fs::remove_dir_all(scratch);
    }
}
