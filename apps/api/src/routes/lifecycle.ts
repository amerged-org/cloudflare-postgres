// SPDX-License-Identifier: Apache-2.0
import { createRoute, z, type RouteConfig } from "@hono/zod-openapi";
import {
  DatabaseId,
  ErrorBody,
  NodeId,
  OperationId,
  ProvenSleepRecord,
  RegionId,
  Timestamp,
} from "@pgcf/contracts";
import { ApiError } from "../api-error.ts";
import type { ApiApp } from "../app.ts";
import {
  listDatabaseMoves,
  startDatabaseMove,
} from "../domain/database-moves.ts";
import {
  readReplica,
  removeReplica,
  REPLICA_STATUSES,
  startReplica,
  turnReplica,
} from "../domain/database-replicas.ts";
import {
  cancelNodeHandover,
  readNodeHandover,
  scheduleNodeHandover,
  setReplicaAutomation,
} from "../domain/replica-automation.ts";
import { nodeLossStatus } from "../domain/node-loss.ts";
import { acknowledgeReinstallOverride } from "../domain/reinstall-guard.ts";
import type { ApiContext } from "../env.ts";
import { requireAdminRead, requireScope } from "../middleware/auth.ts";

const json = (schema: z.ZodType) => ({ "application/json": { schema } });
const errors = {
  400: { description: "Invalid request", content: json(ErrorBody) },
  401: { description: "Invalid credentials", content: json(ErrorBody) },
  403: {
    description: "Administrator scope required",
    content: json(ErrorBody),
  },
  404: { description: "Resource unavailable", content: json(ErrorBody) },
  409: { description: "State conflict", content: json(ErrorBody) },
};
const responses = (
  schema: z.ZodType,
  status = 200,
  description = "Result",
) => ({
  ...errors,
  [status]: { description, content: json(schema) },
});
const body = (schema: z.ZodType) => ({ required: true, content: json(schema) });
const security = [{ bearerAuth: [] }];
function register(
  app: ApiApp,
  route: RouteConfig,
  handler: (c: ApiContext) => Promise<Response>,
) {
  app.openapi(createRoute(route), handler);
}

const MoveRequest = z.strictObject({
  target_node_id: NodeId.describe(
    "A different node in the database's region that serves the database next. Same-node moves are refused before creating work.",
  ),
});
const DatabaseMove = z
  .strictObject({
    operation: OperationId,
    database_id: DatabaseId,
    source_node_id: NodeId,
    target_node_id: NodeId,
    status: z
      .enum(["proving", "restoring", "done", "failed"])
      .describe(
        "proving: the source proves its sleep. restoring: the target restores the next storage generation while the source still serves the database. done: the target is ready and serves the database. failed: see failure; the database stays with the source.",
      ),
    failure: z
      .string()
      .nullable()
      .describe("The class of the failure, such as no_recovery_point."),
    source_storage_generation: z.number().int().min(1),
    target_storage_generation: z.number().int().min(2).nullable(),
    created_at: Timestamp,
    updated_at: Timestamp,
    completed_at: Timestamp.nullable(),
  })
  .meta({ id: "DatabaseMove" });
