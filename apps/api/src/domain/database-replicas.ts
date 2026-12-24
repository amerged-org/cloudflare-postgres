// SPDX-License-Identifier: Apache-2.0
import {
  archiveDestinationPath,
  DatabaseId,
  NODE_STALE_MS,
  NodeId,
  newOperationId,
  ProvenSleepRecord,
  type ArchiveCredentialReference,
  type DatabaseReplication,
  type NodeDatabaseObservation,
  type NodeObservationReport,
} from "@pgcf/contracts";
import {
  parseRouteKeyring,
  REPLICATION_GRANT_LIFETIME_SECONDS,
  REPLICATION_PATH,
  signReplicationGrant,
} from "@pgcf/contracts/route-token-core";
import { ApiError } from "../api-error.ts";
import type { Env } from "../env.ts";
import { withAdmissionMutation } from "./admission-mutations.ts";
import { archiveBucket } from "./archive-bucket.ts";
import {
  ensureArchiveCredential,
  STANDBY_ON_NODE,
} from "./archive-credentials.ts";
import { targetOpen } from "./database-moves.ts";
import { supersededStatement } from "./lifecycle-orders.ts";
import {
  combineNativeGuard,
  replicationNativeGuard,
} from "./native-capabilities.ts";
import { hintNode } from "./node-hints.ts";
import { powerTransitionStatements } from "./power-transition.ts";
import {
  effectiveSleepAfterSql,
  isConstraintError,
  type DatabaseRow,
} from "./rows.ts";

/**
 * Replication inside a region (ULTRA plan 9.11): a standby of one database on another node, which
 * takes over when D1 says so. An administrator turns it on for one database, and starts each
 * failover. A switchover is started by an administrator, or by Cloudflare where one consented to it
 * (`replica-automation.ts`): it is the same switchover, with the same proof.
 *
 * D1 alone decides who may be promoted. The row's status and epoch are that decision, each step is
 * a compare-and-set on both, and the triggers of migration 0105 refuse any other order of them:
 *
 * - The primary's commits wait for nobody only while no turn is possible. `synchronous`, the one
 *   status a turn starts from, is reached only when the primary confirms at the row's epoch that
 *   its commits wait for the standby. It is left by withdrawing the right to promote first, in the
 *   write that raises the epoch; only the page after it frees the primary.
 * - The standby is promoted only with proof that the primary is stopped: its proven sleep, held by
 *   the open order of this turn (switchover), its node's own report that it retired the storage
 *   generation, or the provider's word that the node is powered off (failover). A node that is
 *   silent proves nothing.
 * - Whatever is not proven waits. A primary cut off from its standby and from Cloudflare blocks its
 *   commits; a promotion that does not finish leaves the database down and says so.
 *
 * A switchover loses nothing: the standby holds the primary's proven last record. A failover has no
 * such record, and PostgreSQL lets every session decide whether its commits wait
 * (`synchronous_commit`) and acknowledges a commit whose wait is cancelled. Cloudflare cannot see
 * either, so it claims no protection, and a failover needs an administrator who accepts it.
 */
const STATUSES = [
  "building",
  "arming",
  "synchronous",
  "degraded",
  "switching",
  "fencing",
  "promoting",
  "withdrawing",
  "removing",
  "promoted",
  "removed",
  "failed",
] as const;
export type ReplicaStatus = (typeof STATUSES)[number];
export const REPLICA_STATUSES = STATUSES;

/** What a node said last of its part. */
interface Said {
  state: NodeDatabaseObservation["state"];
  generation: number;
  error: string | null;
  replication: NodeDatabaseObservation["replication"] | null;
  proven_sleep: NodeDatabaseObservation["proven_sleep"];
  backup: NodeDatabaseObservation["backup"];
  /** Absent from what was stored before Cloudflare started any switchover itself. */
  archive_failing_since?: string | null;
}
export interface ReplicaRow {
  operation: string;
  database_id: string;
  project_id: string;
  region_id: string;
  primary_node_id: string;
  primary_storage_generation: number;
  primary_archive_path: string;
  backup_id: string;
  standby_node_id: string;
  storage_generation: number;
  archive_path: string;
  status: ReplicaStatus;
  epoch: number;
  turn: string | null;
  turn_kind: "switchover" | "failover" | null;
  end_json: string | null;
  failure: string | null;
  primary_json: string | null;
  primary_at: string | null;
  standby_json: string | null;
  standby_at: string | null;
  status_since: string;
  created_at: string;
  completed_at: string | null;
  source_removed_at: string | null;
  automatic_maintenance: number;
  automatic_pressure: number;
  automation_halted: string | null;
  automation_revision: number;
  turn_cause: "handover" | "pressure" | null;
  handover: string | null;
}

const iso = (ms: number) => new Date(ms).toISOString();
export const said = (json: string | null): Said | null =>
  json === null ? null : (JSON.parse(json) as Said);
/** A switchover whose primary has not proven its sleep by then is given up. */
export const SWITCH_BOUND_MS = 10 * 60_000;
/** A replica that is not `synchronous`, or a turn that does not end, is reported after this long. */
const STUCK_MS = 10 * 60_000;
/** A grant keeps for a quarter of its lifetime, so that a page does not change with every pull. */
const GRANT_STEP_MS = (REPLICATION_GRANT_LIFETIME_SECONDS * 1000) / 4;

export const live = (node: string) =>
  `(${node}.lost_at IS NULL AND NOT EXISTS(SELECT 1 FROM node_losses nl WHERE nl.node_id=${node}.id))`;

export const activeReplica = (db: D1Database, databaseId: string) =>
  db
    .prepare(
      "SELECT * FROM database_replicas WHERE database_id=? AND completed_at IS NULL",
    )
    .bind(databaseId)
    .first<ReplicaRow>();

// ---- what an administrator reads

