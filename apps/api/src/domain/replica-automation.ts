// SPDX-License-Identifier: Apache-2.0
import {
  DatabaseId,
  newOperationId,
  NODE_STALE_MS,
  NodeId,
} from "@pgcf/contracts";
import { CapacityAlertPolicy } from "@pgcf/contracts/nodes";
import { ApiError } from "../api-error.ts";
import type { Env } from "../env.ts";
import { pressureRelief } from "./capacity-pressure.ts";
import {
  activeReplica,
  clock,
  live,
  readReplica,
  said,
  SWITCH_BOUND_MS,
  turn,
  type AutomaticTurn,
  type DatabaseReplica,
  type Guard,
  type ReplicaRow,
} from "./database-replicas.ts";
import { isConstraintError } from "./rows.ts";

/**
 * Switchovers that Cloudflare starts itself (ULTRA plan 9.11), for a replica whose administrator
 * consented to the cause:
 *
 * - `maintenance`: a handover of the primary's node, a window an administrator scheduled. The node
 *   is then free for its maintenance, which stays an order of its own.
 * - `pressure`: the primary's node is under sustained pressure by the operator's action thresholds
 *   (`capacity_alert_policy`), and the standby's node is below all of them.
 *
 * Both start the switchover an administrator would start, and nothing else is ever automatic. What
 * makes that safe is not the cause but the switchover's own proof: the primary stops, holds its
 * sleep on disk, and names its last record; the standby is promoted only once it has replayed it.
 * So no acknowledged commit is lost, whatever `synchronous_commit` its session had. A primary that
 * cannot give that proof is not handed over: a node that is silent or lost is an administrator's
 * decision, because nothing outside it can tell which commits it acknowledged last.
 *
 * One switchover runs at a time in a region. One that is given up halts the automation of its
 * replica, unless the database was only busy, which stopped nothing and is tried again.
 */

/** How long a replica must have been synchronous, and how long a busy database is left alone. */
const SETTLED_MS = 5 * 60_000;
/** What both nodes said of the replica is at most this old; every pull of their page says it. */
const HEARD_MS = 5 * 60_000;
const WINDOW_MIN_MS = 2 * SWITCH_BOUND_MS;
const WINDOW_MAX_MS = 24 * 3_600_000;
const SCHEDULE_MAX_MS = 30 * 24 * 3_600_000;
const iso = (ms: number) => new Date(ms).toISOString();

const TURNING = "('switching','fencing','promoting','withdrawing')";

/**
 * What every automatic switchover needs beyond an administrator's (`turn`), at the write and by the
 * clock of the write.
 */
const READY: Guard = {
  sql: `automation_halted IS NULL AND status='synchronous' AND status_since<=${clock(-SETTLED_MS)}
    AND primary_at>=${clock(-HEARD_MS)} AND standby_at>=${clock(-HEARD_MS)}
    AND (SELECT COUNT(*) FROM nodes n WHERE n.id IN(primary_node_id,standby_node_id) AND n.last_observed_at>=${clock(-NODE_STALE_MS)})=2
    AND json_extract(primary_json,'$.replication.durable_hold')=1 AND json_extract(primary_json,'$.replication.stream')='streaming'
    AND json_extract(primary_json,'$.archive_failing_since') IS NULL AND json_extract(standby_json,'$.replication.streaming')=1
    AND NOT EXISTS(SELECT 1 FROM database_replicas r WHERE r.region_id=database_replicas.region_id AND r.status IN${TURNING})`,
  bindings: [],
};
const both = (a: Guard, b: Guard): Guard => ({
  sql: `${a.sql} AND ${b.sql}`,
  bindings: [...a.bindings, ...b.bindings],
});