const ReplicaRequest = z.strictObject({
  standby_node_id: NodeId.describe(
    "A different node in the database's region that holds the standby.",
  ),
});
const FailoverRequest = z.strictObject({
  accept_unconfirmed_commits: z
    .literal(true)
    .describe(
      "States that commits which did not wait for the standby may be lost: those of a session, role or database with `synchronous_commit` below `on`, and those whose wait was cancelled.",
    ),
});
const DatabaseReplica = z
  .strictObject({
    operation: OperationId,
    database_id: DatabaseId,
    primary_node_id: NodeId,
    standby_node_id: NodeId,
    storage_generation: z
      .number()
      .int()
      .min(2)
      .describe("The storage generation of the standby."),
    status: z
      .enum(REPLICA_STATUSES)
      .describe(
        "building: the standby is made. arming: the primary is told to wait for it. synchronous: the primary's commits wait until it has them on disk, and it may take over; a commit does not wait if its session sets `synchronous_commit` below `on`, or if its wait is cancelled. degraded: the primary goes on alone. switching: the primary proves its sleep. fencing: proof is awaited that the primary is stopped. promoting: the standby takes over. withdrawing: a promotion is taken back. removing: the primary is told to wait for nobody. promoted: the standby serves the database. removed, failed: over.",
      ),
    epoch: z.number().int().min(1),
    failure: z.string().nullable(),
    primary: z
      .strictObject({
        state: z.string(),
        stream: z.string().nullable(),
        absent_since: Timestamp.nullable(),
        lag_bytes: z.number().int().min(0).nullable(),
        restart_pending: z.boolean().nullable(),
        gateway_pending: z
          .boolean()
          .nullable()
          .describe(
            "The primary's node still runs the gateway of an earlier release, and the standby cannot stream: remove the replica, run a maintenance cycle of the node and start it again.",
          ),
        received_at: Timestamp,
      })
      .nullable()
      .describe("What the primary's node said last."),
    standby: z
      .strictObject({
        state: z.string(),
        streaming: z.boolean().nullable(),
        timeline: z.number().int().min(1).nullable(),
        received_lsn: z.string().nullable(),
        replayed_lsn: z.string().nullable(),
        last_backup_at: Timestamp.nullable(),
        received_at: Timestamp,
      })
      .nullable()
      .describe("What the standby's node said last."),
    turn: z
      .strictObject({
        operation: OperationId,
        kind: z.enum(["switchover", "failover"]),
        cause: z
          .enum(["handover", "pressure"])
          .nullable()
          .describe("Why Cloudflare started it; null: an administrator did."),
      })
      .nullable()
      .describe("The newest switchover or failover."),
    automation: z
      .strictObject({
        maintenance: z.boolean(),
        pressure: z.boolean(),
        halted: z
          .string()
          .nullable()
          .describe(
            "Why Cloudflare starts no switchover of this replica any more: the last one it started was given up. Set the automation again to lift it.",
          ),
        revision: z
          .int()
          .min(0)
          .describe(
            "Counts every decision of an administrator and every halt. PUT .../replica/automation names the one it was decided on.",
          ),
      })
      .describe(
        "The switchovers Cloudflare may start itself. Both are off until an administrator sets them.",
      ),
    status_since: Timestamp,
    created_at: Timestamp,
    completed_at: Timestamp.nullable(),
  })
  .meta({ id: "DatabaseReplica" });
const ReplicaAutomationRequest = z.strictObject({
  expected_operation: OperationId.describe(
    "The `operation` of the replica the consent is for.",
  ),
  expected_revision: z
    .int()
    .min(0)
    .describe("`automation.revision` of that replica as it was read."),
  maintenance: z
    .boolean()
    .describe(
      "The database may be handed over in a window scheduled for its node with POST /v1/nodes/{id}/handover.",
    ),
  pressure: z
    .boolean()
    .describe(
      "The database may be handed over while its node is under sustained pressure by the action thresholds of its region's `capacity_alert_policy`, and the standby's node is below all of them. Without that policy nothing happens.",
    ),
});
const HandoverRequest = z.strictObject({
  expected_node_uid: z.uuid(),
  previous_handover: OperationId.nullable().describe(
    "`operation` of the node's newest handover as GET answers it, null when it has none. One handover follows each.",
  ),
  not_before: Timestamp.describe(
    "No switchover starts earlier. At most 30 days ahead.",
  ),
  not_after: Timestamp.describe(
    "The window lasts 20 minutes to 24 hours. No switchover starts in its last ten minutes.",
  ),
});
const NodeHandover = z
  .strictObject({
    operation: OperationId,
    node_id: NodeId,
    status: z
      .enum(["scheduled", "running", "done", "stopped", "expired", "cancelled"])
      .describe(
        "done: the node leads no replica any more that consents to `maintenance`. stopped: a switchover did not succeed, see `reason`; nothing more is handed over. expired: the window ended first.",
      ),
    reason: z.string().nullable(),
    not_before: Timestamp,
    not_after: Timestamp,
    handed_over: z
      .array(DatabaseId)
      .max(200)
      .describe("The databases this handover moved to their standbys."),
    waiting: z
      .array(
        z.strictObject({
          database_id: DatabaseId,
          status: z.enum(REPLICA_STATUSES),
          waits_for: z
            .string()
            .nullable()
            .describe(
              "What the next switchover of this database lacks now; null: nothing, it waits for its turn.",
            ),
        }),
      )
      .max(200),
    remaining: z
      .strictObject({
        primaries_without_consent: z.number().int().min(0),
        standbys: z.number().int().min(0),
        databases_without_replica: z.number().int().min(0),
      })
      .describe(
        "What a handover leaves on the node. A replica of either kind refuses the node's maintenance; a database without one is down while the node restarts.",
      ),
    created_at: Timestamp,
    completed_at: Timestamp.nullable(),
  })
  .meta({ id: "NodeHandover" });