export interface DatabaseReplica {
  operation: string;
  database_id: string;
  primary_node_id: string;
  standby_node_id: string;
  storage_generation: number;
  status: ReplicaStatus;
  epoch: number;
  failure: string | null;
  primary: {
    state: string;
    stream: string | null;
    absent_since: string | null;
    lag_bytes: number | null;
    restart_pending: boolean | null;
    gateway_pending: boolean | null;
    received_at: string;
  } | null;
  standby: {
    state: string;
    streaming: boolean | null;
    timeline: number | null;
    received_lsn: string | null;
    replayed_lsn: string | null;
    last_backup_at: string | null;
    received_at: string;
  } | null;
  /** The newest switchover or failover; `cause` is null when an administrator started it. */
  turn: {
    operation: string;
    kind: "switchover" | "failover";
    cause: "handover" | "pressure" | null;
  } | null;
  automation: {
    maintenance: boolean;
    pressure: boolean;
    halted: string | null;
    revision: number;
  };
  status_since: string;
  created_at: string;
  completed_at: string | null;
}
function view(row: ReplicaRow): DatabaseReplica {
  const primary = said(row.primary_json),
    standby = said(row.standby_json),
    leads =
      primary?.replication?.role === "primary" ? primary.replication : null,
    follows =
      standby?.replication?.role === "standby" ? standby.replication : null;
  return {
    operation: row.operation,
    database_id: row.database_id,
    primary_node_id: row.primary_node_id,
    standby_node_id: row.standby_node_id,
    storage_generation: row.storage_generation,
    status: row.status,
    epoch: row.epoch,
    failure: row.failure,
    primary:
      primary === null
        ? null
        : {
            state: primary.state,
            stream: leads?.stream ?? null,
            absent_since: leads?.absent_since ?? null,
            lag_bytes: leads?.lag_bytes ?? null,
            restart_pending: leads?.restart_pending ?? null,
            gateway_pending: leads?.gateway_pending ?? null,
            received_at: row.primary_at!,
          },
    standby:
      standby === null
        ? null
        : {
            state: standby.state,
            streaming: follows?.streaming ?? null,
            timeline: follows?.timeline ?? null,
            received_lsn: follows?.received_lsn ?? null,
            replayed_lsn: follows?.replayed_lsn ?? null,
            last_backup_at: standby.backup?.completed_at ?? null,
            received_at: row.standby_at!,
          },
    turn:
      row.turn === null
        ? null
        : {
            operation: row.turn,
            kind: row.turn_kind!,
            cause: row.turn_cause,
          },
    automation: {
      maintenance: row.automatic_maintenance === 1,
      pressure: row.automatic_pressure === 1,
      halted: row.automation_halted,
      revision: row.automation_revision,
    },
    status_since: row.status_since,
    created_at: row.created_at,
    completed_at: row.completed_at,
  };
}

/** The newest replica of a database, running or over; null when it never had one. */
export async function readReplica(
  db: D1Database,
  databaseId: string,
): Promise<DatabaseReplica | null> {
  const row = await db
    .prepare(
      "SELECT * FROM database_replicas WHERE database_id=? ORDER BY epoch DESC LIMIT 1",
    )
    .bind(databaseId)
    .first<ReplicaRow>();
  return row === null ? null : view(row);
}

// ---- what an administrator asks

const conflict = (message: string) => new ApiError("conflict", message);
const changed = () =>
  new ApiError("conflict", "Database changed; retry the request", {
    reason: "generation_changed",
  });