/** Why Cloudflare would not hand this replica over now; null when nothing it can see is missing. */
function waitsFor(row: ReplicaRow, now: number): string | null {
  const primary = said(row.primary_json),
    standby = said(row.standby_json),
    leads =
      primary?.replication?.role === "primary" ? primary.replication : null,
    follows =
      standby?.replication?.role === "standby" ? standby.replication : null;
  if (row.automation_halted !== null) return "halted";
  if (["switching", "promoting", "withdrawing"].includes(row.status))
    return "switchover_running";
  if (row.status !== "synchronous") return "not_synchronous";
  if (leads !== null && leads.durable_hold !== true)
    return "primary_release_too_old";
  if (row.primary_at === null || Date.parse(row.primary_at) < now - HEARD_MS)
    return "primary_not_heard";
  if (row.standby_at === null || Date.parse(row.standby_at) < now - HEARD_MS)
    return "standby_not_heard";
  if (primary!.state !== "ready" || leads?.synchronous !== true)
    return "primary_not_ready";
  if (leads.stream !== "streaming" || follows?.streaming !== true)
    return "stream_absent";
  if (standby!.backup === null) return "standby_without_backup";
  if (primary!.archive_failing_since) return "archive_failing";
  if (Date.parse(row.status_since) > now - SETTLED_MS) return "settling";
  return null;
}

/**
 * Sets which causes may hand the database over without an administrator, and lifts a halt. A
 * switchover that already runs goes on. The consents end with the replica.
 *
 * The request names the replica and the revision it was decided on. One that comes late, after
 * another replica, another decision or a halt, changes nothing; the same one again is answered as
 * it was done.
 */
export async function setReplicaAutomation(
  env: Env,
  databaseId: string,
  consent: {
    replica: string;
    revision: number;
    maintenance: boolean;
    pressure: boolean;
  },
): Promise<DatabaseReplica> {
  DatabaseId.parse(databaseId);
  const wanted = [Number(consent.maintenance), Number(consent.pressure)];
  await env.DB.prepare(
    `UPDATE database_replicas SET automatic_maintenance=?,automatic_pressure=?,automation_halted=NULL,automation_revision=automation_revision+1
      WHERE operation=? AND database_id=? AND completed_at IS NULL AND automation_revision=?`,
  )
    .bind(...wanted, consent.replica, databaseId, consent.revision)
    .run();
  const row = await activeReplica(env.DB, databaseId);
  if (!row) throw new ApiError("not_found", "The database has no replica");
  if (
    row.operation !== consent.replica ||
    row.automation_revision !== consent.revision + 1 ||
    row.automation_halted !== null ||
    row.automatic_maintenance !== wanted[0] ||
    row.automatic_pressure !== wanted[1]
  )
    throw new ApiError(
      "conflict",
      "The replica or its automation changed since it was read; read it and decide again",
    );
  return (await readReplica(env.DB, databaseId))!;
}

// ---- the handover of a node

interface HandoverRow {
  operation: string;
  node_id: string;
  region_id: string;
  previous: string | null;
  not_before: string;
  not_after: string;
  created_at: string;
  completed_at: string | null;
  outcome: "done" | "stopped" | "expired" | "cancelled" | null;
  reason: string | null;
}
export interface NodeHandover {
  operation: string;
  node_id: string;
  status:
    "scheduled" | "running" | "done" | "stopped" | "expired" | "cancelled";
  reason: string | null;
  not_before: string;
  not_after: string;
  handed_over: string[];
  waiting: { database_id: string; status: string; waits_for: string | null }[];
  remaining: {
    primaries_without_consent: number;
    standbys: number;
    databases_without_replica: number;
  };
  created_at: string;
  completed_at: string | null;
}
/** The most databases one answer names. */
const LISTED = 200;

/** The databases the node leads whose administrator consented, as a condition on their replicas. */
const CONSENTED =
  "completed_at IS NULL AND primary_node_id=? AND automatic_maintenance=1";

/** The node's newest handover: the one that no other names as its previous. */
const NEWEST =
  "SELECT h.operation FROM node_handovers h WHERE h.node_id=? AND NOT EXISTS(SELECT 1 FROM node_handovers later WHERE later.previous=h.operation)";

