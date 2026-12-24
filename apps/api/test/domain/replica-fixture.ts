// SPDX-License-Identifier: Apache-2.0
// A replicated database on real D1 and Durable Objects, and what its two nodes say of it.
import { env } from "cloudflare:workers";
import {
  NodeDesiredQuery,
  NodeObservationReport,
  type NodeDatabaseObservation,
  type NodeOrderResult,
} from "@pgcf/contracts";
import type { Env } from "../../src/env.ts";
import {
  readReplica,
  startReplica,
} from "../../src/domain/database-replicas.ts";
import { applyLifecycleObservations } from "../../src/domain/lifecycle-observations.ts";
import { openNodeOrders } from "../../src/domain/lifecycle-orders.ts";
import { nodeDesiredPage } from "../../src/domain/node-desired.ts";
import { expect } from "vitest";
import { assignRelease, nodeKeyPair, nodeOs } from "./fixtures.ts";
import { lifecycle, observation, PROOF, report } from "./lifecycle-fixture.ts";

export const READY = {
  state: "ready",
  instance: "0f6a9c52-5f0e-4c3a-9a52-0d1f6d2b7c11",
};

/** A database that never sleeps, and two nodes that run a release qualified for replication. */
export async function pair() {
  const f = await lifecycle();
  const release = await assignRelease(f);
  const os = nodeOs();
  await env.DB.prepare(
    `UPDATE nodes SET reported_release_id=?,os_boot_id=?,os_booted_at=?,os_kernel_release=?,os_packages_sha256=?,os_host_files_sha256=?,gateway_url='https://'||id||'.example.org/pg',public_key=COALESCE(public_key,?) WHERE region_id=?`,
  )
    .bind(
      release,
      os.boot_id,
      os.booted_at,
      os.kernel_release,
      os.packages_sha256,
      os.host_files_sha256,
      (await nodeKeyPair()).publicKey,
      f.region,
    )
    .run();
  // Storage that only a qualified release has: its guard applies to the start too.
  await env.DB.prepare(`UPDATE databases SET own_storage_mib=5632 WHERE id=?`)
    .bind(f.id)
    .run();
  const configured: Env = {
    ...env,
    DB_ENDPOINT_HOST: "db.example.org",
    NATIVE_REPLICATION_RELEASE_IDS: JSON.stringify([release]),
    NATIVE_EXTENDED_RESOURCES_RELEASE_IDS: JSON.stringify([release]),
    NATIVE_MANAGED_EXTENSIONS_RELEASE_IDS: JSON.stringify([release]),
  };
  const said = (
    node: string,
    databases: NodeDatabaseObservation[],
    orders: NodeOrderResult[] = [],
    now = Date.now(),
  ) =>
    applyLifecycleObservations(
      configured,
      node,
      NodeObservationReport.parse(report(databases, orders)),
      now,
    );
  const replica = async () => (await readReplica(env.DB, f.id))!;
  /** The primary's word, at the epoch it was given last. */
  const primary = async (
    part: Record<string, unknown> = {},
    extra: Record<string, unknown> = {},
    orders: NodeOrderResult[] = [],
    now = Date.now(),
  ) => {
    const { operation, epoch, primary_node_id } = await replica(),
      row = await f.row();
    return said(
      primary_node_id,
      [
        observation({
          id: f.id,
          generation: row.generation,
          operation: f.operation,
          storage_generation: row.storage_generation,
          replication: {
            role: "primary",
            operation,
            epoch,
            synchronous: false,
            stream: "streaming",
            lag_bytes: 0,
            absent_since: null,
            restart_pending: false,
            gateway_pending: false,
            durable_hold: true,
            held_by: null,
            ...part,
          },
          ...(extra.state === undefined ? READY : {}),
          ...extra,
        } as never),
      ],
      orders,
      now,
    );
  };
  const standby = async (
    part: Record<string, unknown> = {},
    extra: Record<string, unknown> = {},
    orders: NodeOrderResult[] = [],
    now = Date.now(),
  ) => {
    const { operation, epoch, standby_node_id, storage_generation } =
        await replica(),
      row = await f.row();
    return said(
      standby_node_id,
      [
        observation({
          id: f.id,
          generation: row.generation,
          operation,
          storage_generation,
          state: "standby",
          ...(extra.state === undefined
            ? {
                replication: {
                  role: "standby",
                  operation,
                  epoch,
                  streaming: true,
                  system_identifier: PROOF.system_identifier,
                  received_lsn: "0/3000000",
                  replayed_lsn: "0/3000000",
                  timeline: 1,
                  ...part,
                },
              }
            : {}),
          ...extra,
        } as never),
      ],
      orders,
      now,
    );
  };
  const status = async () => (await replica()).status;
  const start = () =>
    startReplica(configured, {
      databaseId: f.id,
      standbyNodeId: f.other,
    });
  const synchronous = async () => {
    await start();
    await standby();
    await primary();
    await primary({ synchronous: true });
    expect(await status()).toBe("synchronous");
  };
  const page = async (nodeId: string) => {
    const node = (await env.DB.prepare(
      "SELECT id,node_uid uid,region_id FROM nodes WHERE id=?",
    )
      .bind(nodeId)
      .first<{ id: string; uid: string; region_id: string }>())!;
    const found = await nodeDesiredPage(
      configured,
      { ...node, fenced: false },
      NodeDesiredQuery.parse({}),
    );
    return found.databases.find((database) => database.id === f.id);
  };
  const orders = (nodeId: string) => openNodeOrders(env.DB, nodeId);
  return {
    ...f,
    configured,
    said,
    replica,
    primary,
    standby,
    status,
    start,
    synchronous,
    page,
    orders,
  };
}
export const asleep = {
  state: "asleep",
  proven_sleep: PROOF,
};

/** `env` whose database lets `meanwhile` happen once, right before the first write that matches. */
export function overtaken(
  e: Env,
  write: RegExp,
  meanwhile: () => Promise<void>,
): Env {
  let due = true;
  const wrap = (statement: D1PreparedStatement): D1PreparedStatement =>
    new Proxy(statement, {
      get(target, key) {
        if (key === "bind")
          return (...values: unknown[]) => wrap(target.bind(...values));
        if (key === "run")
          return async () => {
            if (due) {
              due = false;
              await meanwhile();
            }
            return target.run();
          };
        const value: unknown = Reflect.get(target, key);
        return typeof value === "function" ? value.bind(target) : value;
      },
    });
  const DB = new Proxy(e.DB, {
    get(target, key) {
      if (key === "prepare")
        return (sql: string) =>
          write.test(sql) ? wrap(target.prepare(sql)) : target.prepare(sql);
      const value: unknown = Reflect.get(target, key);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
  return { ...e, DB };
}