/** Starts a standby of the database on `standbyNodeId`. A repeat answers with the running one. */
export async function startReplica(
  env: Env,
  input: { databaseId: string; standbyNodeId: string },
  now = Date.now(),
): Promise<DatabaseReplica> {
  const databaseId = DatabaseId.parse(input.databaseId),
    standbyNodeId = NodeId.parse(input.standbyNodeId);
  const same = (row: ReplicaRow) => {
    if (row.standby_node_id !== standbyNodeId || row.status === "removing")
      throw conflict("The database has another replica; remove it first");
    return view(row);
  };
  const running = await activeReplica(env.DB, databaseId);
  if (running) return same(running);
  const database = await env.DB.prepare(
    `SELECT d.id,d.region_id,d.node_id,d.generation,d.storage_generation,d.archive_path,d.desired_state,d.observed_state,
      d.observed_generation,d.observed_power,d.deleted_at,d.storage_residency,${effectiveSleepAfterSql("d")} sleep_after,
      json_extract(p.backup_json,'$.backup_id') backup_id,n.gateway_url
     FROM databases d LEFT JOIN nodes n ON n.id=d.node_id
     LEFT JOIN database_recovery_points p ON p.database_id=d.id AND p.node_id=d.node_id AND p.storage_generation=d.storage_generation
     WHERE d.id=?`,
  )
    .bind(databaseId)
    .first<{
      region_id: string;
      node_id: string | null;
      generation: number;
      storage_generation: number;
      archive_path: string;
      desired_state: string;
      observed_state: string;
      observed_generation: number;
      observed_power: string;
      deleted_at: string | null;
      storage_residency: string;
      sleep_after: number | null;
      backup_id: string | null;
      gateway_url: string | null;
    }>();
  if (!database) throw new ApiError("not_found", "Database not found");
  if (database.deleted_at !== null || database.desired_state === "deleted")
    throw new ApiError("conflict", "Database is deleted", {
      reason: "database_deleted",
    });
  if (database.storage_residency !== "local")
    throw new ApiError("conflict", "Resume the archived database first", {
      reason: "storage_not_local",
    });
  if (
    database.node_id === null ||
    database.observed_state !== "ready" ||
    database.observed_power !== "awake" ||
    database.observed_generation !== database.generation
  )
    throw new ApiError("conflict", "The database must be awake and settled", {
      reason: "not_ready",
    });
  // A standby is always awake, and so is its primary: a database that sleeps has its proven sleep
  // in the archive and is moved for a node's maintenance.
  if (database.sleep_after !== null)
    throw conflict(
      "Replication requires a database that never sleeps; a database that sleeps is moved instead",
    );
  if (database.node_id === standbyNodeId)
    throw new ApiError(
      "invalid_request",
      "A standby requires a different node in the database's region",
    );
  if (database.gateway_url === null)
    throw conflict("The database's node has no gateway of its own yet");
  if (database.backup_id === null)
    throw new ApiError("conflict", "The database has no base backup yet", {
      reason: "no_recovery_point",
    });
  const nodes = (
    await env.DB.prepare(
      `SELECT n.id,n.region_id,${live("n")} live FROM nodes n WHERE n.id IN(?,?)`,
    )
      .bind(database.node_id, standbyNodeId)
      .all<{ id: string; region_id: string; live: number }>()
  ).results;
  const standby = nodes.find((node) => node.id === standbyNodeId);
  if (!standby) throw new ApiError("not_found", "Standby node not found");
  if (standby.region_id !== database.region_id)
    throw new ApiError(
      "invalid_request",
      "A standby is in the database's region",
    );
  if (nodes.some((node) => node.live !== 1))
    throw conflict("Both nodes must be neither lost nor fenced");
  const capable = combineNativeGuard(
    replicationNativeGuard(env, { nodeId: database.node_id }, now),
    replicationNativeGuard(env, { nodeId: standbyNodeId }, now),
  );
  if (
    !(await env.DB.prepare(`SELECT 1 WHERE ${capable.sql}`)
      .bind(...capable.bindings)
      .first())
  )
    throw new ApiError(
      "conflict",
      "Replication requires a qualified native release on both nodes",
      { reason: "not_ready" },
    );
  const open = await targetOpen(env, databaseId, standbyNodeId, now);
  if (open === null)
    throw new ApiError(
      "conflict",
      "The standby's node cannot take the database now: it is not open for placement, has no fresh sample or no room",
      { reason: "node_capacity" },
    );
  // D1 takes at most five terms in a compound SELECT.
  const highest = await env.DB.prepare(
    `SELECT MAX(g) highest FROM (SELECT storage_generation g FROM databases WHERE id=?1
      UNION ALL SELECT target_storage_generation FROM database_moves WHERE database_id=?1
      UNION ALL SELECT target_storage_generation FROM database_cold_storage WHERE database_id=?1
      UNION ALL SELECT MAX(COALESCE(target_storage_generation,0),COALESCE(rollback_storage_generation,0)) FROM database_replacements WHERE database_id=?1
      UNION ALL SELECT storage_generation FROM database_replicas WHERE database_id=?1)`,
  )
    .bind(databaseId)
    .first<number>("highest");
  const operation = newOperationId(),
    at = iso(now),
    storageGeneration = highest! + 1;
  let result: D1Result;
  try {
    result = await env.DB.prepare(
      `INSERT INTO database_replicas(operation,database_id,project_id,region_id,primary_node_id,primary_storage_generation,primary_archive_path,
        backup_id,standby_node_id,storage_generation,archive_path,status,epoch,status_since,created_at)
      SELECT ?,d.id,d.project_id,d.region_id,d.node_id,d.storage_generation,d.archive_path,?,?,?,?,'building',
        COALESCE((SELECT MAX(epoch) FROM database_replicas WHERE database_id=d.id),0)+1,?,?
      FROM databases d WHERE d.id=? AND d.generation=? AND d.storage_generation=? AND d.node_id=? AND d.desired_state='running'
        AND d.deleted_at IS NULL AND d.storage_residency='local' AND ${effectiveSleepAfterSql("d")} IS NULL
        AND NOT EXISTS(SELECT 1 FROM archive_retention_claims WHERE archive_path=d.archive_path)
        AND NOT EXISTS(SELECT 1 FROM database_moves m WHERE m.database_id=d.id AND m.status IN('proving','restoring'))
        AND NOT EXISTS(SELECT 1 FROM database_replacements rp WHERE rp.database_id=d.id AND rp.phase IN('proving','restoring','rolling_back'))
        AND NOT EXISTS(SELECT 1 FROM operations o WHERE o.database_id=d.id AND o.status IN('pending','running'))
        AND NOT EXISTS(SELECT 1 FROM lifecycle_orders o WHERE o.type='maintenance' AND o.closed_at IS NULL AND o.node_id=d.node_id)
        AND (${capable.sql}) AND ${open.sql}`,
    )
      .bind(
        operation,
        database.backup_id,
        standbyNodeId,
        storageGeneration,
        archiveDestinationPath(
          archiveBucket(env).bucketName,
          database.region_id,
          databaseId,
          storageGeneration,
          operation,
        ),
        at,
        at,
        databaseId,
        database.generation,
        database.storage_generation,
        database.node_id,
        ...capable.bindings,
        ...open.bindings,
      )
      .run();
  } catch (error) {
    const raced = isConstraintError(error)
      ? await activeReplica(env.DB, databaseId)
      : null;
    if (raced) return same(raced);
    throw error;
  }
  if (result.meta.changes !== 1) throw changed();
  const row = (await activeReplica(env.DB, databaseId))!;
  await hintBoth(env, row);
  return view(row);
}

/**
 * Removes the replica. The right to promote is withdrawn at once; the row ends when the primary
 * has confirmed that it waits for nobody. A promotion under way is taken back only after a
 * switchover, whose primary still holds everything, and only once the standby is stopped for good.
 */
export async function removeReplica(
  env: Env,
  databaseId: string,
  now = Date.now(),
): Promise<DatabaseReplica> {
  DatabaseId.parse(databaseId);
  const row = await activeReplica(env.DB, databaseId);
  if (!row) throw new ApiError("not_found", "The database has no replica");
  if (row.status !== "removing" && row.status !== "withdrawing") {
    if (
      row.status === "fencing" ||
      (row.status === "promoting" && row.turn_kind === "failover")
    )
      throw conflict(
        "A failover is running and its primary is being retired; it cannot be taken back",
      );
    const applied =
      row.status === "promoting"
        ? await withdraw(env, row, null, now)
        : await remove(env, row, null, now);
    if (!applied) throw changed();
  }
  return (await readReplica(env.DB, databaseId))!;
}

/**
 * Starts a switchover or a failover, which only an administrator does. A repeat answers with the
 * running one.
 */
export async function turnReplica(
  env: Env,
  databaseId: string,
  kind: "switchover" | "failover",
  now = Date.now(),
): Promise<DatabaseReplica> {
  DatabaseId.parse(databaseId);
  const row = await activeReplica(env.DB, databaseId);
  if (!row) throw new ApiError("not_found", "The database has no replica");
  if (
    row.turn_kind === kind &&
    ["switching", "fencing", "promoting"].includes(row.status)
  )
    return view(row);
  if (row.status !== "synchronous")
    throw conflict(
      "The primary's commits do not wait for the standby now, so it may not take over",
    );
  if (!(await turn(env, row, kind, now)))
    throw conflict(
      kind === "switchover"
        ? "The replica changed, or its nodes are not ready for a switchover: both must report, the standby must be whole, and the primary must be awake and have confirmed the replica's epoch"
        : "The replica changed, or its standby is not ready to take over: its node must report, and the standby must be whole",
    );
  return (await readReplica(env.DB, databaseId))!;
}

