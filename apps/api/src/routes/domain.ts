// SPDX-License-Identifier: Apache-2.0
import { createRoute, z, type RouteConfig } from "@hono/zod-openapi";
import {
  BackupCatalog,
  ConnectionUri,
  Database,
  DatabaseCreate,
  DatabaseIdleTime,
  DatabaseResize,
  DatabaseRestore,
  DatabaseRestoreInPlace,
  DatabaseReplacementHistory,
  DatabaseRestored,
  DatabaseId,
  DatabaseListQuery,
  DatabasePowerChange,
  DatabaseWithOperation,
  ErrorBody,
  IdempotencyKey,
  ListQuery,
  Operation,
  OperationId,
  Role,
  RoleCreate,
  RoleDeleteQuery,
  RoleName,
  RoleUpdate,
  listEnvelope,
} from "@pgcf/contracts";
import type { ApiApp } from "../app.ts";
import type { ApiContext } from "../env.ts";
import { ApiError } from "../api-error.ts";
import { getAuth } from "../middleware/auth.ts";
import { restoreDatabase } from "../domain/restore.ts";
import {
  startDatabaseReplacement,
  replacementHistory,
} from "../domain/database-replacements.ts";
import { archiveSummary, backupCatalog } from "../domain/archive.ts";
import {
  createDatabase,
  deleteDatabase,
  listDatabaseOperations,
  listDatabases,
  resizeDatabase,
  setDatabaseIdleTime,
} from "../domain/databases.ts";
import { changePower } from "../domain/lifecycle.ts";
import {
  databaseForRequest,
  databaseView,
  operationForRequest,
  operationView,
} from "../domain/rows.ts";
import {
  connectionUri,
  createRole,
  deleteRole,
  listRoles,
  resetPassword,
  updateRole,
} from "../domain/roles.ts";

const json = (schema: z.ZodType) => ({ "application/json": { schema } });
const errors = {
  400: { description: "Invalid request", content: json(ErrorBody) },
  401: { description: "Invalid credentials", content: json(ErrorBody) },
  403: { description: "Insufficient scope", content: json(ErrorBody) },
  404: { description: "Resource not found", content: json(ErrorBody) },
  409: {
    description:
      "Conflict: error.details.reason names the cause; a Retry-After header marks a refusal that clears by itself",
    content: json(ErrorBody),
  },
  500: { description: "Internal server error", content: json(ErrorBody) },
  503: {
    description: "Capacity unavailable now; retry after the Retry-After delay",
    content: json(ErrorBody),
  },
};
const responses = (schema: z.ZodType, status = 200) => ({
  ...errors,
  [status]: {
    description: status === 202 ? "Operation accepted" : "Successful response",
    content: json(schema),
  },
});
const jsonExample = (schema: z.ZodType, name: string, value: unknown) => ({
  "application/json": { schema, examples: { [name]: { value } } },
});
/** Illustrative values only; they show the shape and are never served as data. */
const exampleDatabase = {
  id: "ab12cd34ef56gh78ij90",
  project_id: "prj_abcdefghij1234567890",
  region_id: "eu-1",
  node_id: "nod_abcdefghij1234567890",
  name: "orders",
  size_class_id: "small",
  resources: { memory_mib: 1024, cpu_millicores: 500, storage_gib: 5 },
  sleep_after_seconds: 300,
  effective_sleep_after_seconds: 300,
  desired_state: "running",
  observed_state: "ready",
  suspension_reason: null,
  generation: 6,
  storage_generation: 1,
  observed_generation: 5,
  status_message: null,
  health: {
    archiving: "ok",
    since: "2030-01-01T09:00:00.000Z",
    backup: { status: "ok", last_base_backup_at: "2030-01-01T03:00:00.000Z" },
    disk: { status: "ok", used_ratio: 0.12 },
  },
  storage: {
    used_bytes: 644245094,
    allocated_bytes: 5368709120,
    observed_at: "2030-01-01T09:29:30.000Z",
  },
  created_at: "2030-01-01T08:00:00.000Z",
  updated_at: "2030-01-01T09:30:00.000Z",
};
const exampleRoleDeletion = {
  database: exampleDatabase,
  operation: {
    id: "op_abcdefghij1234567890",
    kind: "database.role.delete",
    status: "pending",
    project_id: "prj_abcdefghij1234567890",
    database_id: "ab12cd34ef56gh78ij90",
    generation: 6,
    error: null,
    created_at: "2030-01-01T09:30:00.000Z",
    updated_at: "2030-01-01T09:30:00.000Z",
    completed_at: null,
  },
};
const exampleRoleDeletionFailed = {
  ...exampleRoleDeletion,
  operation: {
    ...exampleRoleDeletion.operation,
    status: "failed",
    error: {
      code: "role_not_droppable",
      message:
        "The role owns objects or holds privileges and cannot be dropped; it stays unable to log in until they are removed",
    },
    updated_at: "2030-01-01T09:30:06.000Z",
    completed_at: "2030-01-01T09:30:06.000Z",
  },
};
const exampleRole = {
  database_id: "ab12cd34ef56gh78ij90",
  name: "report_a1b2c3",
  owner: false,
  password_revision: 1,
  created_at: "2030-01-01T09:00:00.000Z",
  updated_at: "2030-01-01T09:00:00.000Z",
  valid_until: "2030-01-01T10:00:00.000Z",
  connection_limit: 5,
  member_of: ["reader"],
  bypass_rls: false,
};
const security = [{ bearerAuth: [] }];
/** Whether a route requires the key is decided by requiredIdempotentPublicRoutes alone. */
const headers = z.object({ "Idempotency-Key": IdempotencyKey.optional() });
const params = z.object({ id: DatabaseId });
const roleParams = z.object({ id: DatabaseId, name: RoleName });
const body = (schema: z.ZodType) => ({ required: true, content: json(schema) });
function register(
  app: ApiApp,
  route: RouteConfig,
  handler: (c: ApiContext) => Promise<Response>,
): void {
  app.openapi(createRoute(route), handler);
}