const NodeLossStatus = z
  .strictObject({
    node_id: NodeId,
    region_id: RegionId,
    declared_at: Timestamp,
    reason: z.string(),
    status: z
      .enum(["fencing", "fenced"])
      .describe("fenced: the Tunnel is deleted and the instance is stopped."),
    steps: z.strictObject({
      tunnel_deleted_at: Timestamp.nullable(),
      power_off_requested_at: Timestamp.nullable(),
      powered_off_at: Timestamp.nullable(),
    }),
    error: z
      .string()
      .nullable()
      .describe("The class of the step that failed last."),
    databases: z
      .array(
        z.strictObject({
          id: DatabaseId,
          storage_generation: z.number().int().min(1),
          recovery_point: z
            .strictObject({
              state: z.string(),
              proven_sleep: ProvenSleepRecord.nullable(),
              backup: z
                .strictObject({
                  backup_id: z.string(),
                  timeline: z.number().int(),
                  completed_at: Timestamp,
                })
                .nullable(),
              observed_at: Timestamp,
            })
            .nullable(),
        }),
      )
      .max(200),
    reinstall: z.strictObject({
      blocked: z
        .array(DatabaseId)
        .describe(
          "Databases without a proven-sleep record: reinstalling would overwrite WAL that may never have reached R2.",
        ),
      overridden: z.boolean(),
    }),
  })
  .meta({ id: "NodeLossStatus" });
const ReinstallOverrideRequest = z.strictObject({
  reason: z.string().trim().min(1).max(500),
});
const ReinstallOverride = z
  .strictObject({
    node_id: NodeId,
    overridden: z.literal(true),
    reason: z.string(),
    acknowledged_at: Timestamp,
  })
  .meta({ id: "NodeReinstallOverride" });