/** Both nodes are heard, the standby is whole and nobody maintains either node, at the write. */
const standbyReady = `json_extract(standby_json,'$.state')='standby' AND json_extract(standby_json,'$.backup') IS NOT NULL
  AND EXISTS(SELECT 1 FROM nodes n WHERE n.id=database_replicas.standby_node_id AND ${live("n")} AND n.last_observed_at>=?)
  AND NOT EXISTS(SELECT 1 FROM lifecycle_orders o WHERE o.type='maintenance' AND o.closed_at IS NULL AND o.node_id IN(database_replicas.primary_node_id,database_replicas.standby_node_id))`;
/** The primary serves, and said at the row's epoch that its commits wait. */
const primaryReady = `json_extract(primary_json,'$.state')='ready' AND json_extract(primary_json,'$.replication.operation')=operation
  AND json_extract(primary_json,'$.replication.epoch')=epoch AND json_extract(primary_json,'$.replication.synchronous')=1
  AND EXISTS(SELECT 1 FROM databases d WHERE d.id=database_replicas.database_id AND d.observed_state='ready' AND d.observed_power='awake' AND d.observed_generation=d.generation)
  AND EXISTS(SELECT 1 FROM nodes n WHERE n.id=database_replicas.primary_node_id AND ${live("n")} AND n.last_observed_at>=?)`;
/** Why Cloudflare starts a switchover itself, and what has to hold for it at the write. */
export interface AutomaticTurn {
  cause: "handover" | "pressure";
  handover: string | null;
  guard: Guard;
}
/**
 * Starts a turn, if the replica and both nodes are ready for it at the write. An `automatic` one is
 * a switchover and never a failover, which migration 0106 refuses too.
 */
export async function turn(
  env: Env,
  row: ReplicaRow,
  kind: "switchover" | "failover",
  now: number,
  automatic?: AutomaticTurn,
): Promise<boolean> {
  const operation = newOperationId(),
    at = iso(now),
    fresh = iso(now - NODE_STALE_MS),
    status = kind === "switchover" ? "switching" : "fencing";
  const started = {
    sql: "EXISTS(SELECT 1 FROM database_replicas r WHERE r.operation=? AND r.turn=? AND r.status=?)",
    bindings: [row.operation, operation, status],
  };
  const results = await env.DB.batch([
    env.DB.prepare(
      `UPDATE database_replicas SET status=?,turn=?,turn_kind=?,turn_cause=?,handover=?,end_json=NULL,status_since=?
      WHERE operation=? AND status='synchronous' AND epoch=?
        AND EXISTS(SELECT 1 FROM databases d WHERE d.id=database_replicas.database_id AND d.desired_state='running' AND d.deleted_at IS NULL
          AND d.node_id=database_replicas.primary_node_id AND d.storage_generation=database_replicas.primary_storage_generation)
        AND ${standbyReady}${kind === "switchover" ? ` AND ${primaryReady}` : ""} AND ${automatic?.guard.sql ?? "1=1"}`,
    ).bind(
      status,
      operation,
      kind,
      automatic?.cause ?? null,
      automatic?.handover ?? null,
      at,
      row.operation,
      row.epoch,
      ...(kind === "switchover" ? [fresh, fresh] : [fresh]),
      ...(automatic?.guard.bindings ?? []),
    ),
    kind === "switchover"
      ? env.DB.prepare(
          `INSERT INTO lifecycle_orders(operation,node_id,type,database_id,storage_generation,created_at)
          SELECT ?,?,'move',?,?,? WHERE ${started.sql}`,
        ).bind(
          operation,
          row.primary_node_id,
          row.database_id,
          row.primary_storage_generation,
          at,
          ...started.bindings,
        )
      : supersededStatement(
          env.DB,
          {
            nodeId: row.primary_node_id,
            databaseId: row.database_id,
            storageGeneration: row.primary_storage_generation,
            removeVolume: false,
            now: at,
          },
          started,
        ),
  ]);
  if (results[0]!.meta.changes !== 1) return false;
  await hintBoth(env, row);
  return true;
}

// ---- the page of a node

export interface ReplicaParts {
  /** The part of each database the node leads. */
  primaries: Map<string, DatabaseReplication>;
  /** The entry of each standby, in place of the database row's own values. */
  standbys: Map<
    string,
    {
      operation: string;
      generation: number;
      storage_generation: number;
      archive: { path: string; credential: ArchiveCredentialReference };
      replication: DatabaseReplication;
    }
  >;
}
/** Whether the node has a part in a replica, so that its page needs a release that knows one. */
export async function nodeReplicates(
  db: D1Database,
  nodeId: string,
): Promise<boolean> {
  return !!(await db
    .prepare(
      `SELECT 1 FROM database_replicas WHERE completed_at IS NULL AND (primary_node_id=? OR (standby_node_id=? AND ${STANDBY_ON_NODE})) LIMIT 1`,
    )
    .bind(nodeId, nodeId)
    .first());
}
export async function replicaParts(
  env: Env,
  nodeId: string,
  now: number,
): Promise<ReplicaParts> {
  const rows = (
    await env.DB.prepare(
      `SELECT r.*,d.generation,n.gateway_url FROM database_replicas r JOIN databases d ON d.id=r.database_id JOIN nodes n ON n.id=r.primary_node_id
      WHERE r.completed_at IS NULL AND (r.primary_node_id=? OR (r.standby_node_id=? AND r.${STANDBY_ON_NODE})) ORDER BY r.database_id`,
    )
      .bind(nodeId, nodeId)
      .all<ReplicaRow & { generation: number; gateway_url: string | null }>()
  ).results;
  const parts: ReplicaParts = { primaries: new Map(), standbys: new Map() };
  for (const row of rows) {
    const { operation, epoch } = row;
    if (row.primary_node_id === nodeId) {
      parts.primaries.set(row.database_id, {
        role: "primary",
        operation,
        epoch,
        synchronous: !["building", "degraded", "removing"].includes(row.status),
        ...(["switching", "fencing", "promoting", "withdrawing"].includes(
          row.status,
        )
          ? { turn: row.turn! }
          : {}),
      });
      continue;
    }
    const credential = (
      archivePath: string,
      access: "read_write" | "read_only",
    ) => ensureArchiveCredential(env.DB, { nodeId, archivePath, access }, now);
    parts.standbys.set(row.database_id, {
      operation,
      generation: row.generation,
      storage_generation: row.storage_generation,
      archive: {
        path: row.archive_path,
        credential: await credential(row.archive_path, "read_write"),
      },
      replication: {
        role: "standby",
        operation,
        epoch,
        source: {
          database_id: row.database_id,
          path: row.primary_archive_path,
          backup_id: row.backup_id,
          credential: await credential(row.primary_archive_path, "read_only"),
        },
        stream: {
          url: `https://${env.DB_ENDPOINT_HOST}${REPLICATION_PATH}`,
          grant: await signReplicationGrant({
            keyring: parseRouteKeyring(env.ROUTE_MASTER_KEYS),
            region: row.region_id,
            db: row.database_id,
            node: row.primary_node_id,
            gateway: row.gateway_url!,
            standby: nodeId,
            operation,
            storageGeneration: row.primary_storage_generation,
            now: now - (now % GRANT_STEP_MS),
          }),
        },
        ...(row.status === "promoting"
          ? {
              promote: {
                operation: row.turn!,
                ...(row.end_json === null
                  ? {}
                  : { end: ProvenSleepRecord.parse(JSON.parse(row.end_json)) }),
              },
            }
          : {}),
      },
    });
  }
  return parts;
}

