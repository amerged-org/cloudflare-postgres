# Operator recovery

The operator deployment uses local PostgreSQL volumes and R2 archives. Loss of a VPS is recovered
from R2. A database whose sleep was proven loses nothing. For an awake database on a lost disk,
only committed WAL that actually reached R2 is recoverable. Healthy timeout plus upload time is
an expectation, not a bound during archive backlog or an R2 outage. A
[replica](#replicas-inside-a-region) also keeps the commits that waited for it, but not those of a
session that opted out of waiting. Record both
recovery duration and the last restored commit in the ULTRA plan after each real drill.

The operator topology has EU1 in `eu-dev` and US1 in `us-dev`, one node per region, as recorded
in the canonical [ULTRA plan](../architecture/cloudflare-convergence-and-serverless-plan.md).
Losing a region's only node stops that region's databases until they are restored from R2 onto
replacement capacity. There is no automatic cross-region relocation.
Never order a replacement node without the owner's explicit, costed go.

Recovery drills use separate targets while preserving the healthy source and its committed data.
Do not reinstall, re-adopt, fence, delete or decommission a healthy regional node for a recovery
drill. Controlled power cuts and reboots are separate, explicitly scoped fault-acceptance actions.
The incident procedures below apply to an actual loss or a reviewed drill that preserves or
recovers the same regional node.

## Long-sleep R2 storage and request-triggered recovery

The cold-storage candidate releases a database's local volume after **more than 21 continuous
days of proven sleep**, for every integrator and billing tier. It preserves the same database ID,
endpoint, region, current roles and data. Manual suspension still requires an authorized resume.
`sleep_since` is a confirmed sleep timestamp, not `updated_at`: repeated reports and metadata-only
changes do not reset it. Migration `0098` backfills only a current, matching recovery proof.

**Cold snapshots are complete clean-shutdown copies, not Barman archive recovery.** They preserve
all captured PostgreSQL files, including WAL, UNLOGGED relations and sequences. Barman remains the
normal backup and PITR mechanism. Ordinary Restore/PITR and the existing explicit Move API retain
their archive-recovery semantics; this feature's automatic relocation uses the new cold-snapshot
path. PostgreSQL's normal loss of UNLOGGED contents after an actual server crash is unchanged.

`GET /v1/databases/{id}` exposes `storage_residency` (`local`, `archiving`, `archived`, `restoring`),
`sleep_since` and `storage_operation_id`. Follow the operation through the ordinary operations API.
An archived database remains live logically, with no serving `node_id` or local volume.

Archival holds the exact source generation stopped and captures its complete expected file
inventory **before uploading data**. The manifest binds every file's path, byte range and SHA-256,
every packed chunk's size and SHA-256, and the original clean PostgreSQL identity/checkpoint.
The source is checked again before sealing. A missing or changed chunk cannot be treated as a
smaller valid backup. An isolated scratch copy validates every file and chunk before PostgreSQL
starts, then checks a clean startup under the original system ID and timeline. It has no customer
route, tenant socket access, event delivery or archive-write capability. Only after verification
and scratch cleanup does Cloudflare order retirement of the original local generation; the node's
positive removal acknowledgment is required before reporting it archived.

Snapshots live in the dedicated `cold-snapshots/` R2 namespace, outside ordinary Barman credential
scopes. Only signed, operation-scoped node API calls may declare a manifest, upload matching
immutable chunks, seal it and read an assigned recovery source. The complete manifest precedes
chunk uploads; sealing verifies every expected part. Retirement replaces payload objects with
**permanent zero-byte fences**. Do not delete these keys or expire them through bucket lifecycle
rules: their continued presence prevents an old, uncertain conditional upload from recreating
retired payload. Ordinary backup retention continues independently.

Format 1 packs files into uncompressed 4 MiB chunks. It bounds the manifest at 4 MiB, with at most
16,384 files, 4,096 directories and 16,384 chunks (64 GiB of actual file payload). Symlinks,
hardlinks, special files, external tablespaces and active recovery/startup markers are refused.
Unsupported or oversized layouts remain local with an explicit failure; nothing is truncated or
silently handed to the old recovery-only path. A timeline above 1 must include its nonempty current
timeline-history file. These limits do not reduce an existing volume's configured quota.

An ordinary connection to an idle archive starts or joins one durable recovery onto any eligible
node in the original region. A full original node does not prevent using another node. There is no
automatic cross-region relocation or authorization to purchase new capacity. Restore validates
all bytes and the clean control file before PostgreSQL starts, reapplies current managed settings
and roles, preserves the outbox, and establishes the new generation's normal Barman backup and
WAL/history acknowledgments. A staged runtime is not yet routable. A higher-generation activation
page and a durably recorded serving state must be acknowledged before the current route is made
available to the waiting request.

The original HTTP SQL or WebSocket request waits within its existing 60-second admission deadline.
If that deadline or the client connection ends first, recovery continues and later requests join
it. A pre-execution refusal is retryable; never replay a SQL write whose execution outcome is
unknown. Recovery duration depends on size, capacity and load; 60 seconds is a waiting limit, not
a recovery-time guarantee.

Once PostgreSQL has been started in a pending target, a failed or uncertain attempt cannot rewind
that generation's files or WAL prefix. Cloudflare retires it before a retry uses a higher storage
generation. A serving or committed target is never overwritten by a stale staging page or an old
snapshot. If the source node is lost during retirement before removal acknowledgment, the operation
remains pending with its snapshot pinned and an explicit operator-recovery status. Provider
power-off is not reported as reclaimed physical space. A failed target may be replaced after its
exact removal acknowledgment or the established node-loss procedure positively verifies both
Tunnel revocation and provider power-off; a submitted power-off request alone is insufficient.

During capture, verification, recovery or activation, conflicting role mutations, resize, move,
replacement, delete and power changes can return a conflict. Role changes while fully archived
remain metadata operations and are applied to the recovered database. Resume before resize, an
explicit move or in-place replacement. Explicit deletion uses the existing retention window and
preserves copies still referenced by a live recovery.

**Rollout:** first qualify integrator clients against contract 1.7: clients with strict database
response parsing must accept the added residency, operation and snapshot-accounting fields.
Resume adapters must recognize same-ID rehydration and deferred archive cancellation without
mistaking a pending operation for completed power intent. Apply additive `0098` and deploy the
compatible API reader with archival disabled before upgrading nodes to `cold_storage_v2`.
Configure `NATIVE_COLD_STORAGE_RELEASE_IDS` only with software-qualified signed releases after
OS/readback. On the shared Dev stack, scope the authorized acceptance to its owned fixtures using
`COLD_STORAGE_ARCHIVAL_DATABASE_IDS` (a JSON array of at most 256 database IDs) before enabling `COLD_STORAGE_ARCHIVAL_ENABLED="true"`.
An empty or invalid explicit scope admits no new archives. This scope never bypasses the
sleep-proof or 21-day eligibility checks; an aged fixture must be
explicitly recorded as an injected test date, not historical production evidence. Only after real
Dev acceptance may the scope be removed for the general 21-day policy. Unset or false creates no
new archive claims; turning it off leaves recovery operational. Once used, the native compatibility
floor cannot be lowered.
An older Worker that ignores residency, snapshot references or retention fences is not a valid
rollback. Production activation and new paid capacity require the owner's explicit, costed go.

`cold_snapshot_storage` on database GET/list reports acknowledged payload bytes, retained-copy
bytes, the newest persisted fact used in the total and explicit gaps. The timestamp is null when
no snapshot exists; it is not a fresh R2 listing or the response time. Unknown uploads
and retirement remain unknown; completed zero-byte fences count as zero payload. Existing
`/v1/usage` backup-byte metrics remain Barman-only. The cron's `cold_storage_metrics` and each
request's `cold_restore_wait` event report lifecycle counts, outcomes and durations without SQL
or credentials. Native CPU/RAM and startup accounting include verification work; scratch runtimes
are excluded from the customer database count.

A completed retirement proves a volume was removed. Nominal volume size is not the exact number
of physical thin-pool bytes released; that count remains unknown without an authoritative
measurement. Each current region has one node. Cross-VPS recovery in one region needs its own
live acceptance when an authorized second node exists; local integration tests do not establish it.

## Restore or PITR

1. Check `/v1/operational-health?scope=databases` and the source's archive summary. Missing
   observations are unknown. A completed base backup and continuous archived WAL are required.
2. Submit `POST /v1/databases/{source-id}/restore` with a persistent `Idempotency-Key` and either
   `{"mode":"full","name":"recovered"}` or
   `{"mode":"pitr","name":"recovered","target_time":"<UTC timestamp>"}`.
   The target is in the source's region: a node reads only its own region's archives, so another
   `region_id` is refused with 409 `region_unavailable`.
3. Save the returned target ID and operation ID. Repeating the same request and key returns the
   same target; a transport failure does not justify issuing a new key or replaying SQL writes.
4. Poll the operation. The source stays unchanged. The target uses new storage and its own
   archive path in the source's region, in the installation's archive bucket (the same endpoint
   for every region); its configuration revision is independent of its storage generation. Source
   backup/WAL selection reads the source's archive path and catalog, including when the source
   has been deleted.
5. Ready means the node promoted the restored database onto a later timeline than the backup's,
   with the backup's system identifier, reset its roles and took the first base backup of the new
   timeline into the target's own archive, which counts only when it is DONE (plan 7.8). Authenticate
   to the target over the normal endpoint and compare the required tables, roles, sequences and
   committed markers. Confirm promotion by writing a new target marker. Source credentials never
   write the target's archive: the restore reads the source with a read-only credential.
6. Switch the adopter's connection only after these checks. Once writes reach the target, do not
   switch back to an older source without reconciling those writes.

A restore whose operation ends `failed` is not tried again by the node. It abandons the build once
(the unit stops, the volume and the user go) and the target stays in `error` until it is deleted;
the error is the build's, and it can read `volume_missing` after the node's agent restarts, because
the node has nothing of the target and the page names no source for a failed restore. Delete the
target and submit the restore again with a new `Idempotency-Key`; a failure that is not the
source's (a `tar` that ended early while the archive was read: 1 of 9 restores on 2026-10-23)
passed at the second request, the one time it was seen.

**The operation timeout and the node's one slot.** A node restores through one big-job slot
(`backup.base_backups` is 1): every backup listing, base fetch and base backup of every restore and
create on the node takes a turn, first come first served. The slot time of one restore, measured
on EU1, is 18.2 s for an xs-sized database and 99 s and 170 s for one with 557 MB of data (below),
so the restores of a population take the sum of their slot times, one after another. The operation timeout of 20 minutes
counts the time without a report: the node says `building` for a restore or a create with every
pull of its page, and each of these reports restarts the count. A restore that waits for the slot
behind others is therefore not failed while its node reports it, whatever its place in the queue. A
restore whose node reports nothing about it for 20 minutes (the node or its link is down, or a
credential that never arrives) is failed `operation_timeout`, 20 minutes after its placement if the
node never reported it. **A restore or a create that is still `building` 24 hours after its
placement is failed `operation_timeout` too** ("Build exceeded 24 hours after its placement"),
whatever the node reports: `building` says that the node awaits the build and not that it moves,
so a build whose task ended or whose call hangs would otherwise stay `running` for ever. A batch
as below ends in a fraction of that. This is built and tested and not yet deployed; its live
acceptance, a batch longer than 20 minutes, is open (the plan's 11.2). **On an installation whose
release does not have it** the 20 minutes ran from the first `building` report whatever the
progress and included the wait for the slot, so restores requested together on one node timed out
far below 2.5 GiB of data (on EU1, a restore of about 0.5 GiB waited 6 s for its listing and 112 s
for its first base backup behind another build) and a queue of more than about 65 xs-sized or 7 to
12 gate-sized restores failed most or all of its restores, which ended ready on the node and archived WAL while the API kept the
target `provisioning` with the operation `failed`: there submit the restores (and creates) of one
node in batches whose summed slot time ends well within 20 minutes, and delete a target left that
way and submit the restore again.

**Submit restores in batches that fit the node's awake memory.** On every release, request the
restores of a node's population in batches, and the next batch when every operation of the
previous one has ended (`succeeded` or `failed`). A batch is bounded by memory and not by the
timeout: the summed class memory of its restores must stay within the awake budget of the region's
node policy (`awake_budget_mib`, read at `GET /v1/regions/{id}/node-policy`; 9,937 MiB on EU1, so at
most 38 xs-sized (256 MiB) or 9 gate-sized (1 GiB) restores, or a mix whose memory adds up to
that; under the `reserved` memory rule count `reservation_overhead_mib` more for each, and leave
what the node's other awake databases hold). The reason is that a restore starts its PostgreSQL
through the node's admission right after its fetch and keeps it running through its first base
backup and the listing after it, and both wait for the slot behind the fetches of the other
restores of the batch. Nearly all restores of a batch are therefore awake at the same time before
the first of them is ready, and a start that does not fit within the policy's `queue_wait_ms`
(10 s on EU1) is refused: the restore fails `start_failed` and is abandoned. The placement of the
population does not prevent it, since the population was placed by the peaks of its awake memory
and not for being awake together. This bound is derived from the code and the policy and has not
been tried live; a population-sized run replaces it by a measured one (the plan's 11.2). The batch
also leaves room for the node's other base backups, which use the same slot.

**A rollout during a restore.** A release rollout restarts the node's agent, and the agent that
starts finds the restore it was building and begins it again: it stops the PostgreSQL and the
restore job of the earlier run, and then goes on according to what the earlier run left in the
database's own archive. With no finished base backup there, it removes the half-restored data
directory of the new database (never a database that was served) and fetches again, so the
restore starts over and takes its whole time again. With the first base backup DONE there, and
the cluster on the volume being the one that backup was taken of, it starts that promoted
database, checks who it is and finishes over the backup, with no second fetch and no second
backup; the stretch between the backup and the end of its listing is a long one in a batch, since
the listing waits for the slot behind the other restores. A DONE backup that is not that
cluster's refuses the restore `prefix_not_empty`; delete that target and submit the restore
again. A rollout during a batch therefore costs the time of the builds it interrupts in their
fetch, recovery or first backup, and fails none of them. Live acceptance of this is open (the
plan's 11.2); roll a release out between batches when there is a choice.

A deleted source can be restored within its configured retention window. Keep its encrypted
credentials and the corresponding `CREDENTIAL_KEYS` key IDs until that window ends. Expired
archive cleanup is bounded and uses only the exact owned prefix; do not modify archive timestamps
to simulate expiration.

The v1 catalog is limited to 160 pages, 16,000 objects, 64 backup metadata files and 64 KiB per
metadata file. A newer WAL timeline needs a completed base backup on that timeline. Unsupported,
missing or ambiguous coverage is refused rather than creating an empty database.

## Lost node

Node-loss and node-addition endpoints require an `admin` API key (an `admin_read` key reads them and
changes nothing). A node is never declared lost from staleness alone, and fencing comes before any
database moves (plan 7.11, 9.4).

1. Read `/v1/operational-health?scope=nodes` and verify the actual node UID. A node whose newest
   sample is older than 180 seconds is stale: placement excludes it, its region is no longer
   listed to integrators as accepting placement until the node reports again, and
   `regional_node_stale` fires; that does not declare it lost or authorize a replacement order.
   Its `ready`, `schedulable` and placement flags stay as they were: they are the operator's and
   the lost-node procedure's, and the closure is read from the observation each time, so nothing
   stays closed once the node reports. Look at the node
   first ([below](#looking-at-a-node)); a silent node answers nothing, so check the instance in the
   Contabo panel.
2. Submit `POST /v1/nodes/{id}/mark-lost` with
   `{"expected_node_uid":"<verified UID>","reason":"<short incident description>"}`. One batch
   writes the fence before anything else: the node's key is restricted to the fenced scope (it still
   signs the pull of its desired page and its observation reports and nothing else; every other
   signed call answers `403 node_fenced`), its page holds a `fence` order and, for each database on
   it, a `superseded` order for its current storage generation with the volume kept, and every move
   from or toward the node ends. The node is marked lost, which closes its databases at the Edge.
   Loss is terminal, repeated calls preserve the original record, and metadata, archives and
   historical provider receipts remain available. Heartbeats cannot make the node healthy again.
3. The minute cron finishes the fence one step per run and retries each step until it holds: it
   deletes the node's Tunnel (its token dies with it) and then the node's DNS records that point at
   that Tunnel (`pgcf-node-<id>`, `pgcf-shell-<id>` and the former `pgcf-node-<id>-ssh`; no other
   record of the zone), orders the instance powered off through the
   Contabo API, and reads the instance until the provider says stopped. `GET /v1/nodes/{id}/loss`
   shows `fencing` or `fenced`, the time of each step, the class of the step that failed last (a
   fence stuck for days raises `control_cron_step_failing`) and, for each database of the node, the
   proven-sleep record and the newest base backup the node last reported: the recovery point.
   Measured on EU1 (2026-10-19): `mark-lost` at 18:40:33 UTC, Tunnel deleted and instance off
   (`fenced`) by 18:41:03, within 30 s.
   **DNS records.** The step deletes the node's proxied CNAME records after its Tunnel:
   `pgcf-node-<id>`, `pgcf-shell-<id>` and the former `pgcf-node-<id>-ssh` under
   `NODE_GATEWAY_DOMAIN` (`<id>` is the node's ID without its `nod_` prefix), each only if it points
   at a Tunnel of that node (a deleted one included). A record of that name that points elsewhere,
   and every other record of the zone, stays. The Worker's `CLOUDFLARE_API_TOKEN` needs Zone: DNS:
   Edit on that zone for it ([permissions](operator-installation.md#reviewed-deployment-inputs)).
   Without it, or without a usable `NODE_GATEWAY_ZONE_ID` and `NODE_GATEWAY_DOMAIN`, the Tunnel is
   gone and the step fails (`tunnel_delete_failed`, or `fence_unconfigured` for the zone); the cron
   repeats it whole each minute and orders the instance off only when it holds. A node fenced by an
   API Worker from before 2026-10-22, which lacked this step, left its records pointing at the
   deleted Tunnel. Delete them by hand, with the `CLOUDFLARE_API_TOKEN` of the Worker from private
   custody: list the zone's CNAME records of that exact name
   (`GET /zones/{zone}/dns_records?type=CNAME&name=<hostname>`), check that each one's target is
   `<tunnel-id>.cfargotunnel.com` of that node's Tunnel, which Cloudflare lists as deleted
   (`GET /accounts/{account}/cfd_tunnel?name=pgcf-node-<id>&is_deleted=true`), and delete only those
   records (`DELETE /zones/{zone}/dns_records/{record}`). Never delete a `pgcf-` record whose Tunnel
   is alive, and never a record by name pattern alone: the cleanup of 2026-10-22 deleted only a
   record whose target was one of the account's own deleted Tunnels.
   **Suspected compromise.** When the restore catalog of a lost node's archive is read, the objects that
   node uploaded after its fence are ignored, so the base backup and the WAL range a restore starts from
   are the ones written before it. A restore or replacement from a source on a lost node that is not yet
   fenced is refused with the retryable `not_ready`, and a retention pass skips such a node. A backup
   is trusted only while its objects still match the digest the Worker recorded when the node first reported
   it done, or the one-time backfill recorded for an archive written before digests existed. Only once the
   backfill has marked an archive is a backup never recorded not restored from; a recorded backup that changed is left out, and
   the restore refuses the archive (`archive_digest_mismatch`) only when no trusted backup remains, while
   retention deletes nothing from it. The restoring node's own `wal-fetch` still reads the live archive prefix, though, and the R2 credentials
   the node was given stay valid for their 7 days after the fence. When compromise of the node is
   suspected, the operator therefore replaces the R2 parent key as a planned step, with the owner's
   approval, by the procedure of [the node credentials](credentials.md#node-credentials): delete the old
   token only after the check described there, because deleting it ends every credential it signed at
   once, healthy nodes fail archiving (`database_archive_failing`) until they read new ones, and the
   bucket is shared by every region.
4. Only when the status is `fenced`, restore the affected databases onto healthy capacity with the
   separate-target restore procedure above. Each restore is a new database with a new ID; the
   integrator rebinds. The last archived commit is what comes back, not the last acknowledged one
   (a database with a proven-sleep record loses nothing). The node restores through one big-job
   slot, so the restores of a population take turns and take the sum of their slot times (below).
   Request them in batches that fit the node's awake memory, the next when the previous has
   ended, as above.
5. A node that comes back after the fence pulls a page that holds the fence and the superseded
   orders and no database. The agent writes them to disk before it acts, never lifts one because it
   left the page, starts and archives none of those databases, and keeps their volumes. A fence
   ends only with a reinstall, which is a new install with a new key.
6. To reinstall the same instance, or replace it, use AddNode in recover mode with the pull
   installer ([plan 9.2](../architecture/cloudflare-convergence-and-serverless-plan.md#92-installing-a-node-on-contabo-no-relay-no-ssh);
   [adding a node](operator-installation.md#adding-reinstalling-and-updating-a-node)). A replacement
   server is a purchase and needs the owner's costed go. The reinstall guard refuses recover mode
   while the fence is incomplete and while any database of the node lacks a proven-sleep record for
   its current generation, because a reinstall overwrites any WAL that never reached R2; the owner
   acknowledges that loss with `POST /v1/nodes/{id}/reinstall-override` and a reason.
7. The reinstall brings the node back empty: recover mode restores nothing, and each database
   is restored from R2 as a new database with the restore procedure above (a new ID; the
   integrator rebinds). A database deleted on a lost node is purged with its retained archive once
   that archive expires, after the fence: its node never reports the deletion.

**Measured (EU1).** Fence: within 30 s of `mark-lost` (2026-10-19). Reinstall: AddNode in recover
mode reached `ready` after 231 s on 2026-10-19; the pull install alone took 196.5 s from the rescue
request to the enrolled node in Stage 4 (2026-10-18; the steps are under
[adding a node](operator-installation.md#adding-reinstalling-and-updating-a-node)). **Restore: per
database measured, the total extrapolated.** The test databases had been deleted before that
reinstall, so no node's population has been restored; EU1 was not wiped again. On 2026-10-23
(release `sha-967f602d5c9b`) restores into new databases took 34.5 to 50.9 s for xs-sized databases
(4 to 12 MB of archive; 18.2 s of it in the big-job slot) and 248.7 s and 319.3 s for a database
with 557 MB of data. The 248.7 s restore ran alone and is a single restore: its 557 MB came from
WAL (the base backup it fetched was small), 889 MB of which it replayed in 139 s off the slot, and
it held the slot for 99 s (listing 0.9 s, fetch 1.5 s, first base backup 96.2 s, listing 0.8 s). The 319.3
s restore was a restore of that database with its 557 MB in the base backup; it overlapped the
agent's own rebuild of a failed restore of the same backup (the defect of the plan's 11.1 row "A
build that failed is abandoned and not begun again") and waited 6.4 s for its listing and 112 s for
its first base backup for the slot, which it then held for 170 s (listing 0.9 s, fetch 40.5 s,
first base backup 125.0 s, listing 3.5 s); without the two waits it took about 200 s. The one
big-job slot serialises the listing, the base fetch and the first base backup of every restore on
the node, so the slot time summed over a population is a floor for its restore time. From the
measured slot times, 18.2 s for each of EU1's 108 xs-sized databases (33 min) and 99 to 170 s for
each of its 59 gate-sized ones (97 to 167 min; 23.4 GB of archives in all), that is 130 to 200 min,
2.2 to 3.3 h, and with the fence (30 s) and the reinstall (174 to 197 s) about 2.2 to 3.4 h for the
loss of EU1.
**That total is an extrapolation and not a measured run**: it is a floor, because the population
goes in batches that fit the awake memory (above: EU1's 167 databases have about 86 GiB of class
memory against a budget of 9,937 MiB, so at least 9 batches) and the end of a batch, the last
recovery and first backup, leaves the slot idle. It assumes that every restore succeeds at its
first request (1 of 9 attempts on 2026-10-23 failed `archive_unusable` and passed at the second
request) and that the report-based operation timeout above holds, which has not been run on a
batch longer than 20 minutes. A batch of that length, on a release that has the timeout, measures
the total, and a run of a whole population measures whether the batch bound above holds (the
plan's 11.2).

## Replicas inside a region

A database that never sleeps can have a standby on another node of its region
([plan 9.11](../architecture/cloudflare-convergence-and-serverless-plan.md#911-replication-inside-a-region)).
Everything here needs an `admin` API key; `admin_read` reads.

**Before the first one:** the deployed Edge Worker is of `48dcb79a` or later (it carries the stream; its
deployment can cut sessions). The region has two nodes with room for the database, both run a release
listed in `NATIVE_REPLICATION_RELEASE_IDS` (the first to list is `sha-f661137c033e`; an earlier agent has no
durable hold), and the database is awake and has a base backup. Each node
has had a [maintenance cycle](#node-maintenance-cycle) since it took its first such release: a gateway
serves on over a release, and one from before replication carries no stream. If the primary's node still
runs one, `primary.gateway_pending` is true and the replica stays `building`, without harm to the
database: remove the replica, run the cycle and start it again.

Starting one restarts the database once, so sessions end and reconnect. From `arming` on, commits
wait for the other node, except those of a session that sets `synchronous_commit` below `on`.

- **Start:** `POST /v1/databases/{id}/replica` with `{"standby_node_id":"<node>"}`.
- **Watch:** `GET /v1/databases/{id}/replica`. Only in the status `synchronous`
  may the standby take over. You start that, or Cloudflare does where you [consented](#automatic-switchovers). `primary` and `standby` are what the nodes said last (the
  lag, the timeline, since when the standby is missing).
- **Remove:** `DELETE /v1/databases/{id}/replica`. The standby's volume goes; its archive goes after
  the recovery window.

**Maintenance of a node.** The API refuses the cycle while the node has a part in a replica.

1. For each database whose primary is on the node: `POST …/replica/switchover`, and wait for
   `promoted`, or let a [handover](#automatic-switchovers) do it. Sessions end once and reconnect.
2. For each database whose standby is on the node: `DELETE …/replica`, and wait for `removed`.
3. Run the [maintenance cycle](#node-maintenance-cycle), then start the replicas again. Until they are
   `synchronous` these databases have no failover.

### Automatic switchovers

Off for every replica. `PUT /v1/databases/{id}/replica/automation` with
`{"expected_operation":"<operation>","expected_revision":<revision>,"maintenance":true,"pressure":false}`
sets both consents of the running replica; they end with it. Both expected values are those of `GET …/replica`
(`operation`, `automation.revision`): a request that arrives after another decision, a halt or another replica
is refused with 409.
Cloudflare then starts the switchover you could start, which loses no acknowledged write, and never a
failover. `GET …/replica` shows the consents and why the automation halted.

- **`maintenance`: a handover window.** `POST /v1/nodes/{id}/handover` with
  `{"expected_node_uid":"<uid>","previous_handover":null,"not_before":"<time>","not_after":"<time>"}` hands over the databases that
  the node leads and that consented, one at a time. The window lasts 20 minutes to 24 hours.
  `previous_handover` is the `operation` that `GET` shows, null when the node never had a handover: a request
  that is repeated answers with the handover it scheduled, and opens no second one, also after that was
  cancelled. `GET` shows each database and what it waits for. `DELETE /v1/nodes/{id}/handover/{operation}`
  cancels that one, and a switchover that already runs ends by itself.
  `done` means that no consenting database is left on the node. Under `remaining` it counts what you still
  do before the maintenance cycle: databases without the consent, standbys to remove, and databases
  without a replica, which the cycle takes down.
- **`pressure`: the region's action thresholds.** It needs a `capacity_alert_policy` with action
  thresholds. When the primary's node stays above one of them and the standby's node is below all, one
  database is handed over, if both nodes still measure exactly that when the switchover is written; the next only after the pressure has lasted its whole persistence again.

Neither ends a session for a busy database: one with an open transaction is asked again every 5
minutes, and one that is never idle is not handed over. Switch it over by hand in a quiet moment.
After a handover the database has no standby. Start a new replica and consent again.

**`control_cron_step_failing` with `replica_automation_halted`**: a switchover was given up, and
Cloudflare starts no further one for this replica. The primary serves, unless the replica is in
`promoting` or `withdrawing` (table below). `automation.halted` in `GET …/replica` is the reason. Correct the cause
and set the consents again. A handover that stopped is not resumed: schedule a new one.

### When something fails

**The primary's node fails.** Cloudflare decides nothing here, whatever the consents say. A silent node is not a proof: look at the provider's status first.
Declare the node lost as [above](#lost-node). That alone promotes nothing. For each of its databases with
a `synchronous` replica, choose:

- `POST …/replica/failover` with `{"accept_unconfirmed_commits":true}`. The standby takes over once the
  provider confirms the power-off. It has every commit that waited for it. It may lack one that did not
  wait: of a session, role or database with `synchronous_commit` below `on`, or one whose wait was
  cancelled.
- A [restore from the archive](#lost-node), which ends at the last WAL that reached R2.

A replica in any other status cannot fail over, because its standby may lack more: restore the database
from its archive. A failover is also for a primary whose node still answers but cannot serve the database.
While the primary serves, use the switchover, which loses nothing.

**`control_cron_step_failing` with `replica_<status>_stuck`** means that a replica has been in that
status for more than 10 minutes:

| Status | What it waits for |
| --- | --- |
| `arming`, `degraded` | the standby's stream or its base backup; the database runs without a failover |
| `switching` | the primary's proven sleep; it is given up by itself |
| `synchronous` | your decision: the primary's node is declared lost, and the database is down until a failover or a restore |
| `fencing` | proof that the primary is stopped: its node's report, or the power-off of a lost node. The database is down. If the node does not answer, declare it lost |
| `promoting` | the standby. The database is down. After a switchover `DELETE` takes it back; after a failover look at the standby's node |
| `withdrawing` | proof that the standby is stopped; then the primary serves again |

Never start either PostgreSQL by hand, and never change the row in D1: it is what keeps two nodes from
writing. Before a node goes back to a release from before replication, remove its replicas.

## Looking at a node

A node has no shell and opens no port, so an administrator asks its agent to read one thing and
send it back over the link. The probes only read: each is a fixed command (no shell) or a read of
fixed files, built by the agent, and a request names the probe and three integers, never a
command, a path or a unit. Asking needs an `admin` API key; an `admin_read` key reads the answers; any
other key is told 404.

Do not ask a node whose agent is older than the build with probes (SEC-09). It refuses a desired
page that carries a request, and takes no order from a full pull (maintenance, move, fence, a
release, the one that would update it) until the request expires, ten minutes later.

1. `POST /v1/nodes/{id}/diagnostics` with `{"probe":"<name>"}` and, for `journal` and `kernel`,
   `"boot"` (0 this boot, -1 the one before; default 0), `"since_seconds"` (60 to 86400; default
   3600; `journal` only) and `"lines"` (1 to 2000; default 200). It answers `202` with a
   `diagnostic_id`, records your key, and tells the node to pull its desired page, which lists
   the request.
2. `GET /v1/nodes/{id}/diagnostics/{diagnostic_id}` is `requested` until the node's result
   arrives, `received` with the result in `body`, and `expired` after ten minutes without one.
   A node answers within two pulls of its page; a node that is stale, fenced or off answers
   nothing, and the request expires. A reboot has its own record: the boot report, listed at
   `GET /v1/nodes/{id}/diagnostics` and read with its journal lines at the `diagnostic_id` path above.

| Probe          | What the agent runs                                                                                                                                                          | What it shows                                                            |
| -------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------ |
| `journal`      | `journalctl --no-pager --output=json --boot=<boot> --since=-<s>s --lines=<n>` for `pgcf-agent`, `pgcf-gateway`, `pgcf-cloudflared`, `systemd-networkd`, `ssh`, PID 1 and the kernel | the entries of the boot report, for this boot or the one before          |
| `kernel`       | `journalctl --no-pager --output=json -k --boot=<boot> --lines=<n>`                                                                                                           | the kernel's lines (out of memory kills, I/O errors, thin pool warnings) |
| `boots`        | `journalctl --list-boots --no-pager`                                                                                                                                         | the boots the journal holds, and so whether a reboot happened            |
| `failed_units` | `systemctl --failed --no-legend --plain`                                                                                                                                     | the units that failed                                                    |
| `sockets`      | `systemctl list-sockets --all --no-legend --plain`                                                                                                                           | the socket units                                                         |
| `listeners`    | `ss --listening --numeric --tcp --udp --unix --no-header`                                                                                                                    | what listens                                                             |
| `pressure`     | `/proc/pressure/{cpu,memory,io}`, `/proc/meminfo`, `/proc/loadavg` and the total CPU line of `/proc/stat`                                                                    | stalls, memory and load                                                  |
| `pool`         | `lvs --reportformat json -o lv_name,lv_attr,data_percent,metadata_percent pgcf/pgcf_thinpool`                                                                                | the thin pool's data and metadata fill                                   |

`journal` and `kernel` answer with `entries`, every other probe with `text`. `status` is `failed`
when a command ended with a status other than 0, did not end in 30 seconds, or a file could not
be read; `text` then holds the status and what the command printed, but of `journal` and `kernel`
only the status and stderr, never the lines they printed before they failed (a node that has not
rebooted answers `journal` or `kernel` with `boot` -1 as failed: `No journal boot entry found`;
a damaged journal file fails them with `Failed to iterate through journal`).

- **Loopback only.** `listeners` shows TCP listeners on loopback only (the gateway and
  cloudflared's metrics) and Unix sockets. A TCP or UDP socket on another address is an incident.
  `/run/ssh-unix-local/socket` must not be listed there, nor `sshd-unix-local` or `sshd-vsock` in
  `sockets`: the image masks the ssh generator that would bind sshd to them.
- **Volumes.** A database's volume is mounted in the agent's own mount namespace and in its
  unit's, never in PID 1's: from a shell `findmnt`, `df`, `fstrim`, `resize2fs` and `ls
  /var/lib/pgcf/db/<id>` see no volume. Run a command in the agent's namespace with `nsenter
  --target "$(systemctl show --property=MainPID --value pgcf-agent.service)" --mount -- <command>`,
  and `pgcf-agent check` the same way (it refuses to run in PID 1's namespace). `e2fsck` refuses a
  volume that a unit or a job still holds open, and so does `lvremove`; the agent's own unmount
  mounts the volume again and answers `Busy` while one holds it, and after an agent restart, which
  ends the agent's own mounts, it answers `Busy` for a volume that only a unit holds, and refuses
  to make or mount the next generation of that database (`OtherGeneration`). Never write into the
  volume of a database that runs.
- **Limits.** A node sends a result of at most 1 MiB, or a boot report of at most 1 MiB, and the
  oldest entries, or the end of a text (marked `[truncated]`), go first. The API stores at most 64
  KiB of either, measured as the `INSERT` statement that a backup of the control database writes
  for the row (D1 cannot import a statement above 100,000 bytes, so a larger row would make every
  later backup impossible to restore): what does not fit is cut again, the oldest entries first
  (a text keeps its beginning), and the stored `body` of a probe or `report` of a boot report then
  says `"truncated": true` and `"dropped_entries"`, the number of entries left out (0 when only the
  end of a text was cut). What was left out cannot be read through a probe: `journal` answers with
  the newest `lines` entries of the last `since_seconds` seconds of the boot, `kernel` with the
  newest `lines` of the boot, and the other probes with a text that ignores both numbers, and a
  probe has no upper time bound. A request with fewer `lines` or a shorter `since_seconds` therefore
  returns a subset of the entries the API kept, never the older ones it dropped; it only makes the
  answer fit whole, and a report or result that fits has neither field. The lines of a database's unit (`pgcf-pg@…`) or of a backup job
  (`pgcf-job-…`), and the lines PID 1 writes about them, are never sent; in a text, every line
  that names one is left out. A kernel line that names a database's cgroup, such as an out of
  memory kill, is kept: it holds the database's identifier and nothing of its data. A node's page
  lists at most eight open requests at a time, the oldest first; later ones wait behind them and
  may expire unanswered. The agent runs each once and keeps the identifiers of the last 64.
- **Audit.** The row of the request (`node_diagnostic_requests`) holds the key that asked and
  the time; the agent logs `probe_answered` with the probe's name. Requests and results are kept
  for 30 days, and deleted by the next request for a probe after that.

## Control plane

Keep a D1 export, the deployment source, private Worker binding configuration and Worker secret
values (including the R2 parent key and the routing keyrings) together in an encrypted operator
backup. Cloudflare cannot return previously issued secret values. Keep the decryption key outside
the repository and an independent copy outside the machine that created it.

After control loss, restore the export into a separate D1 database, check SQLite integrity and
foreign keys, and verify region, node and credential identity before switching Worker bindings.
A node's key lives on the node and its public key in D1, so a restored D1 recognises the nodes
without a reinstall; restore the secret values unchanged. If nodes were lost as well, recover
PostgreSQL through R2 into separate targets. Validate SQL and routing before opening traffic.

Open a daily D1 artifact with the
[restore drill](infrastructure-backups.md#restore-drill): `scripts/operations/restore-infrastructure-backup.ts`
verifies and decrypts it with the offline keyring and imports it into a new, empty D1 database.
Use the same command for the separate D1 database this section calls for; switching the Worker
bindings stays a separate step that needs the operator's explicit authorization. The drill has
passed on the nightly artifact of 2026-10-21 (24 chunks, no foreign key violation, the counts of the
live database).

A restored export is the control database as it was when the export was taken: every write since is
gone, including databases created, deletions, resizes, storage generations, API keys, approvals,
enrollments and usage. It is for control loss, not for undoing a migration; the rollback of a
migration is a forward migration
([migration `0082`](infrastructure-backups.md#rolling-back-below-migration-0082)).

## Integrator migration

Operator acceptance and customer migration are separate; moving existing databases from another
provider is the integrator's task. Keep the source databases in service until a reviewed
per-database cutover is accepted. Inventory roles, extensions, data/sequences, clients/pooling and
capacity in the integrator's repository, then stop source writes for the actual transfer. Verify
target contents, nonsuperuser roles and TLS through Cloudflare, plus a completed target base backup
and archived WAL, before changing application connections. Retain the source through acceptance;
after target writes, a rollback must reconcile them rather than point clients at stale data. Keep
adapter changes and customer prices outside this generic service.

## Thin storage admission and recovery

Every database lives on its own thin LVM volume of the node's one thin pool (plan 4.3). The pool is
created at full size at first boot and does not grow.

- **Room.** A node refuses a create, restore, wake and start when its own room rule fails: a pool
  sample no older than the policy's `sample_max_age_seconds`, free data of at least the policy's
  `reserve_bytes` and metadata below `metadata_no_room_percent`. The refusal is `57P03` with the
  DETAIL "storage"; running databases keep running. Cloudflare places no new database or restore on
  a node whose pool is at 80 % of its data or 50 % of its metadata, whose sold storage reached
  150 % of its data (counting the smallest size class on offer as sold), or that holds 1,000
  volumes, the largest count Stage 1 measured (`regional_node_pool_closed`, which fires when
  no node of the region takes the smallest size class, for the pool, the RAM or the CPU; the bound counts sleeping databases too and is no policy field: only
  a measurement at a higher count raises it). Sold sizes do not reserve space. `thin_storage_blocked` fires when the pool has no room. Free space by deleting
  databases on the node.
- **A full pool.** Writes fail at once (`--errorwhenfull y`) and no commit is acknowledged without
  durable WAL. ext4 on the affected volumes then aborts its journal and remounts read-only, so
  those databases stop. Once space is back above the reserve, the agent recovers each affected
  database itself: it stops the unit, unmounts the volume, repairs it with `e2fsck -p`, mounts it
  again and wakes the database through admission; PostgreSQL runs crash recovery from its durable
  WAL, and every acknowledged commit survives. A volume it cannot repair (`e2fsck` refuses) needs an
  operator. Running writers are never stopped for storage. A pool whose metadata is full is
  read-only, not full of data: give it more with `lvextend --poolmetadatasize +<size>` on the
  thin pool (the volume group needs free extents), which brings it back to read-write online. The
  volumes of the databases that sleep were tagged suspect meanwhile; once the pool takes writes
  with room again the agent repairs them in the background without starting the databases, and a
  wake that comes first repairs its volume and starts, so no wake is refused for the tag. A volume
  the repair is refused (`e2fsck` refuses, a job holds it) goes through the recovery above at its
  next wake.
- **A full volume.** A tenant can exhaust its volume's bytes or inodes, including WAL retained
  during an R2 outage. Space and inode warnings fire at 80 % and critical alerts at 90 %. The
  supported recovery is an explicit storage increase through `PUT /v1/databases/{id}/resources`
  or a larger size class. New filesystems have no root-only reserve or project quota; arbitrary
  `DELETE`, `VACUUM` and `TRUNCATE` at full are not guaranteed. The node applies the grow before
  attempting PostgreSQL recovery, preserves the unproven state, then archives and proves recovery
  before admitting clients. The operation succeeds only after the measured filesystem reaches
  the requested volume size less its 4 MiB end gap. Missing or undersized observations cannot
  complete it; a 20-minute timeout reports `filesystem_not_grown` while reconciliation continues.
  The earlier ext4 layout needs an offline grow: a running writer first completes the normal
  sleep proof, and the agent verifies that no unit or job still holds the filesystem before
  `e2fsck -p -f` and `resize2fs`. Failed checks leave the volume suspect for recovery. Never force
  an unmount, reformat an existing volume, or replay an uncertain application write. Nothing
  extends a volume without an explicit request.

- **A delete that does not finish.** The node reports a database `deleted` only when its unit,
  its volumes, its user and its files are gone. A step that fails is a `node_event` line in
  Workers Logs, `delete_incomplete`, with the `step` (`unit`, `inventory`, `volume`,
  `socket_directory`, `account`, `state`), its `class` and the `seconds` the delete has been
  failing, and is tried again after 1 s, doubling to 30 s, for as long as it takes. The delete
  operation stays `pending` or `running` until the node confirms cleanup; an accepted deletion
  cannot be cancelled and has no operation timeout. The operator is told independently:
  `database_delete_incomplete` fires when a database
  deleted more than 10 minutes ago is still on its node's page (not reported `deleted`, or a volume
  of it still reported by the node, which is also what an agent that did not run the whole delete
  leaves) and ends when the node has reported it `deleted` and names no volume of it. A node marked
  lost is ignored: nothing there can finish. A
  `volume` step with `storage_busy` and an `account` step mean that something still holds the
  volume or runs as the database's user, most likely a job of the database (`systemctl
  list-units 'pgcf-job-*'`, a base backup or a WAL upload); the delete goes on when it ends. A
  `unit` step means the clean stop and the kill both failed, and nothing is removed under a unit
  that may still run. Cloudflare lists a deleted database on its node's page for as long as the
  node's volume report (every 60 s) names a volume of it, so a volume that an earlier agent left
  behind is found and removed by the agent that reads the page, with no hand step. A slot unit
  that ended `failed` is taken back to `inactive` at its stop and when the agent starts.

Thin physical allocation metrics stay null until a real measurement exists; neither a logical
quota nor zero stands in for an unknown measurement. The agent's full-pool and full-volume recovery
is tested against lab volumes; the live test (Stage 5.5 of the ULTRA plan) has not run yet.

## The thin pool does not activate

A node that was reset hard (a power cut, a Contabo `stop`, a host failure) can come back with its
thin pool `pgcf/pgcf_thinpool` inactive and every database on it down. lvm2 runs `thin_check -q` on
the pool's metadata when it activates the pool and refuses the pool when the check ends with a
status other than 0. EU1 was down for 27 minutes in this state (2026-10-23): one leaked data block,
`thin_check` status 64, `vgchange --activate y pgcf` status 5, and the agent restarted 798 times.

**What the agent repairs by itself.** A leaked block is a data block that the space map counts as
used and no mapping uses: free space lost, no data lost. When `vgchange` is refused, the agent
(`Storage::open`)

1. deactivates a part of the pool that is active on its own (`pgcf_thinpool_tmeta` or
   `pgcf_thinpool_tdata`, which an inspection leaves active and which keeps lvm2 from activating
   the pool) and activates again; the event is `thin_pool_parts_released`;
2. otherwise, or when that activation is refused too, activates once more with `--auto-repair`
   added to the check options the host has (`thin_check_options=["-q","--auto-repair"]`); the
   event is `thin_pool_repair_activation`.

`thin_check --auto-repair` is documented as "automatically repair any trivial issues found with the
metadata, currently only fixes metadata leaks": it rewrites the data space map after it read the
mapping trees without an error. When a tree or a checksum is wrong it writes nothing (lab: the
metadata is the same bytes afterwards) and the activation is refused as before. The agent never runs
`thin_repair` or `lvconvert --repair`: what becomes of a pool whose trees are wrong is the
operator's decision.

**Recognising the case the agent does not repair.** All of these hold:

- the node's journal (`journalctl -u pgcf-agent`, or the boot report once the node links again)
  says `agent_failed` with the class `vgchange_exit_5`, and the agent starts again about every six
  seconds (a start that fails waits five seconds before it ends, so that a node does not run the
  failing commands ten times a second; `systemctl show -p NRestarts pgcf-agent` keeps rising);
- the node is stale: `regional_node_stale` fires, its newest sample in
  `/v1/operational-health?scope=nodes` is older than 180 seconds, and its region is no longer
  listed to integrators as accepting placement;
- `lvs -a -o lv_name,lv_attr pgcf` shows the pool inactive (`twi---tz--`, no `a` in the fifth
  place), and no database is running;
- `thin_check` of the pool's metadata (below) ends with 64 and a message about a tree or a
  checksum, for example `mapping top-level: node error: checksum error`. Status 64 alone cannot
  tell a leak from damage: thin-provisioning-tools 1.1.0 ends with 64 for every error, also for an
  input that does not exist. Read the text. "N data blocks have leaked" and "data space map
  contains leaks" are the leak the agent repairs; anything else is damage.

**What to do.** Through the operator shell, which is off by default:

1. **Stop the agent first**, and only the agent: `systemctl stop pgcf-agent`. Leave
   `pgcf-mounts.service` running; it holds the volumes' mount namespace and stopping it unmounts
   them. Every start of the agent deactivates a part of the pool that it finds active and tries to
   activate the pool, so a running agent takes away the device an inspection is reading, and on
   damaged metadata repeats an activation that is refused. Do this before any inspection or repair,
   and do not start the agent again until step 4 passes.
2. Read the metadata without changing it. The component is activated read-only on its own, and
   must be deactivated again before anything activates the pool: a part left active makes
   `vgchange` refuse with "Activation of logical volume ... is prohibited while logical volume
   ..._tmeta is active".

   ```sh
   lvchange --activate y --yes pgcf/pgcf_thinpool_tmeta
   thin_check /dev/mapper/pgcf-pgcf_thinpool_tmeta; echo "status $?"
   lvchange --activate n pgcf/pgcf_thinpool_tmeta
   ```

3. A leak only: activate the pool as the agent would,
   `vgchange --activate y --config 'global{thin_check_options=["-q","--auto-repair"]}' pgcf`.
   Damage: stop here. Do not activate, repair or write; nothing on the node repairs a pool whose
   trees are wrong, and the databases of the node are restored from their R2 archives to another
   node, as for a [lost node](#lost-node) (which is declared by the operator, never from staleness
   alone).
4. Validate before the agent starts again: the pool is active (`lvs -a -o lv_name,lv_attr pgcf`
   shows `twi-aotz--` and the volumes `Vwi-a-tz--`), and a plain deactivation and activation
   (`vgchange --activate n pgcf`, then `vgchange --activate y pgcf`) both end with 0, which is
   lvm2's own `thin_check -q` passing without the repair option.
5. `systemctl start pgcf-agent`. The agent says `agent_started`, the node reports again within a
   minute, `regional_node_stale` clears and the region is listed again. The databases that ran when
   the node was reset are unproven (plan 7.10): the agent starts each one, lets PostgreSQL recover
   from its WAL and puts it to sleep with a proof, which for many of them at once waits on the WAL
   uploads (2026-10-23: 68 databases, until about 13:30), and a wake of a database that is not
   proven yet is refused with `unproven` until then.

## Software releases

Two things on a node change apart from each other (plan 9.3). **Software** is the four binaries and the
host files: a release brings them to a running node without a reboot, and databases and client sessions
stay. **The operating system** is the kernel and the Debian packages of the release's package lock: only
a [maintenance cycle](#node-maintenance-cycle) changes them.

Every push to `main` therefore builds, boots and signs one release for each supported package lock. They
hold the same binaries and host files:

| Lock | Release | For |
| --- | --- | --- |
| `infra/node-image/packages.lock.json` | `sha-<commit>` | New nodes, and nodes that run this lock |
| `infra/node-image/retained-locks/<lock>.json` | `sha-<commit>-os-<lock>` | Nodes that still run that lock |

`<commit>` and `<lock>` are the first 12 hex digits of the commit and of the lock file's sha256. The
refresh of the lock keeps the lock it replaces in `retained-locks`. Remove a retained lock as soon as no
node runs it (`GET /v1/nodes`, `os.packages_sha256`): each one is another image build and boot test of
every commit, and CI refuses more than four.

**Roll a commit out.** The API key is an `admin` key; the tool reads it from `PGCF_API_KEY` and the API's
address from `PGCF_API_URL`.

1. Register every release of the commit ([node image README](../../infra/node-image/README.md#registering-a-release)),
   and add each id to the three `NATIVE_*_RELEASE_IDS` variables of the API Worker, the ones with `-os-`
   too. The API refuses the assignment of a release that is not listed in a region that uses those formats.
2. `node scripts/operations/rollout-release.ts plan --commit <40 digits>` reads each node and says which
   release fits it and what it changes there. It changes nothing.
3. `node scripts/operations/rollout-release.ts apply --commit <40 digits> --node <id>` gives one node its
   release (`PUT /v1/nodes/{id}/release-assignment`), waits until the node runs it with its host files,
   and watches it for a minute. A node that does not come to run it within 10 minutes, or that rebooted
   or has another kernel or other packages, gets its former release again and the tool stops. Name more
   nodes to do them one after the other.
4. `node scripts/operations/rollout-release.ts follow --commit <40 digits> --region <id>` when every node
   of the region runs the commit: the region's release, which a new node installs, becomes
   `sha-<commit>`, and the nodes that were given exactly that release follow the region again. A node on
   a retained lock keeps its own release until its maintenance cycle.

**What the API refuses with 409.** Each condition is part of the write, so nothing slips in between a
check and the assignment.

- A release whose kernel or packages are not the ones the node runs, unless the request states
  `"os_change": true`. For a region that is asked of every node that follows it, by what the node last
  reported, whatever the region held before.
- Any release for a node whose maintenance cycle is open, unless the request for that node states
  `"during_maintenance": true`. A region with such a node takes no release at all until the cycle ends;
  a node with a release of its own does not count.
- A return to the region (`release_id` null) when the region's release is not the
  `expected_region_release_id` that the request has to state.

The tool never states a consent. So a release with another package lock cannot take the qualification
for the 500 MB class from a healthy node by accident. While a node changes from one release to the next,
the region stays open to that class if both are listed and both fit the kernel and packages it runs.

**What the tool does about surprises.** It checks every node before the first write, and each node again
right before its own. If the assignment, the release, the boot, the kernel or the packages differ from
the first check, it stops without a write. When the answer to a write is lost, it sends the same request
with the same idempotency key again, up to four times, and then reads the assignment: the next revision
with the release asked for means that the write was done. If it cannot tell, it says so and stops, also
without going back, because the request may still arrive. Read `GET
/v1/nodes/{id}/release-assignment` after a minute and decide from its `revision` and `release_id`.

**Client sessions.** The agent restarts for every release; sessions, databases and WAL archiving go on. A
gateway whose binary changed goes on serving, for as long as it takes: the agent cannot know for certain
that no client is connected at the moment of a restart, so it never restarts the gateway for a release.
The node's journal has `gateway_switch_waits`. The next maintenance cycle restarts the gateway once every
database sleeps (`gateway_switched`), and so does a boot. The agents of releases before this one restarted
the gateway at once, which closes idle sessions with 1012 and gives busy ones ten seconds. The tool stops
at a release with another gateway unless `--allow-gateway-change` is given: give it only for a node whose
agent already has this behaviour. It also stops at a changed host file that restarts a unit unless
`--allow-unit-restarts` is given: such a unit (the Tunnel, the gateway) restarts at once.

**Go back.** A node that fails its trial is given the release it ran before by its name, also when it
followed its region, because the region may have moved on; `follow` lets it follow the region again. Later,
run `plan` and `apply` with the commit the node ran before; its release is still registered and the node
still has its binaries. By hand: `GET /v1/nodes/{id}/release-assignment`, then `PUT` it with
`expected_node_uid`, the `revision` it answered as `expected_revision`, and the former `release_id`. The
limits of an older agent are in the [agent's README](../../apps/node-agent/README.md) ("Rolling back to an
earlier release").

**Before the API goes back.** An API Worker from before migration `0104` does not know the releases of
single nodes and serves every node its region's release. Before such a rollback, `GET
/v1/nodes/{id}/release-assignment` of every node must say `release_id` null, or its region's release must
be the one the node runs. Otherwise the node changes its software at its next page, and a region with a
release of another package lock is closed to the 500 MB class.

## Node maintenance cycle

The cycle installs the packages that a release pins (a newer Debian snapshot, a kernel update) on
one node and reboots it if needed (plan 9.3). Run it one node at a time, in an announced window,
with the owner's go for a reboot. Starting a cycle requires an `admin` API key; an `admin_read` key reads its state.

Software does not need the cycle: it reaches the node ahead of it in the release of the lock the node
runs ([software releases](#software-releases)). Bring the node to the commit's software that way first,
so that the cycle changes the packages alone.

A release whose package lock or kernel differs from what the node runs needs `"os_change": true` in its
assignment. State it only when the cycle follows. From the assignment until the cycle is done, `GET
/v1/nodes/{id}` says `os_converged` false. New databases of the 500 MB class and whatever else needs a
qualified node keep working in this time when the API's `NATIVE_*_RELEASE_IDS` also list the release of
the same commit with the lock the node still runs. Without one the region refuses them with 409
(`not_ready`): a new database, a resize or a restore with a volume that is not a whole number of GiB, a
role with `membership_options`, a managed extension and a move to cold storage. Databases that exist
keep working. If the cycle cannot follow, assign the previous release again.

The current agent stages the release's verified `.deb` files under their canonical APT cache
names in its private maintenance directory. It uses that directory as the archive cache and
keeps `--no-download` enabled for installation.

1. Register the release (`PUT /v1/fleet/releases/{id}`) and assign it to the node (`PUT
   /v1/nodes/{id}/release-assignment` with `"os_change": true`), or to its region (`PUT
   /v1/regions/{id}/release`) when no other node of the region follows it. Wait until `GET /v1/nodes/{id}/release` says `converged`:
   the node installs the packages with the agent of the release, and the route refuses a node
   that runs another release with 409.
2. Verify the node's UID, then submit `POST /v1/nodes/{id}/maintenance` with a persistent
   `Idempotency-Key` and `{"expected_node_uid":"<verified UID>"}`. It answers 202 with the
   operation and a `Location`. Placement on the node is closed, and the node holds new wakes
   with `57P03`, puts every awake database to sleep with the proof, installs the packages of the
   lock and reboots if the kernel or core libraries changed (the release's host files are not
   part of the cycle: they are written when the release is assigned, users and directories
   included, [changing a unit without a new image](operator-installation.md#changing-a-unit-or-a-configuration-file-no-new-image)).
   Without a reboot it restarts cloudflared if that package changed.
   It purges the installed packages the
   lock no longer names (never a kernel image, an essential or protected package) when nothing
   needs a reboot, or, after a reboot, in the cycle it runs for the open order once it is up; then
   it makes sure that the Tunnel is up, runs its check and reports. Repeating the request while the
   cycle is open returns the same operation. Assign no other release and do not restart the node
   from the provider's panel meanwhile: the agent restarts for a new release, which ends an apt that
   is running. Until the cycle ends the capacity cron buys no node in the region at all, whatever
   the shortage: `GET /v1/regions/{id}/capacity-decision` says `maintenance`. A `failed` cycle
   leaves placement closed and the cron buys again, as it does for any closed node.
3. Poll `GET /v1/nodes/{id}/maintenance/{operation}`. `open` becomes `done` or `failed`; a
   `failed` cycle names the class of the failure in `result_reason` (such as `power_busy`,
   `power_archive` or `power_outbox` for a database that did not sleep with the proof; `power_outbox` means its
   data events were not delivered within 10 seconds, see [data events](operator-installation.md#data-events-release-order-and-rollback); `release_missing`,
   `release_signature_missing` or `release_signature_invalid` for a release the node does not trust
   (its agent checks the release key's signature before it reads the lock and reports the event
   `release_refused`; [release-signing.md](release-signing.md)), `signature_not_read`,
   `lock_not_read`, `package_not_read`, `packages_not_read`, `packages_not_installed`,
   `reboot_failed` or `check_failed`; `packages_not_installed` also names a purge that dpkg
   refused, `check_failed` also a Tunnel that is not up).
4. `done` reopens placement, if this cycle closed it (`placement_closed_at` is not null). A
   placement that an operator closed before or during the cycle stays closed: open it with
   `PUT /v1/nodes/{id}/database-placement`. Either way the API hints the node when it records
   the result, and the node serves wakes again as soon as it has pulled its page; if the hint is
   lost, at its next full pull, within 60 s.
5. After `failed`, placement stays closed and the node serves wakes again; its databases are
   asleep. Read the node's events and logs, fix the cause, and submit the request again with a
   new key: the new cycle takes over the closure the failed one left, so that its `done`
   reopens placement. `signature_not_read`, `lock_not_read` and `package_not_read` are a failed
   download: submit again. After `packages_not_installed` look at `dpkg --audit` and
   `/var/log/dpkg.log` in the operator shell and finish with `dpkg --configure -a` first; if that
   installed cloudflared, restart `pgcf-cloudflared.service` too, because the next cycle finds nothing
   to install.
6. Once apt has installed a kernel, only go forward. A cycle to the previous release reboots the node
   and ends `done`, but the previous kernel image is still installed, so apt does not install it
   again: the node boots the newer kernel and never says `os_converged`.

A lost or fenced node is refused with 409. A node that loses its link in the middle of the cycle
keeps the order open until its agent answers after the reboot; staleness alone never declares it
lost (plan 9.4). An order that stays open although the node reports again waits for the node's
credentials: the agent applies them before it takes the order, and that includes a Tunnel that has to
come up. Such a node still answers [probes](#looking-at-a-node) and takes a release with its host
files, both over the agent's own link and not through the Tunnel, each within a few minutes. Read the
lines of `pgcf-cloudflared.service` in the journal and repair its unit with a release that has the
same package lock; no apt is running in this state, so step 2 does not forbid the assignment, which
has to state `"during_maintenance": true` (read in the code, not exercised). Debian keeps the previous kernel; a bad kernel is recovered from the
boot menu over VNC or with a one-shot GRUB entry (plan 9.3).

## The agent does not come back after a release

A node that took a release and then stops reporting (no sample, no link, wakes not answered) may
have an agent that cannot start. Nothing on the node restarts it for good: `pgcf-agent.service`
has `Restart=always`, `RestartSec=100ms` and `StartLimitIntervalSec=0`, so systemd starts it again
100 ms after it ended (a start that fails waits five seconds in the agent first), and with no agent
there is no link, no wake and no WAL archiving (the archive socket is the agent's).
Two causes are known, and both are a release that broke a rule of the
[node image README](../../infra/node-image/README.md#changing-a-unit-or-a-configuration-file-without-a-new-image):
the new `pgcf-agent.service` cannot start (a path, a user, a directory, a package of the new lock
that the maintenance cycle has not installed yet), or the new binary needs a unit it has not got
(the binary is switched first and starts under the unit of the release before).

1. Look at the node first ([below](#looking-at-a-node)) and confirm that the newest sample is old
   and the node is not lost: a node that is merely slow is not this. Do not mark it lost.
2. The agent's new unit is not in `/usr/lib/systemd/system` yet: the agent writes it to
   `/run/systemd/system` and moves it to its place only after the agent that runs it has read its
   first page. So the unit of the image is the last good one, and a restart restores it. With the
   operator shell on (it is off by default): `rm -f /run/systemd/system/pgcf-agent.service`,
   `systemctl daemon-reload`, `systemctl restart pgcf-agent`.
3. Without a shell, restart the instance from the Contabo panel or its API: a restart, never a
   reinstall (the volumes stay). A boot empties `/run`, so the node runs the unit of the image.
4. The restarted agent reads the page of its release, which is the one that broke the
   node, and writes the new unit to `/run` again. Before the restart, assign the node the
   release it had before (`PUT /v1/nodes/{id}/release-assignment`), so that the page the agent reads is
   that release's: the agent installs its binaries and writes its files, and the node is back on
   what it had. A release that could not start must not stay assigned.
5. Fix the release (a unit that starts under the previous one, or two releases) and register it
   again; check `GET /v1/nodes/{id}` for `os_converged` and the event `agent_unit_promoted`.

An agent that runs and does not link says why in the node's journal: `link_not_started` with a class,
at most a minute apart. A running tunnel (`healthy` in Cloudflare) with an old newest sample is this
case and not a lost node. On 2026-12-22 US1 said `the_image_has_no_version` for 17 hours: its
maintenance cycle had updated `base-files`, which took `IMAGE_VERSION` out of
`/usr/lib/os-release`. An agent up to `sha-6bec1de42467` asks for that line at every start. On such a
node append `IMAGE_VERSION="<release the node was installed with>"` to the file with the operator
shell, and the agent links within a minute. Assign such a node a later release before its next
maintenance cycle.