export function registerLifecycle(app: ApiApp): void {
  register(
    app,
    {
      method: "post",
      path: "/v1/databases/{id}/move",
      security,
      tags: ["Nodes"],
      summary: "Move a database to another node under the same ID",
      description:
        "Starts a move: the source proves the sleep of the database and holds its connections with 57P03, and the target restores the newest base backup and the WAL up to the source's proven end under the next storage generation. Until the target reports the database ready the source keeps serving it, and a move that fails leaves it there. D1 then switches the database to the target and the source removes its volume. The same request again returns the running move; another target is refused with `mutation_in_progress` while one runs. 409: the database is deleted or not settled, a node is lost or fenced, or the target is not open for placement, has no fresh observation or no room (`node_capacity`, retry later).",
      request: {
        params: z.object({ id: DatabaseId }),
        body: body(MoveRequest),
      },
      responses: responses(DatabaseMove, 202, "Move started or running"),
    },
    async (c) => {
      await requireScope(c, "admin");
      const request = MoveRequest.parse(await c.req.json());
      return c.json(
        await startDatabaseMove(c.env, {
          databaseId: DatabaseId.parse(c.req.param("id")),
          targetNodeId: request.target_node_id,
        }),
        202,
      );
    },
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/databases/{id}/moves",
      security,
      tags: ["Nodes"],
      summary: "List the moves of a database",
      description: "The newest 20 moves, newest first.",
      request: { params: z.object({ id: DatabaseId }) },
      responses: responses(
        z.strictObject({ data: z.array(DatabaseMove).max(20) }),
      ),
    },
    async (c) => {
      await requireAdminRead(c);
      const id = DatabaseId.parse(c.req.param("id"));
      const exists = await c.env.DB.prepare(
        "SELECT 1 found FROM databases WHERE id=?",
      )
        .bind(id)
        .first();
      if (!exists) throw new ApiError("not_found", "Database not found");
      return c.json({ data: await listDatabaseMoves(c.env.DB, id) });
    },
  );
  const replica = z.object({ id: DatabaseId });
  register(
    app,
    {
      method: "post",
      path: "/v1/databases/{id}/replica",
      security,
      tags: ["Nodes"],
      summary: "Start a standby of a database on another node of its region",
      description:
        "Builds a standby from the newest base backup, streams the WAL to it and, once it has caught up, makes every commit of the primary wait for it. The primary restarts once. The standby is not billed. The same request again answers with the running replica; another node is refused. 409: the database may sleep, is not awake and settled, has no base backup, or a node is lost, has no qualified release or no room (`node_capacity`).",
      request: { params: replica, body: body(ReplicaRequest) },
      responses: responses(DatabaseReplica, 202, "Replica started or running"),
    },
    async (c) => {
      await requireScope(c, "admin");
      const request = ReplicaRequest.parse(await c.req.json());
      return c.json(
        await startReplica(c.env, {
          databaseId: DatabaseId.parse(c.req.param("id")),
          standbyNodeId: request.standby_node_id,
        }),
        202,
      );
    },
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/databases/{id}/replica",
      security,
      tags: ["Nodes"],
      summary: "Read the replica of a database",
      description:
        "The newest replica of the database, running or over, with what both nodes said last. 404: it never had one.",
      request: { params: replica },
      responses: responses(DatabaseReplica),
    },
    async (c) => {
      await requireAdminRead(c);
      const found = await readReplica(
        c.env.DB,
        DatabaseId.parse(c.req.param("id")),
      );
      if (!found)
        throw new ApiError("not_found", "The database has no replica");
      return c.json(found);
    },
  );
  register(
    app,
    {
      method: "delete",
      path: "/v1/databases/{id}/replica",
      security,
      tags: ["Nodes"],
      summary: "Remove the replica of a database",
      description:
        "Withdraws the standby's right to take over, frees the primary from waiting for it and removes the standby's volume. A switchover that is promoting is taken back once the standby is proven stopped. 409: a failover is running.",
      request: { params: replica },
      responses: responses(DatabaseReplica, 202, "Removal started or running"),
    },
    async (c) => {
      await requireScope(c, "admin");
      return c.json(
        await removeReplica(c.env, DatabaseId.parse(c.req.param("id"))),
        202,
      );
    },
  );
  for (const [kind, summary, description] of [
    [
      "switchover",
      "Hand a database over to its standby",
      "The primary stops cleanly and proves its last write; the standby is promoted once it holds that write. Sessions end and the new ones reach the standby's node. It loses no acknowledged write. If the primary cannot prove its sleep it serves on. 409: the replica is not `synchronous`, or a node is not ready.",
    ],
    [
      "failover",
      "Fail a database over to its standby",
      "The primary is retired first: its node confirms that, or is declared lost and powered off. Only then is the standby promoted. Until that proof the database stays down. It cannot be taken back. Commits that waited for the standby are kept; one that did not wait may be lost, which the request has to accept. Prefer a switchover while the primary serves. 409: the replica is not `synchronous`, or its standby is not ready.",
    ],
  ] as const)
    register(
      app,
      {
        method: "post",
        path: `/v1/databases/{id}/replica/${kind}`,
        security,
        tags: ["Nodes"],
        summary,
        description,
        request: {
          params: replica,
          ...(kind === "failover" ? { body: body(FailoverRequest) } : {}),
        },
        responses: responses(DatabaseReplica, 202, "Started or running"),
      },
      async (c) => {
        await requireScope(c, "admin");
        if (kind === "failover") FailoverRequest.parse(await c.req.json());
        return c.json(
          await turnReplica(c.env, DatabaseId.parse(c.req.param("id")), kind),
          202,
        );
      },
    );
  register(
    app,
    {
      method: "put",
      path: "/v1/databases/{id}/replica/automation",
      security,
      tags: ["Nodes"],
      summary: "Set which causes may hand a database over by themselves",
      description:
        "Consents to switchovers that Cloudflare starts itself, and lifts a halt. Each is the switchover of POST /v1/databases/{id}/replica/switchover: sessions end once, and no acknowledged write is lost. A failover never starts by itself. The consent ends with the replica, so after a switchover the next replica needs its own. A switchover that already runs goes on. The same request again answers as before. 409: another replica, another decision or a halt came since `expected_revision` was read.",
      request: { params: replica, body: body(ReplicaAutomationRequest) },
      responses: responses(DatabaseReplica),
    },
    async (c) => {
      await requireScope(c, "admin");
      const request = ReplicaAutomationRequest.parse(await c.req.json());
      return c.json(
        await setReplicaAutomation(c.env, DatabaseId.parse(c.req.param("id")), {
          replica: request.expected_operation,
          revision: request.expected_revision,
          maintenance: request.maintenance,
          pressure: request.pressure,
        }),
      );
    },
  );
  const node = z.object({ id: NodeId });
  register(
    app,
    {
      method: "post",
      path: "/v1/nodes/{id}/handover",
      security,
      tags: ["Nodes"],
      summary: "Schedule the handover of a node's replicated databases",
      description:
        "In the window, Cloudflare switches the databases that the node leads and that consent to `maintenance` over to their standbys, one at a time. It touches no other database, closes no placement and orders no maintenance. A database whose primary cannot prove its last write stays where it is, and stops the handover. A busy one is tried again every five minutes. The same request again answers with the handover it scheduled, also when that is over, and schedules no other. 409: another handover followed `previous_handover`, one is open in the region, the node is lost, or nothing on it consents or the automation of a database is halted.",
      request: { params: node, body: body(HandoverRequest) },
      responses: responses(NodeHandover, 202, "Handover scheduled or running"),
    },
    async (c) => {
      await requireScope(c, "admin");
      const request = HandoverRequest.parse(await c.req.json());
      return c.json(
        await scheduleNodeHandover(c.env, {
          nodeId: NodeId.parse(c.req.param("id")),
          nodeUid: request.expected_node_uid,
          previous: request.previous_handover,
          notBefore: request.not_before,
          notAfter: request.not_after,
        }),
        202,
      );
    },
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/nodes/{id}/handover",
      security,
      tags: ["Nodes"],
      summary: "Read the handover of a node",
      description:
        "The open handover of the node, or its newest one: what was handed over, what waits and for what, and what stays on the node. 404: it never had one.",
      request: { params: node },
      responses: responses(NodeHandover),
    },
    async (c) => {
      await requireAdminRead(c);
      const found = await readNodeHandover(
        c.env.DB,
        NodeId.parse(c.req.param("id")),
      );
      if (!found) throw new ApiError("not_found", "The node has no handover");
      return c.json(found);
    },
  );
  register(
    app,
    {
      method: "delete",
      path: "/v1/nodes/{id}/handover/{operation}",
      security,
      tags: ["Nodes"],
      summary: "Cancel a handover of a node",
      description:
        "No further switchover starts. One that runs goes on to its end. Databases already handed over stay where they are. A handover that is over is answered as it is. Only the named one is cancelled, never a later one. 404: the node has no such handover.",
      request: { params: node.extend({ operation: OperationId }) },
      responses: responses(NodeHandover),
    },
    async (c) => {
      await requireScope(c, "admin");
      return c.json(
        await cancelNodeHandover(
          c.env,
          NodeId.parse(c.req.param("id")),
          OperationId.parse(c.req.param("operation")),
        ),
      );
    },
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/nodes/{id}/loss",
      security,
      tags: ["Nodes"],
      summary: "Read the fencing and the recovery points of a lost node",
      description:
        "Where the fence of a node declared lost stands (Tunnel deleted, instance powered off, instance confirmed stopped) and, for each database on it, the proven-sleep record and newest base backup its node last reported. 404 until the node was declared lost with POST /v1/nodes/{id}/mark-lost.",
      request: { params: z.object({ id: NodeId }) },
      responses: responses(NodeLossStatus),
    },
    async (c) => {
      await requireAdminRead(c);
      const status = await nodeLossStatus(
        c.env.DB,
        NodeId.parse(c.req.param("id")),
      );
      if (!status)
        throw new ApiError("not_found", "The node was not declared lost");
      return c.json(status);
    },
  );
  register(
    app,
    {
      method: "post",
      path: "/v1/nodes/{id}/reinstall-override",
      security,
      tags: ["Nodes"],
      summary:
        "Acknowledge that reinstalling a lost node may overwrite unarchived WAL",
      description:
        "A lost node's instance is not reinstalled, and AddNode does not run in recover mode on it, while a database on it has no proven-sleep record. This acknowledges that data may be lost for good. The answer to a repeat is the first acknowledgement. 409: the node was not declared lost.",
      request: {
        params: z.object({ id: NodeId }),
        body: body(ReinstallOverrideRequest),
      },
      responses: responses(ReinstallOverride),
    },
    async (c) => {
      const auth = await requireScope(c, "admin");
      const request = ReinstallOverrideRequest.parse(await c.req.json());
      const nodeId = NodeId.parse(c.req.param("id"));
      return c.json(
        await acknowledgeReinstallOverride(
          c.env.DB,
          nodeId,
          auth.id,
          request.reason,
          Date.now(),
        ),
      );
    },
  );
}