/** Whether a report is of the standby this node holds, which no database row names. */
export async function standbyObserved(
  db: D1Database,
  nodeId: string,
  observed: Pick<NodeDatabaseObservation, "id" | "storage_generation">,
): Promise<boolean> {
  return !!(await db
    .prepare(
      `SELECT 1 FROM database_replicas WHERE database_id=? AND standby_node_id=? AND storage_generation=? AND ${STANDBY_ON_NODE}`,
    )
    .bind(observed.id, nodeId, observed.storage_generation)
    .first());
}

// ---- the steps

export interface Guard {
  sql: string;
  bindings: (string | number | null)[];
}
/**
 * The time of D1 itself when it runs the statement, moved by `ms`, as SQL. What a switchover that
 * Cloudflare starts rests on is measured by it, because the run that decided may be long delayed.
 */
export const clock = (ms = 0) =>
  `strftime('%Y-%m-%dT%H:%M:%fZ','now','${ms / 1000} seconds')`;
interface DatabaseState extends DatabaseRow {
  backup_observed_at: string | null;
}
async function hintBoth(
  env: Env,
  row: Pick<ReplicaRow, "primary_node_id" | "standby_node_id">,
) {
  await Promise.allSettled([
    hintNode(env, row.primary_node_id),
    hintNode(env, row.standby_node_id),
  ]);
}

/**
 * One step, which holds only while the row is as it was read and `proof`, looked at in the same
 * write, holds.
 */
async function step(
  env: Env,
  row: ReplicaRow,
  to: ReplicaStatus,
  now: number,
  set: { epoch?: number; end?: string } = {},
  proof: Guard = { sql: "1=1", bindings: [] },
): Promise<boolean> {
  const result = await env.DB.prepare(
    `UPDATE database_replicas SET status=?,epoch=?,end_json=COALESCE(?,end_json),status_since=? WHERE operation=? AND status=? AND epoch=? AND turn IS ? AND ${proof.sql}`,
  )
    .bind(
      to,
      set.epoch ?? row.epoch,
      set.end ?? null,
      iso(now),
      row.operation,
      row.status,
      row.epoch,
      row.turn,
      ...proof.bindings,
    )
    .run();
  if (result.meta.changes !== 1) return false;
  console.log(
    JSON.stringify({
      event: "replica_step",
      database_id: row.database_id,
      operation: row.operation,
      from: row.status,
      to,
      epoch: set.epoch ?? row.epoch,
    }),
  );
  await hintBoth(env, row);
  return true;
}

/**
 * A turn that was given up leaves its replica as it is. If Cloudflare started it, it starts no
 * other until an administrator sets the consents again: `reason` says why, and is null for a turn
 * that found the database busy and stopped nothing.
 */
const givenUp = (reason: string | null): Guard => ({
  sql: `${reason === null ? "" : "automation_halted=CASE WHEN turn_cause IS NULL THEN automation_halted ELSE ? END,automation_revision=automation_revision+(turn_cause IS NOT NULL),"}turn_cause=NULL,handover=NULL`,
  bindings: reason === null ? [] : [reason],
});
/** The handover a halted turn belonged to is over with it, in the same batch: no other database follows. */
const stopHandover = (db: D1Database, row: ReplicaRow, at: string) =>
  db
    .prepare(
      `UPDATE node_handovers SET outcome='stopped',completed_at=?,
        reason=(SELECT r.automation_halted FROM database_replicas r WHERE r.operation=?)
      WHERE operation=? AND completed_at IS NULL
        AND EXISTS(SELECT 1 FROM database_replicas r WHERE r.operation=? AND r.epoch=? AND r.automation_halted IS NOT NULL)`,
    )
    .bind(at, row.operation, row.handover, row.operation, row.epoch + 1);
const closeTurn = (db: D1Database, row: ReplicaRow, at: string) =>
  db
    .prepare(
      `UPDATE lifecycle_orders SET closed_at=? WHERE operation=? AND type='move' AND closed_at IS NULL
      AND EXISTS(SELECT 1 FROM database_replicas r WHERE r.operation=? AND r.status NOT IN('switching','promoting','withdrawing'))`,
    )
    .bind(at, row.turn ?? "", row.operation);
/** The storage generation of the standby is retired and its volume goes. */
const dropStandby = (
  db: D1Database,
  row: ReplicaRow,
  at: string,
  status: ReplicaStatus,
) =>
  supersededStatement(
    db,
    {
      nodeId: row.standby_node_id,
      databaseId: row.database_id,
      storageGeneration: row.storage_generation,
      removeVolume: true,
      now: at,
    },
    {
      sql: "EXISTS(SELECT 1 FROM database_replicas r WHERE r.operation=? AND r.status=?)",
      bindings: [row.operation, status],
    },
  );

