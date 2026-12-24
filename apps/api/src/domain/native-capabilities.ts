// SPDX-License-Identifier: Apache-2.0
import { NODE_STALE_MS } from "@pgcf/contracts";
import { FleetReleaseId, RELEASE_BINARY_FILES } from "@pgcf/contracts/releases";
import { ApiError } from "../api-error.ts";
import type { Env } from "../env.ts";

type CapabilityEnv = Pick<Env, "DB" | "NATIVE_EXTENDED_RESOURCES_RELEASE_IDS">;
export type ManagedExtensionsEnv = Pick<
  Env,
  "DB" | "NATIVE_MANAGED_EXTENSIONS_RELEASE_IDS"
>;
export interface NativeGuard {
  sql: string;
  bindings: (string | number | null)[];
}
const unrestricted = (): NativeGuard => ({ sql: "1=1", bindings: [] });

/** Operator-qualified release IDs, never an inferred version ordering or a node-provided capability. */
export function extendedNativeReleaseIds(env: CapabilityEnv): string[] {
  try {
    const value: unknown = JSON.parse(
      env.NATIVE_EXTENDED_RESOURCES_RELEASE_IDS ?? "[]",
    );
    return Array.isArray(value) &&
      value.length <= 256 &&
      value.every((id) => FleetReleaseId.safeParse(id).success)
      ? [...new Set(value as string[])]
      : [];
  } catch {
    return [];
  }
}

export const needsExtendedStorage = (storageMib: number) =>
  storageMib % 1024 !== 0;

/**
 * The release a node is to run: the one it was given (`fleet_node_releases`), or else its region's.
 * Whatever asks what a node should run asks this.
 */
export const desiredReleaseSql = (node: string): string =>
  `COALESCE((SELECT own.release_id FROM fleet_node_releases own WHERE own.node_id=${node}.id),
    (SELECT region.release_id FROM fleet_region_releases region WHERE region.region_id=${node}.region_id))`;
/** The node reported the kernel and the packages of the release: no maintenance cycle lies between them. */
export const nodeRunsOsSql = (node: string, release: string): string =>
  `COALESCE(${node}.os_kernel_release=json_extract(${release}.spec_json,'$.os.kernel_release')
    AND ${node}.os_packages_sha256=json_extract(${release}.spec_json,'$.os.packages_sha256'),0)`;
const sameSql = (a: string, b: string, paths: readonly string[]): string =>
  paths
    .map(
      (path) =>
        `json_extract(${a}.spec_json,'${path}')=json_extract(${b}.spec_json,'${path}')`,
    )
    .join(" AND ");
/** Two releases of the same kernel and packages. */
export const sameOsSql = (a: string, b: string): string =>
  sameSql(a, b, ["$.os.kernel_release", "$.os.packages_sha256"]);
/** Two releases of the same software: the four binaries and the host files are the same bytes. */
const sameSoftwareSql = (a: string, b: string): string =>
  sameSql(a, b, [
    ...RELEASE_BINARY_FILES.map((file) => `$.binaries."${file}".sha256`),
    "$.os.host_files_sha256",
  ]);

/** The effective values are what the node consumes, including a class's inherited storage. */
export function databaseNeedsExtendedSql(alias: string): string {
  if (!/^[a-z][a-z0-9_]*$/.test(alias))
    throw new Error("invalid_native_database_alias");
  return `(EXISTS(SELECT 1 FROM database_resources er WHERE er.database_id=${alias}.id AND er.storage_mib%1024<>0)
    OR EXISTS(SELECT 1 FROM roles er WHERE er.database_id=${alias}.id AND er.deleted_at IS NULL AND er.membership_options<>3))`;
}

export async function databaseNeedsExtended(
  env: CapabilityEnv,
  databaseId: string,
): Promise<boolean> {
  return !!(await env.DB.prepare(
    `SELECT 1 FROM databases d WHERE d.id=? AND ${databaseNeedsExtendedSql("d")}`,
  )
    .bind(databaseId)
    .first());
}

/** Admission uses the signed-hello, freshness and OS facts of fleet status against the immutable
 * signed release. Delivery requires qualified current/assigned binaries but does not require OS
 * convergence: binaries restart before OS maintenance, which itself needs the desired page.
 *
 * A node that was given a release goes on reporting the one before until its agent has restarted.
 * It serves the whole time, so it keeps its capability when both releases are qualified and fit the
 * operating system it runs. One of them alone proves nothing for the other.
 *
 * Between a release with another package lock and the maintenance cycle that installs it, a node
 * runs the new software on the packages it had. That is a supported combination exactly when a
 * qualified release of the same software states those packages: CI booted and the key signed it.
 */
