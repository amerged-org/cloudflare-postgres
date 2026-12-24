// SPDX-License-Identifier: Apache-2.0
import {
  NODE_STALE_MS,
  NodeOs,
  bytesToHex,
  type NodeInventory,
} from "@pgcf/contracts";
import {
  FleetRelease,
  FleetReleaseId,
  FleetNodeReleaseAssignment,
  FleetNodeReleaseStatus,
  FleetRegionReleaseStatus,
  RELEASE_BINARY_FILES,
  RELEASE_IMAGE_FILE,
  RELEASE_LOCK_FILE,
  fleetReleaseSpec,
  hostFileObjectKey,
  hostFilesSha256,
  releaseObjectKey,
  type FleetNodeReleaseUpdate,
  type FleetPinnedFile,
  type FleetRegionReleaseUpdate,
  type FleetReleaseRegistration,
  type FleetReleaseSpec,
} from "@pgcf/contracts/releases";
import { ApiError } from "../api-error.ts";
import type { ApiContext } from "../env.ts";
import { requireAdminRead, requireScope } from "../middleware/auth.ts";
import { withIdempotency } from "../middleware/idempotency.ts";
import { page } from "../platform/pagination.ts";
import { hintNode } from "./node-hints.ts";
import { releaseIsSigned } from "./release-signature.ts";
import {
  coldStorageNativeReleaseIds,
  combineNativeGuard,
  desiredReleaseSql,
  extendedReleaseAssignmentGuard,
  managedExtensionsAssignmentGuard,
  nodeRunsOsSql,
  replicationAssignmentGuard,
  sameOsSql,
  type NativeGuard,
} from "./native-capabilities.ts";

function canonical(value: unknown): string {
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  const object = value as Record<string, unknown>;
  return `{${Object.keys(object)
    .sort()
    .map((key) => `${JSON.stringify(key)}:${canonical(object[key])}`)
    .join(",")}}`;
}
async function sha256(text: string): Promise<string> {
  return bytesToHex(
    new Uint8Array(
      await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text)),
    ),
  );
}
const conflict = (message: string): never => {
  throw new ApiError("conflict", message);
};
interface ReleaseRow {
  id: string;
  spec_json: string;
  spec_sha256: string;
  approved_at: string;
}
function releaseRow(row: ReleaseRow): FleetRelease {
  return FleetRelease.parse({
    id: row.id,
    spec: JSON.parse(row.spec_json),
    spec_sha256: row.spec_sha256,
    approved_at: row.approved_at,
  });
}
async function release(db: D1Database, id: string): Promise<FleetRelease> {
  const row = await db
    .prepare(
      "SELECT id,spec_json,spec_sha256,approved_at FROM fleet_releases WHERE id=?",
    )
    .bind(id)
    .first<ReleaseRow>();
  if (!row) throw new ApiError("not_found", "Fleet release not found");
  return releaseRow(row);
}
export async function listFleetReleases(c: ApiContext): Promise<Response> {
  await requireAdminRead(c);
  const pagination = page(
      c,
      c.req.query(),
      (id) => FleetReleaseId.safeParse(id).success,
    ),
    where = pagination.where("approved_at", "id"),
    rows = await c.env.DB.prepare(
      `SELECT id,spec_json,spec_sha256,approved_at FROM fleet_releases WHERE ${where.sql} ORDER BY approved_at DESC,id DESC LIMIT ?`,
    )
      .bind(...where.bindings, pagination.limit + 1)
      .all<ReleaseRow>(),
    envelope = pagination.envelope(
      rows.results.map((row) => ({ ...row, created_at: row.approved_at })),
    );
  return c.json({ ...envelope, data: envelope.data.map(releaseRow) });
}
export async function getFleetRelease(
  c: ApiContext,
  id: string,
): Promise<Response> {
  await requireAdminRead(c);
  return c.json(await release(c.env.DB, id), 200);
}
/** The spec of a registration, with every URL named by this Worker's own delivery route. */
function registeredSpec(
  c: ApiContext,
  id: string,
  registration: FleetReleaseRegistration,
): FleetReleaseSpec {
  const origin = c.env.NODE_API_ORIGIN;
  if (origin === undefined)
    return conflict(
      "NODE_API_ORIGIN is not configured, so the release's URLs cannot be named",
    );
  try {
    return fleetReleaseSpec(origin, id, registration);
  } catch {
    return conflict("NODE_API_ORIGIN is not an https origin");
  }
}
const hex = (bytes: ArrayBuffer) => bytesToHex(new Uint8Array(bytes));
/**
 * A release is registered only when the archive bucket holds each of its six files, and each of
 * its host files by its digest, at the registered size and R2 itself verified the registered
 * sha256 when the file was uploaded (`x-amz-checksum-sha256`), so a mistyped version or a
 * half-finished upload is refused here and not at the install of a node.
 */