/** Withdraws the right to promote and frees the primary, in one write; the standby goes. */
async function remove(
  env: Env,
  row: ReplicaRow,
  failure: string | null,
  now: number,
): Promise<boolean> {
  const at = iso(now);
  const results = await env.DB.batch([
    env.DB.prepare(
      "UPDATE database_replicas SET status='removing',epoch=epoch+1,failure=COALESCE(failure,?),status_since=? WHERE operation=? AND status=? AND epoch=?",
    ).bind(failure, at, row.operation, row.status, row.epoch),
    closeTurn(env.DB, row, at),
    dropStandby(env.DB, row, at, "removing"),
  ]);
  if (results[0]!.meta.changes !== 1) return false;
  await hintBoth(env, row);
  return true;
}
/** Takes back a switchover's promotion: the standby is stopped for good before the primary serves. */
async function withdraw(
  env: Env,
  row: ReplicaRow,
  failure: string | null,
  now: number,
): Promise<boolean> {
  const at = iso(now);
  const results = await env.DB.batch([
    env.DB.prepare(
      "UPDATE database_replicas SET status='withdrawing',failure=COALESCE(failure,?),status_since=? WHERE operation=? AND status='promoting' AND turn_kind='switchover' AND epoch=?",
    ).bind(failure, at, row.operation, row.epoch),
    dropStandby(env.DB, row, at, "withdrawing"),
  ]);
  if (results[0]!.meta.changes !== 1) return false;
  await hintBoth(env, row);
  return true;
}
/** Ends a replica nothing waits for any more. */
async function end(
  env: Env,
  row: ReplicaRow,
  failure: string | null,
  now: number,
): Promise<boolean> {
  const at = iso(now),
    status = (row.failure ?? failure) === null ? "removed" : "failed";
  const results = await env.DB.batch([
    env.DB.prepare(
      "UPDATE database_replicas SET status=?,failure=COALESCE(failure,?),status_since=?,completed_at=? WHERE operation=? AND status=? AND epoch=?",
    ).bind(status, failure, at, at, row.operation, row.status, row.epoch),
    closeTurn(env.DB, row, at),
    // A replica that was being removed has its order already.
    ...(row.status === "removing"
      ? []
      : [dropStandby(env.DB, row, at, status)]),
  ]);
  if (results[0]!.meta.changes !== 1) return false;
  await hintBoth(env, row);
  return true;
}

/**
 * Whether one storage generation of a database can never run on a node again: the node itself
 * reported its order to retire it done, which it wrote to disk before it stopped the database, or
 * the provider says the node is powered off, after which its key reads nothing but its fence.
 */
const stoppedSql = (node: string, database: string, generation: string) =>
  `(EXISTS(SELECT 1 FROM lifecycle_orders o WHERE o.type='superseded' AND o.node_id=${node} AND o.database_id=${database} AND o.storage_generation=${generation} AND o.result_status='done')
    OR EXISTS(SELECT 1 FROM node_losses l WHERE l.node_id=${node} AND l.powered_off_at IS NOT NULL))`;
const standbyStopped = async (db: D1Database, row: ReplicaRow) =>
  !!(await db
    .prepare(`SELECT 1 WHERE ${stoppedSql("?1", "?2", "?3")}`)
    .bind(row.standby_node_id, row.database_id, row.storage_generation)
    .first());

/** A replicated database that D1 holds idle runs again: its primary stopped by itself. */
async function resumePrimary(
  env: Env,
  database: DatabaseRow,
  now: number,
): Promise<void> {
  if (
    database.desired_state !== "suspended" ||
    database.suspension_reason !== "idle" ||
    database.observed_power !== "hibernated" ||
    database.observed_generation !== database.generation
  )
    return;
  await withAdmissionMutation(env, [database.id], (mutation) =>
    mutation.batch(
      powerTransitionStatements(
        env.DB,
        database,
        "resume",
        newOperationId(),
        iso(now),
        undefined,
        mutation.guard(database.id),
      ),
    ),
  );
  await hintNode(env, database.node_id!, [database.id]).catch(() => 0);
}

/** The standby serves the database from here on, at the next generation, awake. */
async function promoted(
  env: Env,
  row: ReplicaRow,
  database: DatabaseState,
  now: number,
): Promise<boolean> {
  const at = iso(now),
    finished = {
      sql: "EXISTS(SELECT 1 FROM database_replicas r WHERE r.operation=? AND r.status='promoted')",
      bindings: [row.operation],
    };
  const results = await withAdmissionMutation(
    env,
    [row.database_id],
    (mutation) => {
      const guard = mutation.guard(row.database_id);
      return mutation.batch([
        env.DB.prepare(
          `UPDATE databases SET node_id=?,generation=generation+1,storage_generation=?,archive_path=?,desired_state='running',suspension_reason=NULL,
            power_operation=NULL,observed_state='provisioning',observed_power='awake',runtime_json=NULL,status_message=NULL,updated_at=?
          WHERE id=? AND generation=? AND node_id=? AND storage_generation=? AND deleted_at IS NULL AND desired_state<>'deleted'
            AND EXISTS(SELECT 1 FROM database_replicas r WHERE r.operation=? AND r.status='promoting' AND r.epoch=?)
            AND EXISTS(SELECT 1 FROM nodes n WHERE n.id=? AND ${live("n")}) AND (${guard.sql})`,
        ).bind(
          row.standby_node_id,
          row.storage_generation,
          row.archive_path,
          at,
          row.database_id,
          database.generation,
          row.primary_node_id,
          row.primary_storage_generation,
          row.operation,
          row.epoch,
          row.standby_node_id,
          ...guard.bindings,
        ),
        env.DB.prepare(
          `UPDATE database_replicas SET status='promoted',status_since=?,completed_at=? WHERE operation=? AND status='promoting' AND changes()=1 AND (${guard.sql})`,
        ).bind(at, at, row.operation, ...guard.bindings),
        env.DB.prepare(
          `UPDATE lifecycle_orders SET closed_at=? WHERE operation=? AND type='move' AND closed_at IS NULL AND ${finished.sql}`,
        ).bind(at, row.turn, ...finished.bindings),
        // The volume stays until the new primary has a base backup of its own timeline
        // (`removeSources`).
        supersededStatement(
          env.DB,
          {
            nodeId: row.primary_node_id,
            databaseId: row.database_id,
            storageGeneration: row.primary_storage_generation,
            removeVolume: false,
            now: at,
          },
          finished,
        ),
      ]);
    },
  );
  if (results[0]!.meta.changes !== 1) return false;
  console.log(
    JSON.stringify({
      event: "replica_promoted",
      database_id: row.database_id,
      operation: row.operation,
      kind: row.turn_kind,
      since: row.status_since,
    }),
  );
  await hintBoth(env, row);
  return true;
}