export function registerDomain(app: ApiApp): void {
  register(
    app,
    {
      method: "post",
      path: "/v1/databases",
      security,
      tags: ["Databases"],
      request: { headers, body: body(DatabaseCreate) },
      responses: responses(DatabaseWithOperation, 202),
    },
    async (c) => createDatabase(c, DatabaseCreate.parse(await c.req.json())),
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/databases",
      security,
      tags: ["Databases"],
      request: {
        query: DatabaseListQuery,
      },
      responses: responses(listEnvelope(Database)),
    },
    listDatabases,
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/databases/{id}",
      security,
      tags: ["Databases"],
      description:
        "Reads one database, a deleted one too: it is answered with 200 and `desired_state: deleted` (`observed_state` is `deleting` until the region has confirmed the removal, then `deleted`). 404 means an unknown ID or a database of another project.",
      request: { params },
      responses: responses(Database),
    },
    async (c) => {
      await getAuth(c);
      return c.json(
        databaseView(
          await databaseForRequest(
            c,
            DatabaseId.parse(c.req.param("id")),
            true,
          ),
        ),
      );
    },
  );
  register(
    app,
    {
      method: "patch",
      path: "/v1/databases/{id}",
      security,
      tags: ["Databases"],
      request: { headers, params, body: body(DatabaseResize) },
      responses: responses(DatabaseWithOperation, 202),
    },
    async (c) =>
      resizeDatabase(
        c,
        DatabaseId.parse(c.req.param("id")),
        DatabaseResize.parse(await c.req.json()),
      ),
  );
  register(
    app,
    {
      method: "put",
      path: "/v1/databases/{id}/idle-time",
      security,
      tags: ["Databases"],
      description:
        "Sets the database's own idle time before it sleeps (`sleep_after_seconds`, 60 to 900 s); null hands it back to the size class, whose null is always warm. The answer is the database with the `effective_sleep_after_seconds` that now applies. It is accepted in every state but deleted, also while another change is in progress, creates no operation and no new generation, and applies from the next idle check.",
      request: { headers, params, body: body(DatabaseIdleTime) },
      responses: responses(Database),
    },
    async (c) =>
      setDatabaseIdleTime(
        c,
        DatabaseId.parse(c.req.param("id")),
        DatabaseIdleTime.parse(await c.req.json()),
      ),
  );
  register(
    app,
    {
      method: "post",
      path: "/v1/databases/{id}/restore",
      security,
      tags: ["Backups"],
      request: { headers, params, body: body(DatabaseRestore) },
      responses: responses(DatabaseRestored, 202),
    },
    async (c) =>
      restoreDatabase(
        c,
        DatabaseId.parse(c.req.param("id")),
        DatabaseRestore.parse(await c.req.json()),
      ),
  );
  register(
    app,
    {
      method: "post",
      path: "/v1/databases/{id}/restore-in-place",
      security,
      tags: ["Backups"],
      request: { headers, params, body: body(DatabaseRestoreInPlace) },
      responses: responses(DatabaseWithOperation, 202),
    },
    async (c) =>
      startDatabaseReplacement(
        c,
        DatabaseId.parse(c.req.param("id")),
        DatabaseRestoreInPlace.parse(await c.req.json()),
      ),
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/databases/{id}/restores/in-place",
      security,
      tags: ["Backups"],
      request: { params },
      responses: responses(listEnvelope(DatabaseReplacementHistory)),
    },
    (c) => replacementHistory(c, DatabaseId.parse(c.req.param("id"))),
  );
  for (const action of ["suspend", "resume"] as const)
    register(
      app,
      {
        method: "post",
        path: `/v1/databases/{id}/${action}`,
        security,
        tags: ["Databases"],
        description:
          "The optional expected_generation precondition requires the current database generation, including when the requested power state already holds. A mismatch returns 409 conflict with error.details.reason generation_changed. Repeating an accepted request with the same Idempotency-Key and body returns its original operation even after the generation advances; retain that original body and key after an unknown outcome. An omitted body preserves unconditional power intent.",
        request: {
          headers,
          params,
          body: {
            required: false,
            // A plain schema documents the contract without installing Hono's JSON
            // validator, which rejects a legacy empty body with a JSON Content-Type.
            content: {
              "application/json": {
                // Retain every field but drop the root component metadata: this schema
                // is inline, so it must not refer to document-root definitions.
                schema: z.toJSONSchema(DatabasePowerChange.omit({}), {
                  target: "draft-2020-12",
                }),
              },
            },
          } as NonNullable<RouteConfig["request"]>["body"],
        },
        responses: responses(DatabaseWithOperation, 202),
      },
      async (c) => {
        const text = await c.req.text();
        const parsed = DatabasePowerChange.safeParse(
          text === "" ? {} : JSON.parse(text),
        );
        if (!parsed.success)
          throw new ApiError("invalid_request", "Invalid power change request");
        return changePower(
          c,
          DatabaseId.parse(c.req.param("id")),
          action,
          parsed.data,
        );
      },
    );
  register(
    app,
    {
      method: "delete",
      path: "/v1/databases/{id}",
      security,
      tags: ["Databases"],
      request: { headers, params },
      responses: responses(DatabaseWithOperation, 202),
    },
    async (c) => deleteDatabase(c, DatabaseId.parse(c.req.param("id"))),
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/databases/{id}/roles",
      security,
      tags: ["Roles"],
      request: { params },
      responses: responses(listEnvelope(Role)),
    },
    async (c) => listRoles(c, DatabaseId.parse(c.req.param("id"))),
  );
  register(
    app,
    {
      method: "post",
      path: "/v1/databases/{id}/roles",
      security,
      tags: ["Roles"],
      description:
        "Creates a login role and answers 201 with it. The service generates its password; an integrator key reads it with the connection URI. Optional attributes: `valid_until` (a time in the future, applied at whole seconds, truncated; PostgreSQL's VALID UNTIL: from then on the role cannot log in, and an expired credential does not wake a hibernated database), `connection_limit` (1 to 10000, PostgreSQL's CONNECTION LIMIT), `member_of` (up to 8 other live roles of this database, never `app`), `membership_options` (both booleans `inherit` and `set`, applied to every membership; omission means true/true and ADMIN is always false; options require nonempty member_of) and `bypass_rls` (PostgreSQL's BYPASSRLS). A database holds at most 100 roles; a deleted role counts until PostgreSQL has confirmed its removal. The role is registered at once and can connect when the database's `observed_generation` has reached its `generation`. An Idempotency-Key is required; a replay returns the retained result, also after `valid_until` has passed.",
      request: {
        headers,
        params,
        body: {
          required: true,
          content: jsonExample(RoleCreate, "temporary", {
            name: "report_a1b2c3",
            valid_until: "2030-01-01T10:00:00.000Z",
            connection_limit: 5,
            member_of: ["reader"],
          }),
        },
      },
      responses: {
        ...responses(Role, 201),
        201: {
          description: "Role created",
          content: jsonExample(Role, "created", exampleRole),
        },
      },
    },
    async (c) =>
      createRole(
        c,
        DatabaseId.parse(c.req.param("id")),
        RoleCreate.parse(await c.req.json()),
      ),
  );
  register(
    app,
    {
      method: "post",
      path: "/v1/databases/{id}/roles/{name}/reset-password",
      security,
      tags: ["Roles"],
      request: { headers, params: roleParams },
      responses: responses(Role),
    },
    async (c) =>
      resetPassword(
        c,
        DatabaseId.parse(c.req.param("id")),
        RoleName.parse(c.req.param("name")),
      ),
  );
  register(
    app,
    {
      method: "patch",
      path: "/v1/databases/{id}/roles/{name}",
      security,
      tags: ["Roles"],
      description:
        "Sets the `connection_limit` of a live role: an integer from 1 to the `max_connections` of the database's size class. The owner `app` cannot be changed. The password stays; the role's `password_revision` and the database's `generation` rise, and once `observed_generation` has reached `generation` PostgreSQL enforces the new limit for new connections, with the same credential. A limit the role already has changes nothing and answers 200 with the role. An Idempotency-Key is required.",
      request: {
        headers,
        params: roleParams,
        body: {
          required: true,
          content: jsonExample(RoleUpdate, "limit", { connection_limit: 10 }),
        },
      },
      responses: {
        ...responses(Role),
        200: {
          description: "Role updated",
          content: jsonExample(Role, "updated", {
            ...exampleRole,
            password_revision: 2,
            connection_limit: 10,
          }),
        },
      },
    },
    async (c) =>
      updateRole(
        c,
        DatabaseId.parse(c.req.param("id")),
        RoleName.parse(c.req.param("name")),
        RoleUpdate.parse(await c.req.json()),
      ),
  );
  register(
    app,
    {
      method: "delete",
      path: "/v1/databases/{id}/roles/{name}",
      security,
      tags: ["Roles"],
      description:
        "Deletes a role. From the moment the request is accepted the role cannot connect: the edge refuses it and it is no longer listed. The answer is 202 with an operation of kind `database.role.delete`. The region sets the role to NOLOGIN, ends its sessions and drops it; the operation succeeds when PostgreSQL has confirmed that. Optional query `reassign_owned_to` names a live role of the same database to receive owned objects (`REASSIGN OWNED BY` + `DROP OWNED BY`) before `DROP ROLE`. The transfer is all or nothing, and it also revokes every privilege the deleted role holds in the database, including those it granted on to other roles. If it fails, for example because another session locks an owned object the role owns more objects than PostgreSQL can lock in one transaction, or the transfer takes longer than 4 seconds, nothing is transferred and the operation fails with `role_not_droppable`. A repeated request without the parameter keeps the role named before. A role that owns objects or holds privileges cannot be dropped without reassigning or removing them: the operation then fails with `role_not_droppable` while the role stays unable to log in; remove those objects or pass `reassign_owned_to`, then delete the role again, which starts a new operation. A hibernated database applies the removal at its next wake; the operation succeeds at once, because the role is already unroutable, and deleting the role again once the database runs starts an operation that reports what PostgreSQL did. The owner `app` cannot be deleted, and neither can a role that other roles are `member_of` until they are deleted. The name can be created again once the removal is confirmed. An Idempotency-Key is required; another request for a role whose removal is in progress returns the same operation, or 409 `mutation_in_progress` if it names another `reassign_owned_to`.",
      request: { headers, params: roleParams, query: RoleDeleteQuery },
      responses: {
        ...responses(DatabaseWithOperation, 202),
        202: {
          description: "Operation accepted",
          content: {
            "application/json": {
              schema: DatabaseWithOperation,
              examples: {
                accepted: { value: exampleRoleDeletion },
                "not droppable": { value: exampleRoleDeletionFailed },
              },
            },
          },
        },
      },
    },
    async (c) =>
      deleteRole(
        c,
        DatabaseId.parse(c.req.param("id")),
        RoleName.parse(c.req.param("name")),
        RoleDeleteQuery.parse(c.req.query()).reassign_owned_to,
      ),
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/databases/{id}/roles/{name}/connection-uri",
      security,
      tags: ["Roles"],
      description:
        "A password-bearing integrator response requires a credential disclosure audit record. An unavailable audit write returns 500. Administrator responses omit the password.",
      request: { params: roleParams },
      responses: responses(ConnectionUri),
    },
    async (c) =>
      connectionUri(
        c,
        DatabaseId.parse(c.req.param("id")),
        RoleName.parse(c.req.param("name")),
      ),
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/operations/{id}",
      security,
      tags: ["Operations"],
      request: { params: z.object({ id: OperationId }) },
      responses: responses(Operation),
    },
    async (c) => {
      await getAuth(c);
      return c.json(
        operationView(
          await operationForRequest(c, OperationId.parse(c.req.param("id"))),
        ),
      );
    },
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/databases/{id}/operations",
      security,
      tags: ["Operations"],
      description:
        "Lists every operation of the database, newest first, in the view of `GET /v1/operations/{id}`: the ones you started and the ones PGCF starts itself (idle sleep, wake). A deleted database keeps its operations readable. `limit` is 1 to 100 and `cursor` is the `next_cursor` of the previous page.",
      request: { params, query: ListQuery },
      responses: responses(listEnvelope(Operation)),
    },
    async (c) => listDatabaseOperations(c, DatabaseId.parse(c.req.param("id"))),
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/databases/{id}/archive",
      security,
      tags: ["Backups"],
      request: { params },
      responses: responses(
        z
          .object({
            database_id: DatabaseId,
            base_backup_count: z.number().int().nonnegative(),
            wal_count: z.number().int().nonnegative(),
            bytes: z.number().int().nonnegative(),
          })
          .meta({ id: "ArchiveSummary" }),
      ),
    },
    async (c) => archiveSummary(c, DatabaseId.parse(c.req.param("id"))),
  );
  register(
    app,
    {
      method: "get",
      path: "/v1/databases/{id}/backups",
      security,
      tags: ["Backups"],
      description:
        "Reads the window a restore can reach and the base backups it can start from, from the catalog the restore path reads. `earliest_restorable_time` is when the oldest restorable base backup finished; `latest_restorable_time` is when the newest archived WAL segment was uploaded, an upper bound. Both are null, with no base backups, while the archive holds no complete base backup with its WAL chain, cannot be read completely, or belongs to a deleted database past its retention. A deleted database inside its retention is read like a live one.",
      request: { params },
      responses: responses(BackupCatalog),
    },
    async (c) => backupCatalog(c, DatabaseId.parse(c.req.param("id"))),
  );
}