async function assertFilesStored(
  bucket: R2Bucket,
  id: string,
  spec: FleetReleaseSpec,
): Promise<void> {
  const pins: [string, { sha256: string; size_bytes: number }][] = [
    [releaseObjectKey(id, RELEASE_IMAGE_FILE), spec.image],
    [releaseObjectKey(id, RELEASE_LOCK_FILE), spec.os.package_lock],
    ...RELEASE_BINARY_FILES.map((file): [string, FleetPinnedFile] => [
      releaseObjectKey(id, file),
      spec.binaries[file],
    ]),
  ];
  // A host file is an object named by its digest; two files of the same bytes are one object.
  for (const file of spec.os.host_files)
    if (file.kind === "file")
      pins.push([hostFileObjectKey(id, file.sha256), file]);
  const stored = await Promise.all(pins.map(([key]) => bucket.head(key)));
  pins.forEach(([key, pin], index) => {
    const object = stored[index];
    if (!object) conflict(`${key} is not in the archive bucket`);
    else if (object.size !== pin.size_bytes)
      conflict(
        `${key} has ${object.size} bytes, not the registered ${pin.size_bytes}`,
      );
    else if (
      object.checksums.sha256 === undefined ||
      hex(object.checksums.sha256) !== pin.sha256
    )
      conflict(
        `${key} was not uploaded with the registered sha256 for R2 to verify`,
      );
  });
}
export async function approveFleetRelease(
  c: ApiContext,
  id: string,
  registration: FleetReleaseRegistration,
): Promise<Response> {
  await requireScope(c, "admin");
  // A node reports this digest of the files it holds, and the API compares it: a registration
  // that names another digest than its own list's would never be converged on.
  if (
    (await hostFilesSha256(registration.os.host_files)) !==
    registration.os.host_files_sha256
  )
    throw new ApiError(
      "invalid_request",
      "os.host_files_sha256 is not the digest of os.host_files",
    );
  const spec = registeredSpec(c, id, registration);
  // The release key signed this release or nobody did: a node is installed from the image of a
  // registered release, and an agent is updated to its binaries, so a spec whose signature is not
  // the key's signature of its own facts is refused before the bucket or the database is read.
  if (!(await releaseIsSigned(id, spec)))
    throw new ApiError(
      "invalid_request",
      "signature is not the release key's signature of this release's manifest (its id, image, binaries, package lock, snapshot and host files)",
    );
  const specJson = canonical(spec),
    hash = await sha256(specJson);
  const read = async () => {
    const current = await release(c.env.DB, id);
    if (current.spec_sha256 !== hash || canonical(current.spec) !== specJson)
      return conflict("An approved fleet release is immutable");
    return c.json(current, 200);
  };
  return withIdempotency(c, {
    replay: read,
    execute: async (lease) => {
      const known = await c.env.DB.prepare(
        "SELECT 1 FROM fleet_releases WHERE id=?",
      )
        .bind(id)
        .first();
      if (known === null) await assertFilesStored(c.env.ARCHIVE, id, spec);
      await c.env.DB.batch([
        c.env.DB.prepare(
          "INSERT INTO fleet_releases(id,spec_json,spec_sha256,approved_at) VALUES(?,?,?,?) ON CONFLICT(id) DO NOTHING",
        ).bind(id, specJson, hash, new Date().toISOString()),
        lease.completeStatement(id, 200, {
          sql: "EXISTS(SELECT 1 FROM fleet_releases WHERE id=? AND spec_sha256=? AND spec_json=?)",
          bindings: [id, hash, specJson],
        }),
      ]);
      return read();
    },
  });
}
export async function readFleetRegionRelease(db: D1Database, regionId: string) {
  const row = await db
    .prepare(
      "SELECT r.id region_id,f.revision,f.release_id desired_release_id,f.updated_at FROM regions r LEFT JOIN fleet_region_releases f ON f.region_id=r.id WHERE r.id=?",
    )
    .bind(regionId)
    .first();
  if (!row) throw new ApiError("not_found", "Region not found");
  return FleetRegionReleaseStatus.parse({
    ...row,
    revision: row.revision ?? 0,
  });
}
export async function getFleetRegionRelease(
  c: ApiContext,
  regionId: string,
): Promise<Response> {
  await requireAdminRead(c);
  return c.json(await readFleetRegionRelease(c.env.DB, regionId), 200);
}
/** The formats a region has used, which a release assigned in it has to be qualified for. */
async function requireAssignableFormats(
  c: ApiContext,
  regionId: string,
  releaseId: string,
): Promise<NativeGuard> {
  const native = combineNativeGuard(
    combineNativeGuard(
      extendedReleaseAssignmentGuard(c.env, regionId, releaseId),
      coldStorageNativeReleaseIds(c.env).includes(releaseId)
        ? { sql: "1=1", bindings: [] }
        : {
            sql: "EXISTS(SELECT 1 FROM regions WHERE id=? AND native_cold_storage_required=0)",
            bindings: [regionId],
          },
    ),
    combineNativeGuard(
      managedExtensionsAssignmentGuard(c.env, regionId, releaseId),
      replicationAssignmentGuard(c.env, regionId, releaseId),
    ),
  );
  if (!(await holds(c.env.DB, native)))
    throw new ApiError(
      "conflict",
      "This region has used formats requiring a qualified native release; downgrade is refused",
      { reason: "not_ready" },
    );
  return native;
}
const holds = async (db: D1Database, guard: NativeGuard) =>
  (await db
    .prepare(`SELECT 1 WHERE ${guard.sql}`)
    .bind(...guard.bindings)
    .first()) !== null;