/** Moves one replica as far as what is known allows. */
async function advance(
  env: Env,
  row: ReplicaRow,
  now: number,
): Promise<boolean> {
  const database = await env.DB.prepare("SELECT * FROM databases WHERE id=?")
    .bind(row.database_id)
    .first<DatabaseState>();
  if (
    !database ||
    database.deleted_at !== null ||
    database.desired_state === "deleted"
  )
    return end(env, row, null, now);
  const nodes = (
    await env.DB.prepare(
      `SELECT n.id,${live("n")} live FROM nodes n WHERE n.id IN(?,?)`,
    )
      .bind(row.primary_node_id, row.standby_node_id)
      .all<{ id: string; live: number }>()
  ).results;
  const alive = (id: string) =>
    nodes.some((node) => node.id === id && node.live === 1);
  const primary = said(row.primary_json),
    standby = said(row.standby_json),
    leads =
      primary?.replication?.role === "primary" &&
      primary.replication.operation === row.operation
        ? primary.replication
        : null,
    follows =
      standby?.replication?.role === "standby" &&
      standby.replication.operation === row.operation
        ? standby.replication
        : null,
    // What the primary says counts for a decision only while it serves, at the epoch of the last.
    current =
      primary?.state === "ready" && leads?.epoch === row.epoch ? leads : null;
  switch (row.status) {
    case "building":
    case "arming":
    case "synchronous":
    case "degraded": {
      if (!alive(row.standby_node_id))
        return remove(env, row, "standby_lost", now);
      if (standby?.state === "error")
        return remove(env, row, standby.error ?? "build_failed", now);
      // Nobody ordered it to serve: it has left its primary's history.
      if (standby?.state === "ready")
        return remove(env, row, "standby_diverged", now);
      if (!alive(row.primary_node_id))
        // The operator declared the primary's node lost, and decides on the failover too, or
        // restores the database from its archive.
        return false;
      if (row.status === "arming" || row.status === "synchronous") {
        // `absent_since` is set once the primary has missed its standby for a while.
        if (current !== null && current.absent_since !== null)
          return step(env, row, "degraded", now, { epoch: row.epoch + 1 });
        if (row.status === "arming" && current?.synchronous === true)
          return step(env, row, "synchronous", now);
      } else if (
        current?.stream === "streaming" &&
        !current.restart_pending &&
        follows?.streaming === true &&
        standby!.state === "standby" &&
        standby!.backup !== null
      )
        return step(env, row, "arming", now, { epoch: row.epoch + 1 });
      await resumePrimary(env, database, now);
      return false;
    }
    case "switching": {
      const order = await env.DB.prepare(
        "SELECT result_status,result_reason FROM lifecycle_orders WHERE operation=?",
      )
        .bind(row.turn)
        .first<{
          result_status: string | null;
          result_reason: string | null;
        }>();
      const lost = !alive(row.primary_node_id) || !alive(row.standby_node_id);
      // The sleep of this turn and no earlier one: the primary names the order that holds it.
      if (
        !lost &&
        order?.result_status === "done" &&
        primary?.state === "asleep" &&
        primary.proven_sleep !== null &&
        primary.generation === database.generation &&
        leads?.held_by === row.turn &&
        leads.epoch === row.epoch &&
        (row.turn_cause === null || leads.durable_hold === true)
      )
        return step(
          env,
          row,
          "promoting",
          now,
          {
            epoch: row.epoch + 1,
            end: JSON.stringify(primary.proven_sleep),
          },
          {
            sql: `primary_json=? AND ${standbyReady}
              AND EXISTS(SELECT 1 FROM lifecycle_orders o WHERE o.operation=database_replicas.turn AND o.type='move' AND o.node_id=database_replicas.primary_node_id
                AND o.database_id=database_replicas.database_id AND o.storage_generation=database_replicas.primary_storage_generation AND o.result_status='done' AND o.closed_at IS NULL)
              AND EXISTS(SELECT 1 FROM databases d WHERE d.id=database_replicas.database_id AND d.generation=? AND d.node_id=database_replicas.primary_node_id
                AND d.storage_generation=database_replicas.primary_storage_generation AND d.deleted_at IS NULL AND d.desired_state<>'deleted')`,
            bindings: [
              row.primary_json,
              iso(now - NODE_STALE_MS),
              database.generation,
            ],
          },
        );
      if (
        lost ||
        order?.result_status === "failed" ||
        now - Date.parse(row.status_since) > SWITCH_BOUND_MS
      ) {
        // Nothing was promoted: the order ends, and the primary serves again. Its commits waited all
        // along, so the replica is still synchronous, at a new epoch that no word of this turn has.
        const reason = lost
          ? "node_lost"
          : order?.result_status !== "failed"
            ? "switchover_timeout"
            : order.result_reason === "power_busy"
              ? null
              : (order.result_reason ?? "unproven");
        const ended = givenUp(reason);
        const results = await env.DB.batch([
          env.DB.prepare(
            `UPDATE database_replicas SET status='synchronous',epoch=epoch+1,status_since=?,${ended.sql} WHERE operation=? AND status='switching' AND epoch=? AND turn=?`,
          ).bind(
            iso(now),
            ...ended.bindings,
            row.operation,
            row.epoch,
            row.turn,
          ),
          closeTurn(env.DB, row, iso(now)),
          stopHandover(env.DB, row, iso(now)),
        ]);
        await hintBoth(env, row);
        return results[0]!.meta.changes === 1;
      }
      return false;
    }
    case "fencing":
      return step(
        env,
        row,
        "promoting",
        now,
        { epoch: row.epoch + 1 },
        {
          sql: `json_extract(standby_json,'$.state')='standby' AND ${stoppedSql("database_replicas.primary_node_id", "database_replicas.database_id", "database_replicas.primary_storage_generation")}`,
          bindings: [],
        },
      );
    case "promoting":
      if (standby?.state === "ready" && row.standby_at! >= row.status_since)
        return promoted(env, row, database, now);
      if (
        row.turn_kind === "switchover" &&
        follows?.refusal !== undefined &&
        follows.epoch === row.epoch
      ) {
        // Final for this epoch: the standby stays one, and the primary, which holds everything,
        // goes on alone until the standby has caught up.
        const at = iso(now),
          ended = givenUp(follows.refusal);
        const results = await env.DB.batch([
          env.DB.prepare(
            `UPDATE database_replicas SET status='degraded',epoch=epoch+1,status_since=?,${ended.sql} WHERE operation=? AND status='promoting' AND epoch=?`,
          ).bind(at, ...ended.bindings, row.operation, row.epoch),
          closeTurn(env.DB, row, at),
          stopHandover(env.DB, row, at),
        ]);
        await hintBoth(env, row);
        return results[0]!.meta.changes === 1;
      }
      return row.turn_kind === "switchover" &&
        (standby?.state === "error" || !alive(row.standby_node_id))
        ? withdraw(env, row, standby?.error ?? "standby_lost", now)
        : false;
    case "withdrawing":
      return (await standbyStopped(env.DB, row))
        ? remove(env, row, null, now)
        : false;
    case "removing":
      if (current?.synchronous === false || !alive(row.primary_node_id))
        return end(env, row, null, now);
      await resumePrimary(env, database, now);
      return false;
    default:
      return false;
  }
}
/** More steps than any chain of them that needs no new report. */
const CHAIN = 4;
async function advanceAll(env: Env, operation: string, now: number) {
  for (let i = 0; i < CHAIN; i++) {
    const row = await env.DB.prepare(
      "SELECT * FROM database_replicas WHERE operation=? AND completed_at IS NULL",
    )
      .bind(operation)
      .first<ReplicaRow>();
    if (!row) return;
    try {
      if (!(await advance(env, row, now))) return;
    } catch (error) {
      // Another change holds the database for the moment; the next report or run tries again.
      if (
        error instanceof ApiError &&
        error.details?.reason === "mutation_in_progress"
      )
        return;
      throw error;
    }
  }
}