export function extendedNativeGuard(
  env: CapabilityEnv,
  scope: { regionId?: string; nodeId?: string },
  required: boolean,
  now = Date.now(),
  delivery = false,
): NativeGuard {
  if (!required) return unrestricted();
  if ((scope.regionId === undefined) === (scope.nodeId === undefined))
    throw new Error("invalid_native_capability_scope");
  const releases = JSON.stringify(extendedNativeReleaseIds(env));
  const live =
    "n.lost_at IS NULL AND NOT EXISTS(SELECT 1 FROM node_losses nl WHERE nl.node_id=n.id)";
  // Include every possible placement candidate, even a malformed ready row without enrollment.
  // A never-enrolled, not-ready installation has no serving process to qualify yet.
  const serving = `${live} AND (n.node_uid IS NOT NULL OR n.ready=1)`;
  // A release fits the node when the node runs its kernel and packages, or those of a qualified
  // release of the same software.
  const fits = (release: string) =>
    `(${nodeRunsOsSql("n", release)} OR EXISTS(SELECT 1 FROM json_each(?) q JOIN fleet_releases s ON s.id=q.value
        WHERE ${nodeRunsOsSql("n", "s")} AND ${sameSoftwareSql(release, "s")}))`;
  const capable = `(${live} AND n.node_uid IS NOT NULL AND n.public_key IS NOT NULL AND n.os_boot_id IS NOT NULL
    ${delivery ? "" : "AND n.ready=1 AND n.last_observed_at>=? AND n.last_observed_at<=?"}
    AND ${desiredReleaseSql("n")} IN(SELECT value FROM json_each(?))
    AND EXISTS(SELECT 1 FROM fleet_releases r WHERE r.id=n.reported_release_id AND r.id IN(SELECT value FROM json_each(?))
      ${
        delivery
          ? ""
          : `AND n.os_host_files_sha256=json_extract(r.spec_json,'$.os.host_files_sha256')
      AND ${fits("r")} AND EXISTS(SELECT 1 FROM fleet_releases d WHERE d.id=${desiredReleaseSql("n")} AND ${fits("d")})`
      }))`;
  const bindings = [
    ...(delivery
      ? []
      : [
          new Date(now - NODE_STALE_MS).toISOString(),
          new Date(now + 5000).toISOString(),
        ]),
    releases,
    releases,
    ...(delivery ? [] : [releases, releases]),
  ];
  if (scope.nodeId !== undefined)
    return {
      sql: `EXISTS(SELECT 1 FROM nodes n WHERE n.id=? AND ${capable})`,
      bindings: [scope.nodeId, ...bindings],
    };
  return {
    sql: `EXISTS(SELECT 1 FROM nodes n WHERE n.region_id=? AND ${serving})
      AND NOT EXISTS(SELECT 1 FROM nodes n WHERE n.region_id=? AND ${serving} AND NOT COALESCE(${capable},0))`,
    bindings: [scope.regionId!, scope.regionId!, ...bindings],
  };
}

export async function requireExtendedNative(
  env: CapabilityEnv,
  scope: { regionId?: string; nodeId?: string },
  required: boolean,
  now = Date.now(),
  delivery = false,
): Promise<NativeGuard> {
  const guard = extendedNativeGuard(env, scope, required, now, delivery);
  if (
    required &&
    !(await env.DB.prepare(`SELECT 1 WHERE ${guard.sql}`)
      .bind(...guard.bindings)
      .first())
  )
    throw new ApiError(
      "conflict",
      "Extended storage and membership options require a qualified native release with verified current OS state",
      { reason: "not_ready" },
    );
  return guard;
}

export function combineNativeGuard(
  authority: NativeGuard,
  capability: NativeGuard,
): NativeGuard {
  return {
    sql: `(${authority.sql}) AND (${capability.sql})`,
    bindings: [...authority.bindings, ...capability.bindings],
  };
}

/** The persisted floor is raised in the feature mutation's transaction and never decreases,
 * even after a resize, role deletion or database deletion no longer exposes that format. */