/** The nodes that a release of the region reaches: alive, and without a release of their own. */
const followsRegion = `n.region_id=? AND n.lost_at IS NULL AND n.node_uid IS NOT NULL
  AND NOT EXISTS(SELECT 1 FROM node_losses l WHERE l.node_id=n.id)
  AND NOT EXISTS(SELECT 1 FROM fleet_node_releases own WHERE own.node_id=n.id AND own.release_id IS NOT NULL)`;
/**
 * Every node that follows the region runs the kernel and the packages of `releaseId`, as it last
 * said itself: which release the region holds, and whether the node has reached it, does not matter.
 * A node that has never said hello is being installed from the release the region holds.
 */
const regionKeepsOs = (regionId: string, releaseId: string): NativeGuard => ({
  sql: `NOT EXISTS(SELECT 1 FROM nodes n JOIN fleet_releases next ON next.id=?
      LEFT JOIN fleet_region_releases f ON f.region_id=n.region_id LEFT JOIN fleet_releases held ON held.id=f.release_id
    WHERE ${followsRegion} AND CASE WHEN n.os_boot_id IS NOT NULL OR n.reported_release_id IS NOT NULL THEN NOT (${nodeRunsOsSql("n", "next")})
      ELSE held.id IS NOT NULL AND NOT (${sameOsSql("held", "next")}) END)`,
  bindings: [releaseId, regionId],
});
const inMaintenance = `EXISTS(SELECT 1 FROM lifecycle_orders o
  WHERE o.node_id=n.id AND o.type='maintenance' AND o.closed_at IS NULL)`;