/** Takes what a node says of its parts, and moves each replica on it. Idempotent. */
export async function progressReplicas(
  env: Env,
  nodeId: string,
  report: NodeObservationReport,
  now: number,
): Promise<void> {
  const rows = (
    await env.DB.prepare(
      "SELECT * FROM database_replicas WHERE completed_at IS NULL AND (primary_node_id=? OR standby_node_id=?) ORDER BY operation",
    )
      .bind(nodeId, nodeId)
      .all<ReplicaRow>()
  ).results;
  for (const row of rows) {
    const leads = row.primary_node_id === nodeId,
      generation = leads
        ? row.primary_storage_generation
        : row.storage_generation,
      observed = report.databases.find(
        (d) => d.id === row.database_id && d.storage_generation === generation,
      );
    if (observed) {
      const value: Said = {
          state: observed.state,
          generation: observed.generation,
          error: observed.error ?? null,
          replication: observed.replication ?? null,
          proven_sleep: observed.proven_sleep,
          backup: observed.backup,
          archive_failing_since: observed.archive.failing_since,
        },
        side = leads ? "primary" : "standby";
      await env.DB.prepare(
        `UPDATE database_replicas SET ${side}_json=?,${side}_at=? WHERE operation=? AND completed_at IS NULL AND (${side}_at IS NULL OR ${side}_at<=?)`,
      )
        .bind(JSON.stringify(value), iso(now), row.operation, iso(now))
        .run();
    }
    await advanceAll(env, row.operation, now);
  }
}

/**
 * Orders away the volume a promotion left on the old primary, once the new one has a base backup
 * it took after the promotion: from then on the database is restorable without anything older.
 */
async function removeSources(env: Env, now: number): Promise<void> {
  const rows = (
    await env.DB.prepare(
      `SELECT r.* FROM database_replicas r JOIN database_recovery_points p ON p.database_id=r.database_id AND p.storage_generation>=r.storage_generation
      WHERE r.status='promoted' AND r.source_removed_at IS NULL AND json_extract(p.backup_json,'$.completed_at')>r.completed_at ORDER BY r.completed_at LIMIT 8`,
    ).all<ReplicaRow>()
  ).results;
  for (const row of rows) {
    const at = iso(now);
    await env.DB.batch([
      supersededStatement(env.DB, {
        nodeId: row.primary_node_id,
        databaseId: row.database_id,
        storageGeneration: row.primary_storage_generation,
        removeVolume: true,
        now: at,
      }),
      env.DB.prepare(
        "UPDATE database_replicas SET source_removed_at=? WHERE operation=? AND source_removed_at IS NULL",
      ).bind(at, row.operation),
    ]);
    await hintNode(env, row.primary_node_id).catch(() => 0);
  }
}

/**
 * The runner of the minute cron: proofs that arrive without a report of either node, and bounds. It
 * fails after its work while a replica does not become synchronous, a turn does not end, or the
 * primary's node is lost and nobody has decided on the failover, so that `control_cron_step_failing` tells the operator.
 *
 * `none`: nothing is replicated and no handover is open, so the automation has nothing to look at
 * either. The two steps share this one statement, because the cron has none to spare.
 */
export async function runReplicas(
  env: Env,
  now: number,
): Promise<"none" | "looked"> {
  const open = (
    await env.DB.prepare(
      "SELECT operation,completed_at FROM database_replicas WHERE completed_at IS NULL OR (status='promoted' AND source_removed_at IS NULL) UNION ALL SELECT NULL,NULL FROM node_handovers WHERE completed_at IS NULL ORDER BY operation",
    ).all<{ operation: string | null; completed_at: string | null }>()
  ).results;
  if (open.length === 0) return "none";
  for (const row of open)
    if (row.operation !== null && row.completed_at === null)
      await advanceAll(env, row.operation, now);
  await removeSources(env, now);
  const stuck = await env.DB.prepare(
    `SELECT status FROM database_replicas WHERE completed_at IS NULL AND status_since<?
      AND (status IN('arming','degraded','switching','fencing','promoting','withdrawing')
        OR (status='synchronous' AND EXISTS(SELECT 1 FROM node_losses l WHERE l.node_id=primary_node_id)))
    ORDER BY status NOT IN('fencing','promoting','withdrawing'),status_since LIMIT 1`,
  )
    .bind(iso(now - STUCK_MS))
    .first<ReplicaStatus>("status");
  if (stuck) throw new Error(`replica_${stuck}_stuck`);
  return "looked";
}