async function handoverView(
  db: D1Database,
  row: HandoverRow,
  now: number,
): Promise<NodeHandover> {
  const [done, waiting, counts] = await db.batch([
    db
      .prepare(
        "SELECT database_id FROM database_replicas WHERE handover=? AND status='promoted' ORDER BY completed_at,database_id LIMIT ?",
      )
      .bind(row.operation, LISTED),
    db
      .prepare(
        `SELECT * FROM database_replicas WHERE ${CONSENTED} ORDER BY database_id LIMIT ?`,
      )
      .bind(row.node_id, LISTED),
    db
      .prepare(
        `SELECT (SELECT COUNT(*) FROM database_replicas WHERE completed_at IS NULL AND primary_node_id=?1 AND automatic_maintenance=0) primaries_without_consent,
          (SELECT COUNT(*) FROM database_replicas WHERE completed_at IS NULL AND standby_node_id=?1) standbys,
          (SELECT COUNT(*) FROM databases d WHERE d.node_id=?1 AND d.deleted_at IS NULL
            AND NOT EXISTS(SELECT 1 FROM database_replicas r WHERE r.database_id=d.id AND r.completed_at IS NULL)) databases_without_replica`,
      )
      .bind(row.node_id),
  ]);
  return {
    operation: row.operation,
    node_id: row.node_id,
    status:
      row.outcome ??
      (now < Date.parse(row.not_before) ? "scheduled" : "running"),
    reason: row.reason,
    not_before: row.not_before,
    not_after: row.not_after,
    handed_over: (done!.results as { database_id: string }[]).map(
      (database) => database.database_id,
    ),
    waiting: (waiting!.results as unknown as ReplicaRow[]).map((replica) => ({
      database_id: replica.database_id,
      status: replica.status,
      waits_for: waitsFor(replica, now),
    })),
    remaining: counts!.results[0] as unknown as NodeHandover["remaining"],
    created_at: row.created_at,
    completed_at: row.completed_at,
  };
}

/** The newest handover of a node, open or over; null when it never had one. */
export async function readNodeHandover(
  db: D1Database,
  nodeId: string,
  now = Date.now(),
): Promise<NodeHandover | null> {
  const row = await db
    .prepare(`SELECT * FROM node_handovers WHERE operation=(${NEWEST})`)
    .bind(nodeId)
    .first<HandoverRow>();
  return row === null ? null : handoverView(db, row, now);
}

/**
 * Schedules the handover of a node. The request names the node's newest handover it was decided
 * after, null for none, and one handover follows each. So the same request again is answered with
 * the handover it scheduled, also when that one is over, and never schedules another.
 */
export async function scheduleNodeHandover(
  env: Env,
  request: {
    nodeId: string;
    nodeUid: string;
    previous: string | null;
    notBefore: string;
    notAfter: string;
  },
  now = Date.now(),
): Promise<NodeHandover> {
  const nodeId = NodeId.parse(request.nodeId),
    { previous } = request,
    from = Date.parse(request.notBefore),
    until = Date.parse(request.notAfter);
  const node = await env.DB.prepare(
    `SELECT n.region_id,n.node_uid,${live("n")} live FROM nodes n WHERE n.id=?`,
  )
    .bind(nodeId)
    .first<{ region_id: string; node_uid: string | null; live: number }>();
  if (!node) throw new ApiError("not_found", "Node not found");
  if (node.node_uid !== request.nodeUid)
    throw new ApiError(
      "conflict",
      "A handover requires the current physical node identity",
    );
  const scheduled = async (): Promise<NodeHandover | null> => {
    const row = await env.DB.prepare(
      "SELECT * FROM node_handovers WHERE node_id=? AND previous IS ?",
    )
      .bind(nodeId, previous)
      .first<HandoverRow>();
    if (!row) return null;
    if (
      Date.parse(row.not_before) !== from ||
      Date.parse(row.not_after) !== until
    )
      throw new ApiError(
        "conflict",
        "Another handover was scheduled since; read it and decide again",
      );
    return handoverView(env.DB, row, now);
  };
  const before = await scheduled();
  if (before) return before;
  if (
    until - from < WINDOW_MIN_MS ||
    until - from > WINDOW_MAX_MS ||
    until - now < WINDOW_MIN_MS ||
    from - now > SCHEDULE_MAX_MS
  )
    throw new ApiError(
      "invalid_request",
      "The window lasts 20 minutes to 24 hours, has 20 minutes left and begins within 30 days",
    );
  if (node.live !== 1)
    throw new ApiError(
      "conflict",
      "A lost or fenced node cannot prove its last writes and is not handed over",
    );
  try {
    await env.DB.prepare(
      `INSERT INTO node_handovers(operation,node_id,region_id,previous,not_before,not_after,created_at)
      SELECT ?,n.id,n.region_id,?,?,?,? FROM nodes n WHERE n.id=? AND n.node_uid=? AND ${live("n")} AND (${NEWEST}) IS ?
        AND EXISTS(SELECT 1 FROM database_replicas WHERE ${CONSENTED})
        AND NOT EXISTS(SELECT 1 FROM database_replicas WHERE ${CONSENTED} AND automation_halted IS NOT NULL)
        AND NOT EXISTS(SELECT 1 FROM node_handovers h WHERE h.region_id=n.region_id AND h.completed_at IS NULL)`,
    )
      .bind(
        newOperationId(),
        previous,
        iso(from),
        iso(until),
        iso(now),
        nodeId,
        request.nodeUid,
        nodeId,
        previous,
        nodeId,
        nodeId,
      )
      .run();
  } catch (error) {
    if (!isConstraintError(error)) throw error;
  }
  const written = await scheduled();
  if (!written)
    throw new ApiError(
      "conflict",
      "Nothing scheduled: `previous_handover` is not the node's newest one, the node leads no replica that consents, the automation of one is halted, or the region has an open handover",
    );
  return written;
}