/** No node that follows the region has a maintenance cycle open. */
const regionIsNotInMaintenance = (regionId: string): NativeGuard => ({
  sql: `NOT EXISTS(SELECT 1 FROM nodes n WHERE ${followsRegion} AND ${inMaintenance})`,
  bindings: [regionId],
});
/** Requires every condition now, with its reason, and returns the guard that repeats them all in the write. */
async function requireAll(
  db: D1Database,
  refusals: readonly [NativeGuard, string][],
  formats: NativeGuard,
): Promise<NativeGuard> {
  let guard = formats;
  for (const [condition, message] of refusals) {
    if (!(await holds(db, condition))) return conflict(message);
    guard = combineNativeGuard(guard, condition);
  }
  return guard;
}
/**
 * Gives the region a release, and with it every node that has none of its own. Refused with 409
 * when such a node runs another kernel or other packages unless the caller states `os_change`, and
 * while such a node has a maintenance cycle open. Every condition is part of the write.
 */
export async function assignFleetRegionRelease(
  c: ApiContext,
  regionId: string,
  input: FleetRegionReleaseUpdate,
): Promise<Response> {
  await requireScope(c, "admin");
  await release(c.env.DB, input.release_id);
  await readFleetRegionRelease(c.env.DB, regionId);
  const read = async () => {
    const result = await readFleetRegionRelease(c.env.DB, regionId);
    if (
      result.revision !== input.expected_revision + 1 ||
      result.desired_release_id !== input.release_id
    )
      return conflict("Region release assignment changed");
    return c.json(result, 200);
  };
  return withIdempotency(c, {
    replay: read,
    execute: async (lease) => {
      const refusals: [NativeGuard, string][] = [
        [
          regionIsNotInMaintenance(regionId),
          "A maintenance cycle of a node that follows this region is open: its agent restarts for a release, which ends a running package install",
        ],
      ];
      if (input.os_change !== true)
        refusals.push([
          regionKeepsOs(regionId, input.release_id),
          "A node of this region runs another kernel or other packages than this release. Give such a node a release of its own with the lock it runs (PUT /v1/nodes/{id}/release-assignment), or state os_change when its maintenance cycle follows",
        ]);
      const native = await requireAll(
        c.env.DB,
        refusals,
        await requireAssignableFormats(c, regionId, input.release_id),
      );
      // Persist qualification and the assignment under the same revision, native controls and
      // idempotent write lease. A refused assignment must leave no new approval behind.
      const assign = {
        sql: `EXISTS(SELECT 1 FROM regions WHERE id=?)
          AND COALESCE((SELECT revision FROM fleet_region_releases WHERE region_id=?),0)=?
          AND (${lease.guard.sql}) AND (${native.sql})`,
        bindings: [
          regionId,
          regionId,
          input.expected_revision,
          ...lease.guard.bindings,
          ...native.bindings,
        ],
      };
      const [, result] = await c.env.DB.batch([
        c.env.DB.prepare(
          `INSERT INTO managed_extension_region_releases(region_id,release_id)
          SELECT ?,? WHERE (${assign.sql})
          AND EXISTS(SELECT 1 FROM regions WHERE id=? AND native_managed_extensions_required=1)
          ON CONFLICT(region_id,release_id) DO NOTHING`,
        ).bind(regionId, input.release_id, ...assign.bindings, regionId),
        c.env.DB.prepare(
          `INSERT INTO fleet_region_releases(region_id,release_id,revision,updated_at)
          SELECT ?,?,?,? WHERE (${assign.sql})
          ON CONFLICT(region_id) DO UPDATE SET release_id=excluded.release_id,
            revision=excluded.revision,updated_at=excluded.updated_at WHERE fleet_region_releases.revision=?`,
        ).bind(
          regionId,
          input.release_id,
          input.expected_revision + 1,
          new Date().toISOString(),
          ...assign.bindings,
          input.expected_revision,
        ),
        lease.completeStatement(regionId, 200, {
          sql: "changes()=1",
          bindings: [],
        }),
      ]);
      if (result!.meta.changes !== 1)
        return conflict("Region release assignment changed");
      // The nodes of the region pull the page that names the release.
      const nodes = await c.env.DB.prepare(
        "SELECT id FROM nodes WHERE region_id=? AND lost_at IS NULL AND public_key IS NOT NULL",
      )
        .bind(regionId)
        .all<{ id: string }>();
      c.executionCtx.waitUntil(
        Promise.all(
          nodes.results.map((node) => hintNode(c.env, node.id).catch(() => 0)),
        ),
      );
      return read();
    },
  });
}
const nodeAssignmentSelect = `SELECT n.id node_id,n.region_id,n.node_uid,COALESCE(own.revision,0) revision,own.release_id,
    f.release_id region_release_id,own.updated_at
  FROM nodes n LEFT JOIN fleet_node_releases own ON own.node_id=n.id
  LEFT JOIN fleet_region_releases f ON f.region_id=n.region_id WHERE n.id=?`;
