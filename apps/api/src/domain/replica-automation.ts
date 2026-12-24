// SPDX-License-Identifier: Apache-2.0
import { DatabaseId, newOperationId, NodeId } from "@pgcf/contracts";
import { CapacityAlertPolicy } from "@pgcf/contracts/nodes";
import { ApiError } from "../api-error.ts";
import type { Env } from "../env.ts";
import { pressuredNodes } from "./capacity-pressure.ts";
import {
  activeReplica,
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

/** What every automatic switchover needs beyond an administrator's (`turn`), at the write. */
const ready = (now: number): Guard => ({
  sql: `automation_halted IS NULL AND status='synchronous' AND status_since<=? AND primary_at>=? AND standby_at>=?
    AND json_extract(primary_json,'$.replication.durable_hold')=1 AND json_extract(primary_json,'$.replication.stream')='streaming'
    AND json_extract(primary_json,'$.archive_failing_since') IS NULL AND json_extract(standby_json,'$.replication.streaming')=1
    AND NOT EXISTS(SELECT 1 FROM database_replicas r WHERE r.region_id=database_replicas.region_id AND r.status IN${TURNING})`,
  bindings: [iso(now - SETTLED_MS), iso(now - HEARD_MS), iso(now - HEARD_MS)],
});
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
 */
export async function setReplicaAutomation(
  env: Env,
  databaseId: string,
  consent: { maintenance: boolean; pressure: boolean },
): Promise<DatabaseReplica> {
  DatabaseId.parse(databaseId);
  const row = await activeReplica(env.DB, databaseId);
  if (!row) throw new ApiError("not_found", "The database has no replica");
  const set = await env.DB.prepare(
    "UPDATE database_replicas SET automatic_maintenance=?,automatic_pressure=?,automation_halted=NULL WHERE operation=? AND completed_at IS NULL",
  )
    .bind(Number(consent.maintenance), Number(consent.pressure), row.operation)
    .run();
  if (set.meta.changes !== 1)
    throw new ApiError("conflict", "The replica ended; read it again");
  return (await readReplica(env.DB, databaseId))!;
}

// ---- the handover of a node

interface HandoverRow {
  operation: string;
  node_id: string;
  region_id: string;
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

const openHandover = (db: D1Database, nodeId: string) =>
  db
    .prepare(
      "SELECT * FROM node_handovers WHERE node_id=? AND completed_at IS NULL",
    )
    .bind(nodeId)
    .first<HandoverRow>();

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
    .prepare(
      "SELECT * FROM node_handovers WHERE node_id=? ORDER BY completed_at IS NULL DESC,created_at DESC,operation DESC LIMIT 1",
    )
    .bind(nodeId)
    .first<HandoverRow>();
  return row === null ? null : handoverView(db, row, now);
}

/** Schedules the handover of a node. The same request again answers with the open one. */
export async function scheduleNodeHandover(
  env: Env,
  request: {
    nodeId: string;
    nodeUid: string;
    notBefore: string;
    notAfter: string;
  },
  now = Date.now(),
): Promise<NodeHandover> {
  const nodeId = NodeId.parse(request.nodeId),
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
  const same = (open: HandoverRow) => {
    if (
      Date.parse(open.not_before) !== from ||
      Date.parse(open.not_after) !== until
    )
      throw new ApiError(
        "conflict",
        "The node has an open handover with another window; cancel it first",
      );
    return handoverView(env.DB, open, now);
  };
  const open = await openHandover(env.DB, nodeId);
  if (open) return same(open);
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
  const operation = newOperationId();
  let written: D1Result;
  try {
    written = await env.DB.prepare(
      `INSERT INTO node_handovers(operation,node_id,region_id,not_before,not_after,created_at)
      SELECT ?,n.id,n.region_id,?,?,? FROM nodes n WHERE n.id=? AND n.node_uid=? AND ${live("n")}
        AND EXISTS(SELECT 1 FROM database_replicas WHERE ${CONSENTED})
        AND NOT EXISTS(SELECT 1 FROM database_replicas WHERE ${CONSENTED} AND automation_halted IS NOT NULL)
        AND NOT EXISTS(SELECT 1 FROM node_handovers h WHERE h.region_id=n.region_id AND h.completed_at IS NULL)`,
    )
      .bind(
        operation,
        iso(from),
        iso(until),
        iso(now),
        nodeId,
        request.nodeUid,
        nodeId,
        nodeId,
      )
      .run();
  } catch (error) {
    if (!isConstraintError(error)) throw error;
    written = { meta: { changes: 0 } } as D1Result;
  }
  const row = await openHandover(env.DB, nodeId);
  if (row && row.operation !== operation) return same(row);
  if (written.meta.changes !== 1 || !row)
    throw new ApiError(
      "conflict",
      "Nothing to hand over: the node leads no replica that consents to it, the automation of one is halted, or another node of the region has an open handover",
    );
  return handoverView(env.DB, row, now);
}

/** Cancels the open handover of a node. A switchover that runs ends by itself; none follows it. */
export async function cancelNodeHandover(
  env: Env,
  nodeId: string,
  now = Date.now(),
): Promise<NodeHandover> {
  const open = await openHandover(env.DB, NodeId.parse(nodeId));
  if (open) await finish(env.DB, open, "cancelled", null, now);
  const found = await readNodeHandover(env.DB, nodeId, now);
  if (!found) throw new ApiError("not_found", "The node has no handover");
  return found;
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
async function handOver(
  env: Env,
  automatic: AutomaticTurn,
  now: number,
): Promise<boolean> {
  const row = await env.DB.prepare(
    `SELECT * FROM database_replicas WHERE completed_at IS NULL AND ${automatic.guard.sql} ORDER BY status_since,operation LIMIT 1`,
  )
    .bind(...automatic.guard.bindings)
    .first<ReplicaRow>();
  if (!row || !(await turn(env, row, "switchover", now, automatic)))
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
  now: number,
): Promise<void> {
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
  await handOver(
    env,
    {
      cause: "handover",
      handover: row.operation,
      guard: both(ready(now), {
        sql: `automatic_maintenance=1 AND EXISTS(SELECT 1 FROM node_handovers h WHERE h.operation=? AND h.completed_at IS NULL
          AND h.node_id=database_replicas.primary_node_id AND h.not_before<=? AND h.not_after>=?)`,
        bindings: [row.operation, iso(now), iso(now + SWITCH_BOUND_MS)],
      }),
    },
    now,
  );
}

async function runPressure(env: Env, now: number): Promise<void> {
  const regions = (
    await env.DB.prepare(
      `SELECT DISTINCT r.region_id,p.capacity_alert_policy policy FROM database_replicas r JOIN node_region_policies p ON p.region_id=r.region_id
      WHERE r.completed_at IS NULL AND r.automatic_pressure=1 AND r.automation_halted IS NULL AND r.status='synchronous'
        AND p.capacity_alert_policy IS NOT NULL ORDER BY r.region_id`,
    ).all<{ region_id: string; policy: string }>()
  ).results;
  for (const region of regions) {
    const policy = CapacityAlertPolicy.parse(JSON.parse(region.policy));
    const nodes = await pressuredNodes(env.DB, region.region_id, policy, now);
    if (nodes.pressured.length === 0 || nodes.relaxed.length === 0) continue;
    await handOver(
      env,
      {
        cause: "pressure",
        handover: null,
        guard: both(ready(now), {
          // After a switchover the pressure must have lasted its whole window again.
          sql: `automatic_pressure=1 AND region_id=? AND primary_node_id IN(SELECT value FROM json_each(?)) AND standby_node_id IN(SELECT value FROM json_each(?))
            AND EXISTS(SELECT 1 FROM node_region_policies p WHERE p.region_id=database_replicas.region_id AND p.capacity_alert_policy=?)
            AND NOT EXISTS(SELECT 1 FROM database_replicas r WHERE r.primary_node_id=database_replicas.primary_node_id AND r.turn_cause='pressure' AND r.completed_at>?)`,
          bindings: [
            region.region_id,
            JSON.stringify(nodes.pressured),
            JSON.stringify(nodes.relaxed),
            region.policy,
            iso(now - (policy.persistence_seconds + 60) * 1000),
          ],
        }),
      },
      now,
    );
  }
}

/**
 * The runner of the minute cron. It fails after its work while the automation of a replica is
 * halted, so that `control_cron_step_failing` tells the operator, who sets the consents again.
 */
export async function runReplicaAutomation(
  env: Env,
  now: number,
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
      await runHandover(env, row, now);
  if (work.pressure === 1) await runPressure(env, now);
  if (work.halted === 1) throw new Error("replica_automation_halted");
}