export function extendedReleaseAssignmentGuard(
  env: CapabilityEnv,
  regionId: string,
  releaseId: string,
): NativeGuard {
  if (extendedNativeReleaseIds(env).includes(releaseId)) return unrestricted();
  return {
    sql: "EXISTS(SELECT 1 FROM regions WHERE id=? AND native_extended_resources_required=0)",
    bindings: [regionId],
  };
}

/** Cold storage uses the same signed-release/OS/freshness proof as extended resources. */
export function coldStorageNativeReleaseIds(
  env: Pick<Env, "NATIVE_COLD_STORAGE_RELEASE_IDS" | "DB">,
): string[] {
  return extendedNativeReleaseIds({
    DB: env.DB,
    NATIVE_EXTENDED_RESOURCES_RELEASE_IDS: env.NATIVE_COLD_STORAGE_RELEASE_IDS,
  });
}
export function coldStorageNativeGuard(
  env: Pick<Env, "NATIVE_COLD_STORAGE_RELEASE_IDS" | "DB">,
  scope: { regionId?: string; nodeId?: string },
  now = Date.now(),
  delivery = false,
): NativeGuard {
  return extendedNativeGuard(
    {
      DB: env.DB,
      NATIVE_EXTENDED_RESOURCES_RELEASE_IDS:
        env.NATIVE_COLD_STORAGE_RELEASE_IDS,
    },
    scope,
    true,
    now,
    delivery,
  );
}

/** Replication uses the same proof: a node that does not know it would refuse or drop its part. */
function replicationCapabilities(
  env: Pick<Env, "NATIVE_REPLICATION_RELEASE_IDS" | "DB">,
): CapabilityEnv {
  return {
    DB: env.DB,
    NATIVE_EXTENDED_RESOURCES_RELEASE_IDS: env.NATIVE_REPLICATION_RELEASE_IDS,
  };
}
export function replicationNativeGuard(
  env: Pick<Env, "NATIVE_REPLICATION_RELEASE_IDS" | "DB">,
  scope: { nodeId: string },
  now = Date.now(),
  delivery = false,
): NativeGuard {
  return extendedNativeGuard(
    replicationCapabilities(env),
    scope,
    true,
    now,
    delivery,
  );
}
/** A region with a replica takes only releases that know one; the replicas are removed first. */
export function replicationAssignmentGuard(
  env: Pick<Env, "NATIVE_REPLICATION_RELEASE_IDS" | "DB">,
  regionId: string,
  releaseId: string,
): NativeGuard {
  if (
    extendedNativeReleaseIds(replicationCapabilities(env)).includes(releaseId)
  )
    return unrestricted();
  return {
    sql: "NOT EXISTS(SELECT 1 FROM database_replicas WHERE region_id=? AND completed_at IS NULL)",
    bindings: [regionId],
  };
}

function managedCapabilities(env: ManagedExtensionsEnv): CapabilityEnv {
  return {
    DB: env.DB,
    NATIVE_EXTENDED_RESOURCES_RELEASE_IDS:
      env.NATIVE_MANAGED_EXTENSIONS_RELEASE_IDS,
  };
}

/** A qualified image supplies both libraries and their matching native install protocol. */
export function managedExtensionsNativeGuard(
  env: ManagedExtensionsEnv,
  scope: { regionId?: string; nodeId?: string },
  required: boolean,
  now = Date.now(),
  delivery = false,
): NativeGuard {
  return extendedNativeGuard(
    managedCapabilities(env),
    scope,
    required,
    now,
    delivery,
  );
}

export async function requireManagedExtensionsNative(
  env: ManagedExtensionsEnv,
  scope: { regionId?: string; nodeId?: string },
  required: boolean,
  now = Date.now(),
  delivery = false,
): Promise<NativeGuard> {
  const guard = managedExtensionsNativeGuard(
    env,
    scope,
    required,
    now,
    delivery,
  );
  if (
    required &&
    !(await env.DB.prepare(`SELECT 1 WHERE ${guard.sql}`)
      .bind(...guard.bindings)
      .first())
  )
    throw new ApiError(
      "conflict",
      "Managed extensions require a qualified native release",
      { reason: "not_ready" },
    );
  return guard;
}

export function managedExtensionsAssignmentGuard(
  env: ManagedExtensionsEnv,
  regionId: string,
  releaseId: string,
): NativeGuard {
  if (extendedNativeReleaseIds(managedCapabilities(env)).includes(releaseId))
    return unrestricted();
  return {
    sql: "EXISTS(SELECT 1 FROM regions WHERE id=? AND native_managed_extensions_required=0)",
    bindings: [regionId],
  };
}