async function readNodeAssignment(db: D1Database, nodeId: string) {
  const row = await db
    .prepare(nodeAssignmentSelect)
    .bind(nodeId)
    .first<Record<string, unknown>>();
  if (!row) throw new ApiError("not_found", "Node not found");
  const { node_uid, ...assignment } = row;
  return {
    nodeUid: node_uid as string | null,
    assignment: FleetNodeReleaseAssignment.parse(assignment),
  };
}
export async function getFleetNodeReleaseAssignment(
  c: ApiContext,
  nodeId: string,
): Promise<Response> {
  await requireAdminRead(c);
  return c.json((await readNodeAssignment(c.env.DB, nodeId)).assignment, 200);
}
/**
 * Gives one node a release of its own, or lets it follow its region again. Refused with 409 for a
 * node that is lost or another one than the caller verified, for a release the region's formats are
 * not qualified for, for one whose kernel or packages the node does not run unless the caller
 * states `os_change`, and while a maintenance cycle of the node is open: the agent restarts for a
 * release, which would end a running apt. Every condition is part of the write.
 */
export async function assignFleetNodeRelease(
  c: ApiContext,
  nodeId: string,
  input: FleetNodeReleaseUpdate,
): Promise<Response> {
  await requireScope(c, "admin");
  if (input.release_id !== null) await release(c.env.DB, input.release_id);
  await readNodeAssignment(c.env.DB, nodeId);
  const read = async () => {
    const { assignment } = await readNodeAssignment(c.env.DB, nodeId);
    if (
      assignment.revision !== input.expected_revision + 1 ||
      assignment.release_id !== input.release_id
    )
      return conflict("Node release assignment changed");
    return c.json(assignment, 200);
  };
  return withIdempotency(c, {
    replay: read,
    execute: async (lease) => {
      const { nodeUid, assignment } = await readNodeAssignment(
          c.env.DB,
          nodeId,
        ),
        target = input.release_id ?? assignment.region_release_id;
      if (target === null)
        return conflict("The region has no release for the node to follow");
      if (
        input.release_id === null &&
        target !== input.expected_region_release_id
      )
        return conflict(
          "The region has another release than the one the node was to follow",
        );
      if (nodeUid !== input.expected_node_uid)
        return conflict(
          "An assignment requires the current physical node identity",
        );
      const formats = await requireAssignableFormats(
        c,
        assignment.region_id,
        target,
      );
      const refusals: [NativeGuard, string][] = [
        [
          {
            sql: `EXISTS(SELECT 1 FROM nodes n WHERE n.id=? AND n.node_uid=? AND n.lost_at IS NULL
              AND NOT EXISTS(SELECT 1 FROM node_losses l WHERE l.node_id=n.id))`,
            bindings: [nodeId, input.expected_node_uid],
          },
          "A lost or fenced node takes no release",
        ],
      ];
      if (input.during_maintenance !== true)
        refusals.push([
          {
            sql: `NOT EXISTS(SELECT 1 FROM nodes n WHERE n.id=? AND ${inMaintenance})`,
            bindings: [nodeId],
          },
          "A maintenance cycle of the node is open: its agent restarts for a release, which ends a running package install",
        ]);
      if (input.os_change !== true)
        refusals.push([
          {
            sql: `EXISTS(SELECT 1 FROM nodes n JOIN fleet_releases next ON next.id=? WHERE n.id=? AND ${nodeRunsOsSql("n", "next")})`,
            bindings: [target, nodeId],
          },
          "The node runs another kernel or other packages than this release. Assign the release of the same commit with the lock the node runs, or state os_change when its maintenance cycle follows",
        ]);
      let guard = await requireAll(c.env.DB, refusals, formats);
      // The region's release can change under a node that is about to follow it.
      if (input.release_id === null)
        guard = combineNativeGuard(guard, {
          sql: "EXISTS(SELECT 1 FROM fleet_region_releases WHERE region_id=? AND release_id=?)",
          bindings: [assignment.region_id, target],
        });
      const [result] = await c.env.DB.batch([
        c.env.DB.prepare(
          `INSERT INTO fleet_node_releases(node_id,release_id,revision,updated_at)
          SELECT ?,?,?,? WHERE COALESCE((SELECT revision FROM fleet_node_releases WHERE node_id=?),0)=?
            AND (${lease.guard.sql}) AND (${guard.sql})
          ON CONFLICT(node_id) DO UPDATE SET release_id=excluded.release_id,
            revision=excluded.revision,updated_at=excluded.updated_at WHERE fleet_node_releases.revision=?`,
        ).bind(
          nodeId,
          input.release_id,
          input.expected_revision + 1,
          new Date().toISOString(),
          nodeId,
          input.expected_revision,
          ...lease.guard.bindings,
          ...guard.bindings,
          input.expected_revision,
        ),
        lease.completeStatement(nodeId, 200, {
          sql: "changes()=1",
          bindings: [],
        }),
      ]);
      if (result!.meta.changes !== 1)
        return conflict("Node release assignment changed");
      c.executionCtx.waitUntil(hintNode(c.env, nodeId).catch(() => 0));
      return read();
    },
  });
}
interface NodeReleaseRow {
  node_id: string;
  region_id: string;
  node_uid: string | null;
  lost_at: string | null;
  last_observed_at: string | null;
  reported_release_id: string | null;
  agent_version: string | null;
  os_boot_id: string | null;
  os_booted_at: string | null;
  os_kernel_release: string | null;
  os_packages_sha256: string | null;
  os_host_files_sha256: string | null;
  desired_release_id: string | null;
  desired_spec_sha256: string | null;
  desired_kernel_release: string | null;
  desired_packages_sha256: string | null;
  desired_host_files_sha256: string | null;
}
const nodeReleaseSelect = `SELECT n.id node_id,n.region_id,n.node_uid,n.lost_at,n.last_observed_at,n.reported_release_id,n.agent_version,
    n.os_boot_id,n.os_booted_at,n.os_kernel_release,n.os_packages_sha256,n.os_host_files_sha256,
    r.id desired_release_id,r.spec_sha256 desired_spec_sha256,
    json_extract(r.spec_json,'$.os.kernel_release') desired_kernel_release,
    json_extract(r.spec_json,'$.os.packages_sha256') desired_packages_sha256,
    json_extract(r.spec_json,'$.os.host_files_sha256') desired_host_files_sha256
    FROM nodes n LEFT JOIN fleet_releases r ON r.id=${desiredReleaseSql("n")}`;