/**
 * Cancels one handover of a node, and no other. A switchover that runs ends by itself; none follows
 * it. A handover that is over is answered as it is.
 */
export async function cancelNodeHandover(
  env: Env,
  nodeId: string,
  operation: string,
  now = Date.now(),
): Promise<NodeHandover> {
  const read = () =>
    env.DB.prepare(
      "SELECT * FROM node_handovers WHERE operation=? AND node_id=?",
    )
      .bind(operation, nodeId)
      .first<HandoverRow>();
  const row = await read();
  if (!row) throw new ApiError("not_found", "The node has no such handover");
  if (row.completed_at === null)
    await finish(env.DB, row, "cancelled", null, now);
  return handoverView(env.DB, (await read())!, now);
}

async function finish(
  db: D1Database,
  row: HandoverRow,
  outcome: NonNullable<HandoverRow["outcome"]>,
  reason: string | null,
  now: number,
  guard: Guard = { sql: "1=1", bindings: [] },
): Promise<void> {
  const result = await db
    .prepare(
      `UPDATE node_handovers SET outcome=?,reason=?,completed_at=? WHERE operation=? AND completed_at IS NULL AND ${guard.sql}`,
    )
    .bind(outcome, reason, iso(now), row.operation, ...guard.bindings)
    .run();
  if (result.meta.changes === 1)
    console.log(
      JSON.stringify({
        event: "node_handover_ended",
        operation: row.operation,
        node_id: row.node_id,
        outcome,
        reason,
      }),
    );
}

/** The first replica, by its database, that `automatic` may hand over now, handed over. */
async function handOver(env: Env, automatic: AutomaticTurn): Promise<boolean> {
  const row = await env.DB.prepare(
    `SELECT * FROM database_replicas WHERE completed_at IS NULL AND ${automatic.guard.sql} ORDER BY status_since,operation LIMIT 1`,
  )
    .bind(...automatic.guard.bindings)
    .first<ReplicaRow>();
  if (!row || !(await turn(env, row, "switchover", Date.now(), automatic)))
    return false;
  console.log(
    JSON.stringify({
      event: "replica_automatic_switchover",
      database_id: row.database_id,
      operation: row.operation,
      cause: automatic.cause,
      handover: automatic.handover,
    }),
  );
  return true;
}

async function runHandover(
  env: Env,
  row: HandoverRow,
  start: boolean,
): Promise<void> {
  const now = Date.now();
  const facts = (await env.DB.prepare(
    `SELECT EXISTS(SELECT 1 FROM database_replicas WHERE handover=?1 AND status IN${TURNING}) turning,
      EXISTS(SELECT 1 FROM database_replicas WHERE handover=?1 AND status IN('removing','removed','failed')) failed,
      EXISTS(SELECT 1 FROM nodes n WHERE n.id=?2 AND ${live("n")}) live,
      (SELECT COUNT(*) FROM database_replicas WHERE completed_at IS NULL AND primary_node_id=?2 AND automatic_maintenance=1) waiting,
      (SELECT automation_halted FROM database_replicas WHERE completed_at IS NULL AND primary_node_id=?2 AND automatic_maintenance=1
        AND automation_halted IS NOT NULL ORDER BY database_id LIMIT 1) halted`,
  )
    .bind(row.operation, row.node_id)
    .first<{
      turning: number;
      failed: number;
      live: number;
      waiting: number;
      halted: string | null;
    }>())!;
  if (facts.turning === 1) return;
  // Whatever went wrong once is not tried on the next database.
  const stopped =
    facts.failed === 1
      ? "switchover_failed"
      : facts.live !== 1
        ? "node_lost"
        : facts.halted;
  if (stopped !== null) return finish(env.DB, row, "stopped", stopped, now);
  if (facts.waiting === 0)
    return finish(env.DB, row, "done", null, now, {
      sql: `NOT EXISTS(SELECT 1 FROM database_replicas WHERE ${CONSENTED})`,
      bindings: [row.node_id],
    });
  if (now > Date.parse(row.not_after) - SWITCH_BOUND_MS)
    return finish(env.DB, row, "expired", null, now);
  if (!start) return;
  await handOver(env, {
    cause: "handover",
    handover: row.operation,
    guard: both(READY, {
      sql: `automatic_maintenance=1 AND EXISTS(SELECT 1 FROM node_handovers h WHERE h.operation=? AND h.completed_at IS NULL
          AND h.node_id=database_replicas.primary_node_id AND h.not_before<=${clock()} AND h.not_after>=${clock(SWITCH_BOUND_MS)})
        AND NOT EXISTS(SELECT 1 FROM database_replicas r WHERE (r.handover=? AND r.status IN('removing','removed','failed'))
          OR (r.primary_node_id=database_replicas.primary_node_id AND r.completed_at IS NULL AND r.automatic_maintenance=1 AND r.automation_halted IS NOT NULL))`,
      bindings: [row.operation, row.operation],
    }),
  });
}

async function runPressure(env: Env): Promise<void> {
  const now = Date.now();
  const regions = (
    await env.DB.prepare(
      `SELECT DISTINCT r.region_id,p.capacity_alert_policy policy FROM database_replicas r JOIN node_region_policies p ON p.region_id=r.region_id
      WHERE r.completed_at IS NULL AND r.automatic_pressure=1 AND r.automation_halted IS NULL AND r.status='synchronous'
        AND p.capacity_alert_policy IS NOT NULL ORDER BY r.region_id`,
    ).all<{ region_id: string; policy: string }>()
  ).results;
  for (const region of regions) {
    const policy = CapacityAlertPolicy.parse(JSON.parse(region.policy));
    const relief = await pressureRelief(env.DB, region.region_id, policy, now);
    if (relief === null) continue;
    await handOver(env, {
      cause: "pressure",
      handover: null,
      guard: both(both(READY, relief), {
        // After a switchover the pressure must have lasted its whole window again.
        sql: `automatic_pressure=1 AND region_id=?
            AND EXISTS(SELECT 1 FROM node_region_policies p WHERE p.region_id=database_replicas.region_id AND p.capacity_alert_policy=?)
            AND NOT EXISTS(SELECT 1 FROM database_replicas r WHERE r.primary_node_id=database_replicas.primary_node_id AND r.turn_cause='pressure' AND r.completed_at>${clock(-(policy.persistence_seconds + 60) * 1000)})`,
        bindings: [region.region_id, region.policy],
      }),
    });
  }
}

/**
 * The runner of the minute cron. It fails after its work while the automation of a replica is
 * halted, so that `control_cron_step_failing` tells the operator, who sets the consents again.
 *
 * Without `start` it only ends the handovers that are over. The caller's time is not asked for: a
 * run may be late, and what it may start is decided by the clock of the write.
 */
export async function runReplicaAutomation(
  env: Env,
  { start }: { start: boolean },
): Promise<void> {
  // One statement while nobody consented to anything, and none while nothing is replicated (`runCron`).
  const work = (await env.DB.prepare(
    `SELECT EXISTS(SELECT 1 FROM node_handovers WHERE completed_at IS NULL) handovers,
      EXISTS(SELECT 1 FROM database_replicas WHERE completed_at IS NULL AND automatic_pressure=1) pressure,
      EXISTS(SELECT 1 FROM database_replicas WHERE completed_at IS NULL AND automation_halted IS NOT NULL) halted`,
  ).first<{ handovers: number; pressure: number; halted: number }>())!;
  if (work.handovers === 1)
    for (const row of (
      await env.DB.prepare(
        "SELECT * FROM node_handovers WHERE completed_at IS NULL ORDER BY operation",
      ).all<HandoverRow>()
    ).results)
      await runHandover(env, row, start);
  if (work.pressure === 1 && start) await runPressure(env);
  if (work.halted === 1) throw new Error("replica_automation_halted");
}