/** What the fleet knows of a node beyond its row: its release status and what its link reported. */
export type NodeFleet = {
  status: FleetNodeReleaseStatus;
} & Pick<NodeInventory, "observation" | "os" | "os_converged">;
/**
 * Where a node stands against its release: its own, or its region's when it has none. Its page
 * names it, and the agent's hello names the release it runs and the operating system
 * it boots. The OS is the release's when the kernel, the installed packages and the host files
 * are: while systemd has still to be told of a host file (a reload, a run of its tool or a
 * restart that failed or is still to come), the node does not report the release's digest, so
 * the release is not converged until it has.
 */
function nodeReleaseStatus(row: NodeReleaseRow, now = Date.now()): NodeFleet {
  const seen =
      row.last_observed_at === null ? null : Date.parse(row.last_observed_at),
    stale = seen === null || seen < now - NODE_STALE_MS || seen > now + 5000;
  const state: FleetNodeReleaseStatus["state"] =
    row.lost_at !== null
      ? "fenced"
      : row.desired_release_id === null
        ? "unassigned"
        : row.reported_release_id !== row.desired_release_id
          ? "pending"
          : stale
            ? "stale"
            : "converged";
  // A node that last said hello before the host files existed has not reported them: its
  // operating system is not known as it is now, as for a node that has not reported at all.
  const os =
    row.os_boot_id === null || row.os_host_files_sha256 === null
      ? null
      : NodeOs.parse({
          boot_id: row.os_boot_id,
          booted_at: row.os_booted_at,
          kernel_release: row.os_kernel_release,
          packages_sha256: row.os_packages_sha256,
          host_files_sha256: row.os_host_files_sha256,
        });
  return {
    status: FleetNodeReleaseStatus.parse({
      node_id: row.node_id,
      region_id: row.region_id,
      node_uid: row.node_uid,
      desired_release_id: row.desired_release_id,
      desired_spec_sha256: row.desired_spec_sha256,
      observed_release_id: row.reported_release_id,
      observed_at: row.last_observed_at,
      state,
    }),
    observation: {
      state: seen === null ? "unobserved" : stale ? "stale" : "current",
      observed_at: row.last_observed_at,
      agent_version: row.agent_version,
    },
    os,
    os_converged:
      os === null || row.desired_release_id === null
        ? null
        : os.kernel_release === row.desired_kernel_release &&
          os.packages_sha256 === row.desired_packages_sha256 &&
          os.host_files_sha256 === row.desired_host_files_sha256,
  };
}
export async function readFleetNodeRelease(
  db: D1Database,
  id: string,
): Promise<FleetNodeReleaseStatus> {
  const row = await db
    .prepare(`${nodeReleaseSelect} WHERE n.id=?`)
    .bind(id)
    .first<NodeReleaseRow>();
  if (!row) throw new ApiError("not_found", "Node not found");
  return nodeReleaseStatus(row).status;
}
/** The same projection for a bounded page of nodes, read together. */
export async function readFleetNodeReleaseInventories(
  db: D1Database,
  ids: string[],
): Promise<Map<string, NodeFleet>> {
  if (ids.length === 0) return new Map();
  const rows = await db
    .prepare(
      `${nodeReleaseSelect} WHERE n.id IN(SELECT value FROM json_each(?))`,
    )
    .bind(JSON.stringify(ids))
    .all<NodeReleaseRow>();
  const now = Date.now();
  return new Map(
    rows.results.map((row) => [row.node_id, nodeReleaseStatus(row, now)]),
  );
}
export async function getFleetNodeRelease(
  c: ApiContext,
  id: string,
): Promise<Response> {
  await requireAdminRead(c);
  return c.json(await readFleetNodeRelease(c.env.DB, id), 200);
}
