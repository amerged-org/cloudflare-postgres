// SPDX-License-Identifier: Apache-2.0
// The replica of a database (ULTRA plan 9.11) on real D1 and Durable Objects. What the two nodes
// say is written here; that they do what they say is proven with real PostgreSQL in the agent.
import { env } from "cloudflare:workers";
import {
  NODE_STALE_MS,
  NodeDesiredQuery,
  NodeObservationReport,
  type NodeDatabaseObservation,
  type NodeOrderResult,
} from "@pgcf/contracts";
import {
  parseRouteKeyring,
  verifyReplicationGrant,
} from "@pgcf/contracts/route-token-core";
import { afterEach, expect, it } from "vitest";
import type { Env } from "../../src/env.ts";
import { deliverArchiveCredential } from "../../src/domain/archive-credentials.ts";
import { expireSupersededArchives } from "../../src/domain/backup-retention.ts";
import { startDatabaseMove } from "../../src/domain/database-moves.ts";
import {
  readReplica,
  removeReplica,
  runReplicas,
  startReplica,
  turnReplica,
} from "../../src/domain/database-replicas.ts";
import { applyLifecycleObservations } from "../../src/domain/lifecycle-observations.ts";
import {
  openNodeOrders,
  recordOrderResults,
  startNodeMaintenance,
} from "../../src/domain/lifecycle-orders.ts";
import { nodeDesiredPage } from "../../src/domain/node-desired.ts";
import { declareNodeLost } from "../../src/domain/node-loss.ts";
import {
  assignRelease,
  nodeKeyPair,
  nodeOs,
  nodeRequest,
  refusal,
  reportBody,
  request,
  verdicts,
} from "./fixtures.ts";
import {
  BACKUP,
  cleanup,
  done,
  failed,
  keyedEnv,
  lifecycle,
  observation,
  PROOF,
  report,
} from "./lifecycle-fixture.ts";

afterEach(cleanup);
const READY = {
  state: "ready",
  instance: "0f6a9c52-5f0e-4c3a-9a52-0d1f6d2b7c11",
};

/** A database that never sleeps, and two nodes that run a release qualified for replication. */
async function pair() {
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
const asleep = {
  state: "asleep",
  proven_sleep: PROOF,
};

it("builds a standby, waits for it, and never names it to anybody but its node", async () => {
  const f = await pair();
  expect((await f.page(f.node))?.replication).toBeUndefined();
  expect(await f.page(f.other)).toBeUndefined();
  const { operation } = await f.start();
  expect(await f.start()).toMatchObject({ operation, status: "building" });

  // Nothing waits for a standby that is not there yet.
  expect((await f.page(f.node))!.replication).toEqual({
    role: "primary",
    operation,
    epoch: 1,
    synchronous: false,
  });
  const entry = (await f.page(f.other))!;
  expect(entry).toMatchObject({
    generation: 1,
    operation,
    desired_state: "running",
    storage_generation: 2,
    replication: {
      role: "standby",
      epoch: 1,
      source: {
        path: (await f.row()).archive_path,
        backup_id: BACKUP.backup_id,
      },
      stream: { url: "https://db.example.org/replication" },
    },
  });
  if (entry.replication?.role !== "standby") throw new Error("no standby");
  expect(entry.archive.path).toContain(`/g2-${operation}`);
  expect(
    await verifyReplicationGrant(
      entry.replication.stream.grant,
      parseRouteKeyring(env.ROUTE_MASTER_KEYS),
    ),
  ).toMatchObject({
    db: f.id,
    node: f.node,
    standby: f.other,
    op: operation,
    sg: 1,
  });
  // A page is the same page again: neither the grant nor a credential changes with a pull.
  expect(await f.page(f.other)).toEqual(entry);

  await f.standby({ streaming: false }, { state: "building", backup: null });
  await f.primary();
  expect(await f.status()).toBe("building");
  // The standby has its own base backup and streams, but the primary must restart first.
  await f.primary({ restart_pending: true });
  await f.standby();
  expect(await f.status()).toBe("building");
  await f.primary();
  expect(await f.replica()).toMatchObject({ status: "arming", epoch: 2 });
  expect((await f.page(f.node))!.replication).toMatchObject({
    epoch: 2,
    synchronous: true,
  });
  await expect(
    turnReplica(f.configured, f.id, "failover"),
  ).rejects.toMatchObject({ code: "conflict" });
  // Only the confirmation at this epoch counts.
  await f.primary({ synchronous: true, epoch: 1 });
  expect(await f.status()).toBe("arming");
  await f.primary({ synchronous: true });
  expect(await f.replica()).toMatchObject({
    status: "synchronous",
    epoch: 2,
  });
  // The database is where it was, untouched.
  expect(await f.row()).toMatchObject({
    node_id: f.node,
    generation: 1,
    storage_generation: 1,
    observed_state: "ready",
  });
});

it("withdraws the right to take over before a primary goes on alone, and gives it back", async () => {
  const f = await pair();
  await f.synchronous();
  // The standby is away for a moment: the primary's commits wait, and nothing changes.
  await f.primary({ synchronous: true, stream: "absent" });
  expect(await f.status()).toBe("synchronous");
  await f.primary({
    synchronous: true,
    stream: "absent",
    absent_since: new Date().toISOString(),
  });
  expect(await f.replica()).toMatchObject({ status: "degraded", epoch: 3 });
  expect((await f.page(f.node))!.replication).toMatchObject({
    epoch: 3,
    synchronous: false,
  });
  for (const kind of ["switchover", "failover"] as const)
    await expect(turnReplica(f.configured, f.id, kind)).rejects.toMatchObject({
      code: "conflict",
    });
  // A report of the epoch before, on its way meanwhile, arms nothing.
  await f.primary({ epoch: 2, synchronous: true });
  await f.standby();
  expect(await f.status()).toBe("degraded");
  await f.primary();
  await f.primary({ synchronous: true });
  expect(await f.replica()).toMatchObject({ status: "synchronous", epoch: 4 });
});

it("switches over with the primary's proven sleep, and the old primary's volume goes after a new backup", async () => {
  const f = await pair();
  await f.synchronous();
  const old = await f.row();
  expect(await turnReplica(f.configured, f.id, "switchover")).toMatchObject({
    status: "switching",
  });
  await turnReplica(f.configured, f.id, "switchover");
  const [order] = await f.orders(f.node);
  expect(order).toMatchObject({
    type: "move",
    storage_generation: 1,
  });
  // Neither the sleep without the order's result nor the result without the proof promotes.
  const held = { held_by: order!.operation };
  await f.primary(held, asleep);
  expect(await f.status()).toBe("switching");
  await f.primary(held, asleep, [done(order!.operation)]);
  expect(await f.replica()).toMatchObject({ status: "promoting", epoch: 3 });
  const entry = (await f.page(f.other))!;
  expect(entry.replication).toMatchObject({
    epoch: 3,
    promote: { operation: order!.operation, end: PROOF },
  });
  await f.standby();
  expect(await f.status()).toBe("promoting");
  await f.standby({}, READY);
  expect(await f.replica()).toMatchObject({ status: "promoted" });
  expect(await f.row()).toMatchObject({
    node_id: f.other,
    generation: 2,
    storage_generation: 2,
    archive_path: entry.archive.path,
    desired_state: "running",
  });
  expect(await f.page(f.node)).toBeUndefined();
  expect((await f.page(f.other))!).toMatchObject({
    generation: 2,
    storage_generation: 2,
    archive: { path: entry.archive.path },
  });
  const [retired, ...others] = await f.orders(f.node);
  expect(others).toEqual([]);
  expect(retired).toMatchObject({
    type: "superseded",
    storage_generation: 1,
    remove_volume: false,
  });
  await f.said(f.node, [], [done(retired!.operation)]);

  const served = (backup: typeof BACKUP) =>
    f.said(f.other, [
      observation({
        id: f.id,
        generation: 2,
        operation: f.operation,
        storage_generation: 2,
        instance: crypto.randomUUID(),
        backup,
      }),
    ]);
  await served(BACKUP);
  await runReplicas(f.configured, Date.now());
  expect(await f.orders(f.node)).toEqual([]);
  await served({
    backup_id: "20270101T000000",
    timeline: 2,
    completed_at: new Date(Date.now() + 1000).toISOString(),
  });
  await runReplicas(f.configured, Date.now());
  expect(await f.orders(f.node)).toMatchObject([
    { type: "superseded", storage_generation: 1, remove_volume: true },
  ]);

  // The old primary's archive goes after the recovery window; the one in use never does.
  const { bucket, key } = {
    bucket: env.ARCHIVE,
    key: `${old.archive_path.replace(`s3://${env.ARCHIVE_BUCKET_NAME}/`, "")}/database/base/x`,
  };
  await bucket.put(key, "x");
  const later = Date.now() + 6 * 86_400_000;
  await expireSupersededArchives(f.configured, later);
  expect(await bucket.head(key)).not.toBeNull();
  await expireSupersededArchives(f.configured, later + 2 * 86_400_000);
  expect(await bucket.head(key)).toBeNull();
  await expireSupersededArchives(f.configured, later + 2 * 86_400_000);
  expect(
    await env.DB.prepare(
      "SELECT archive_deleted_at IS NOT NULL deleted FROM database_replicas WHERE database_id=?",
    )
      .bind(f.id)
      .first("deleted"),
  ).toBe(1);

  // Back again: a new standby on the old node, at an epoch no node has seen.
  await env.DB.prepare(
    "UPDATE databases SET observed_state='ready',observed_generation=generation WHERE id=?",
  )
    .bind(f.id)
    .run();
  const back = await startReplica(f.configured, {
    databaseId: f.id,
    standbyNodeId: f.node,
  });
  expect(back).toMatchObject({
    status: "building",
    epoch: 4,
    storage_generation: 3,
    primary_node_id: f.other,
  });
  // The API takes the report of the standby, which no database row names, and of no other volume.
  const reported = async (storage_generation: number) =>
    verdicts(
      await nodeRequest(f, "/node/v1/observations", {
        method: "POST",
        body: reportBody([
          observation({
            id: f.id,
            generation: 2,
            operation: back.operation,
            storage_generation,
            state: "standby",
            replication: {
              role: "standby",
              operation: back.operation,
              epoch: back.epoch,
              streaming: true,
              system_identifier: PROOF.system_identifier,
              timeline: 2,
              received_lsn: null,
              replayed_lsn: null,
            },
          }),
        ]),
      }),
    );
  expect(await reported(3)).toEqual(["accept"]);
  expect(await reported(1)).toEqual(["stale"]);
});

it("keeps the primary when a switchover does not prove its sleep or the standby refuses", async () => {
  const f = await pair();
  await f.synchronous();
  const turned = async () => {
    await turnReplica(f.configured, f.id, "switchover");
    return (await f.orders(f.node))[0]!.operation;
  };
  await f.primary({ synchronous: true }, {}, [
    failed(await turned(), "archive_failed"),
  ]);
  expect(await f.replica()).toMatchObject({ status: "synchronous", epoch: 3 });
  expect(await f.orders(f.node)).toEqual([]);
  // The next one waits until the primary has the epoch that the first left behind.
  await expect(turned()).rejects.toMatchObject({ code: "conflict" });
  await f.primary({ synchronous: true });

  await turned();
  await runReplicas(f.configured, Date.now() + 11 * 60_000).catch(() => {});
  expect(await f.replica()).toMatchObject({ status: "synchronous", epoch: 4 });
  expect(await f.orders(f.node)).toEqual([]);
  await f.primary({ synchronous: true });

  const third = await turned();
  await f.primary({ held_by: third }, asleep, [done(third)]);
  expect(await f.replica()).toMatchObject({ status: "promoting", epoch: 5 });
  // A refusal of an epoch before says nothing about this one.
  await f.standby({ epoch: 4, refusal: "wal_incomplete" });
  expect(await f.status()).toBe("promoting");
  await f.standby({ refusal: "wal_incomplete" });
  expect(await f.replica()).toMatchObject({ status: "degraded", epoch: 6 });
  expect(await f.orders(f.node)).toEqual([]);
  expect(await f.row()).toMatchObject({ node_id: f.node, generation: 1 });
});

/** `env` whose database lets `meanwhile` happen once, right before the first write that matches. */
function overtaken(e: Env, write: RegExp, meanwhile: () => Promise<void>): Env {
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
const STEP = /^UPDATE database_replicas SET status=\?,epoch=\?/;

it("promotes for the proof of this very switchover and no earlier one", async () => {
  const f = await pair();
  await f.synchronous();
  await turnReplica(f.configured, f.id, "switchover");
  const [first] = await f.orders(f.node);
  // The proof of the first is there and its result is on its way when it is given up. The primary
  // wakes, writes, confirms the new epoch and is told to sleep again.
  await f.primary({ held_by: first!.operation }, asleep);
  await env.DB.prepare(
    "UPDATE lifecycle_orders SET result_status='done' WHERE operation=?",
  )
    .bind(first!.operation)
    .run();
  let second = "";
  await runReplicas(
    overtaken(f.configured, STEP, async () => {
      await env.DB.batch([
        env.DB.prepare(
          "UPDATE database_replicas SET status='synchronous',epoch=epoch+1 WHERE database_id=?",
        ).bind(f.id),
        env.DB.prepare(
          "UPDATE lifecycle_orders SET closed_at=? WHERE operation=?",
        ).bind(new Date().toISOString(), first!.operation),
      ]);
      await f.primary({ synchronous: true });
      await turnReplica(f.configured, f.id, "switchover");
      second = (await f.orders(f.node))[0]!.operation;
    }),
    Date.now(),
  );
  expect(second).not.toBe(first!.operation);
  expect(await f.replica()).toMatchObject({ status: "switching", epoch: 3 });
  // The late word of the first sleep, with the result of the second order.
  await f.primary({ held_by: first!.operation }, asleep, [done(second)]);
  expect(await f.status()).toBe("switching");
  expect((await f.page(f.other))!.replication).not.toHaveProperty("promote");
  await f.primary({ held_by: second }, asleep);
  expect(await f.replica()).toMatchObject({ status: "promoting", epoch: 4 });
});

it("drops a step whose replica moved on while it was written", async () => {
  const f = await pair();
  await f.start();
  await f.standby();
  await f.primary();
  expect(await f.replica()).toMatchObject({ status: "arming", epoch: 2 });
  await env.DB.prepare(
    "UPDATE database_replicas SET primary_json=json_set(primary_json,'$.replication.epoch',2,'$.replication.synchronous',json('true')) WHERE database_id=?",
  )
    .bind(f.id)
    .run();
  // The primary misses its standby and is armed again: what it confirmed before counts no more.
  await runReplicas(
    overtaken(f.configured, STEP, async () => {
      for (const status of ["degraded", "arming"])
        await env.DB.prepare(
          "UPDATE database_replicas SET status=?,epoch=epoch+1 WHERE database_id=?",
        )
          .bind(status, f.id)
          .run();
    }),
    Date.now(),
  );
  expect(await f.replica()).toMatchObject({ status: "arming", epoch: 4 });
});

it("does not promote for a proof that is withdrawn while the step is written", async () => {
  for (const change of [
    // The order ended, so nothing holds the sleep any more.
    "UPDATE lifecycle_orders SET closed_at='2026-12-24T00:00:00.000Z' WHERE type='move' AND database_id=?",
    // The primary said something newer.
    `UPDATE database_replicas SET primary_json=json_set(primary_json,'$.state','ready') WHERE database_id=?`,
    // The standby failed.
    `UPDATE database_replicas SET standby_json=json_set(standby_json,'$.state','error') WHERE database_id=?`,
    "UPDATE databases SET generation=generation+1 WHERE id=?",
  ]) {
    const f = await pair();
    await f.synchronous();
    await turnReplica(f.configured, f.id, "switchover");
    const [order] = await f.orders(f.node);
    await f.primary({ held_by: order!.operation }, asleep);
    await env.DB.prepare(
      "UPDATE lifecycle_orders SET result_status='done' WHERE operation=?",
    )
      .bind(order!.operation)
      .run();
    await runReplicas(
      overtaken(f.configured, STEP, async () => {
        await env.DB.prepare(change).bind(f.id).run();
      }),
      Date.now(),
    );
    expect(await f.replica(), change).toMatchObject({
      status: "switching",
      epoch: 2,
    });
    await cleanup();
  }
});

it("starts a turn only with nodes that are ready for it at the write", async () => {
  const f = await pair();
  await f.synchronous();
  const refusedWhile = async (
    kind: "switchover" | "failover",
    change: string,
    undo: string,
    of: string,
  ) => {
    await env.DB.prepare(change).bind(of).run();
    await expect(
      turnReplica(f.configured, f.id, kind),
      change,
    ).rejects.toMatchObject({ code: "conflict" });
    expect(await f.status()).toBe("synchronous");
    expect(await f.orders(f.node)).toEqual([]);
    await env.DB.prepare(undo).bind(of).run();
  };
  const seen = (at: string) =>
    `UPDATE nodes SET last_observed_at='${at}' WHERE id=?`;
  const now = new Date().toISOString();
  for (const kind of ["switchover", "failover"] as const) {
    await refusedWhile(
      kind,
      seen("2026-01-01T00:00:00.000Z"),
      seen(now),
      f.other,
    );
    for (const state of ["error", "ready"])
      await refusedWhile(
        kind,
        `UPDATE database_replicas SET standby_json=json_set(standby_json,'$.state','${state}') WHERE database_id=?`,
        "UPDATE database_replicas SET standby_json=json_set(standby_json,'$.state','standby') WHERE database_id=?",
        f.id,
      );
  }
  await refusedWhile(
    "switchover",
    seen("2026-01-01T00:00:00.000Z"),
    seen(now),
    f.node,
  );
  await refusedWhile(
    "switchover",
    "UPDATE databases SET observed_power='hibernated' WHERE id=?",
    "UPDATE databases SET observed_power='awake' WHERE id=?",
    f.id,
  );
});

it("takes a promotion back only once the standby is stopped for good", async () => {
  const f = await pair();
  await f.synchronous();
  await turnReplica(f.configured, f.id, "switchover");
  const [order] = await f.orders(f.node);
  await f.primary({ held_by: order!.operation }, asleep, [
    done(order!.operation),
  ]);
  await removeReplica(f.configured, f.id);
  expect(await f.status()).toBe("withdrawing");
  // The primary's sleep is held until then.
  expect(await f.orders(f.node)).toHaveLength(1);
  const [drop] = await f.orders(f.other);
  expect(drop).toMatchObject({ type: "superseded", remove_volume: true });
  expect(await f.page(f.other)).toBeUndefined();
  await runReplicas(f.configured, Date.now());
  expect(await f.status()).toBe("withdrawing");
  await f.said(f.other, [], [done(drop!.operation)]);
  expect(await f.status()).toBe("removing");
  expect(await f.orders(f.node)).toEqual([]);
  await f.primary({ synchronous: false });
  expect(await f.status()).toBe("removed");
  expect((await f.page(f.node))!.replication).toBeUndefined();
});

it("fails over only after the primary's node retired it", async () => {
  const f = await pair();
  await f.synchronous();
  await turnReplica(f.configured, f.id, "failover");
  expect(await f.status()).toBe("fencing");
  const [fence] = await f.orders(f.node);
  expect(fence).toMatchObject({ type: "superseded", remove_volume: false });
  await expect(removeReplica(f.configured, f.id)).rejects.toMatchObject({
    code: "conflict",
  });
  // Time proves nothing, and the operator is told.
  await expect(
    runReplicas(f.configured, Date.now() + 11 * 60_000),
  ).rejects.toThrow("replica_fencing_stuck");
  expect(await f.status()).toBe("fencing");
  expect((await f.page(f.other))!.replication).not.toHaveProperty("promote");
  await f.said(f.node, [], [done(fence!.operation)]);
  expect(await f.replica()).toMatchObject({ status: "promoting", epoch: 3 });
  const part = (await f.page(f.other))!.replication;
  expect(part).toHaveProperty("promote");
  expect(part).not.toHaveProperty("promote.end");
  await f.standby({}, READY);
  expect(await f.row()).toMatchObject({
    node_id: f.other,
    generation: 2,
    storage_generation: 2,
  });
});

it("fails a lost node's database over once the provider says that the node is off", async () => {
  const f = await pair();
  await f.synchronous();
  const uid = (await env.DB.prepare("SELECT node_uid FROM nodes WHERE id=?")
    .bind(f.node)
    .first<string>("node_uid"))!;
  await declareNodeLost(f.configured, f.node, {
    expected_node_uid: uid,
    reason: "hardware",
  });
  // The loss is the administrator's word, and so is the failover: some commits may not have waited.
  await expect(
    runReplicas(f.configured, Date.now() + 11 * 60_000),
  ).rejects.toThrow("replica_synchronous_stuck");
  expect(await f.status()).toBe("synchronous");
  await turnReplica(f.configured, f.id, "failover");
  await runReplicas(f.configured, Date.now());
  expect(await f.status()).toBe("fencing");
  await env.DB.prepare(
    "UPDATE node_losses SET tunnel_deleted_at=?1,power_off_requested_at=?1,powered_off_at=?1 WHERE node_id=?2",
  )
    .bind(new Date().toISOString(), f.node)
    .run();
  await runReplicas(f.configured, Date.now());
  expect(await f.status()).toBe("promoting");
});

it("keeps a standby that may lack writes when the primary's node is lost", async () => {
  const f = await pair();
  await f.start();
  await f.standby();
  await declareNodeLost(f.configured, f.node, {
    expected_node_uid: (await env.DB.prepare(
      "SELECT node_uid FROM nodes WHERE id=?",
    )
      .bind(f.node)
      .first<string>("node_uid"))!,
    reason: "hardware",
  });
  await runReplicas(f.configured, Date.now());
  expect(await f.status()).toBe("building");
  expect(await f.row()).toMatchObject({ node_id: f.node });
});

it("never starts a failover or declares a loss itself", async () => {
  const f = await pair();
  await f.synchronous();
  const silent = Date.now() + NODE_STALE_MS + 60_000;
  // The primary's node is silent and its standby lost the stream; then the node says it cannot run it.
  await f.standby({ streaming: false }, {}, [], silent);
  await runReplicas(f.configured, silent);
  await f.primary({}, { state: "error" });
  await runReplicas(f.configured, Date.now());
  expect(await f.replica()).toMatchObject({ status: "synchronous", epoch: 2 });
  expect(await f.orders(f.node)).toEqual([]);
  expect(
    await env.DB.prepare("SELECT COUNT(*) n FROM node_losses").first("n"),
  ).toBe(0);
});

it("removes a standby that serves though nobody promoted it", async () => {
  const f = await pair();
  await f.synchronous();
  await f.standby({}, READY);
  expect(await f.replica()).toMatchObject({
    status: "removing",
    failure: "standby_diverged",
    epoch: 3,
  });
  expect(await f.row()).toMatchObject({ node_id: f.node, generation: 1 });
});

it("removes a standby that fails, and frees the primary", async () => {
  const f = await pair();
  await f.synchronous();
  await f.standby({}, { state: "error", error: "build_failed" });
  expect(await f.replica()).toMatchObject({ status: "removing", epoch: 3 });
  expect((await f.page(f.node))!.replication).toMatchObject({
    synchronous: false,
    epoch: 3,
  });
  // A confirmation of the epoch before does not end it.
  await f.primary({ epoch: 2 });
  expect(await f.status()).toBe("removing");
  await f.primary();
  expect(await f.replica()).toMatchObject({
    status: "failed",
    failure: "build_failed",
  });
  expect(await f.orders(f.other)).toMatchObject([
    { type: "superseded", storage_generation: 2, remove_volume: true },
  ]);
  expect(await f.start()).toMatchObject({
    status: "building",
    epoch: 4,
    storage_generation: 3,
  });
});

it("gives each node only the archive keys of its part", async () => {
  const f = await pair();
  await f.start();
  const entry = (await f.page(f.other))!;
  if (entry.replication?.role !== "standby") throw new Error("no standby");
  const own = entry.archive.credential.id,
    source = entry.replication.source.credential.id;
  const read = (node: string, id: string) =>
    deliverArchiveCredential(keyedEnv(), node, id, Date.now());
  expect(await read(f.other, own)).toMatchObject({ access: "read_write" });
  expect(await read(f.other, source)).toMatchObject({ access: "read_only" });
  expect(await read(f.node, own)).toBeNull();
  await removeReplica(f.configured, f.id);
  for (const id of [own, source]) expect(await read(f.other, id)).toBeNull();
});

it("refuses a replica and what conflicts with one", async () => {
  const f = await pair();
  const refused = async (
    e: Env,
    node: string,
    reason: Record<string, unknown>,
  ) =>
    expect(
      startReplica(e, {
        databaseId: f.id,
        standbyNodeId: node,
      }),
    ).rejects.toMatchObject(reason);
  await refused(f.configured, f.node, { code: "invalid_request" });
  await refused(
    { ...f.configured, NATIVE_REPLICATION_RELEASE_IDS: undefined },
    f.other,
    { code: "conflict", details: { reason: "not_ready" } },
  );
  await env.DB.prepare(
    "UPDATE databases SET sleep_after_seconds=300 WHERE id=?",
  )
    .bind(f.id)
    .run();
  await refused(f.configured, f.other, { code: "conflict" });
  await env.DB.prepare(
    "UPDATE databases SET sleep_after_seconds=NULL WHERE id=?",
  )
    .bind(f.id)
    .run();

  // Neither a replica during a node's maintenance, nor maintenance of a node that has a part in one.
  const maintain = (node: string) =>
    env.DB.prepare("SELECT node_uid FROM nodes WHERE id=?")
      .bind(node)
      .first<string>("node_uid")
      .then((uid) =>
        startNodeMaintenance(env, { nodeId: node, nodeUid: uid! }, () =>
          env.DB.prepare("SELECT 1"),
        ),
      );
  const cycle = await maintain(f.node);
  await refused(f.configured, f.other, { code: "conflict" });
  await recordOrderResults(
    env.DB,
    f.node,
    [done(cycle.operation)],
    new Date().toISOString(),
  );
  await f.start();
  for (const node of [f.node, f.other])
    await expect(maintain(node)).rejects.toMatchObject({ code: "conflict" });
  await expect(
    startDatabaseMove(f.configured, {
      databaseId: f.id,
      targetNodeId: f.other,
    }),
  ).rejects.toThrow();
  for (const [path, body] of [
    ["idle-time", { sleep_after_seconds: 300 }],
    ["resources", { memory_mib: 1024, cpu_millicores: 500, storage_gib: 6 }],
  ] as const)
    expect(
      await refusal(
        await request(`/v1/databases/${f.id}/${path}`, f.admin, "PUT", body),
      ),
    ).toMatchObject({ status: 409, code: "conflict" });
});

it("serves the replica to administrators only", async () => {
  const f = await pair();
  const path = `/v1/databases/${f.id}/replica`;
  const bindings = {
    NATIVE_REPLICATION_RELEASE_IDS: f.configured.NATIVE_REPLICATION_RELEASE_IDS,
  };
  expect((await request(path, f.admin)).status).toBe(404);
  for (const [method, at] of [
    ["GET", path],
    ["DELETE", path],
    ["POST", `${path}/switchover`],
    ["POST", `${path}/failover`],
  ] as const)
    expect(
      (
        await refusal(
          await request(
            at,
            f.integrator,
            method,
            at.endsWith("failover")
              ? { accept_unconfirmed_commits: true }
              : undefined,
          ),
        )
      ).code,
    ).toBe("forbidden");
  await startReplica(
    { ...f.configured, ...bindings },
    {
      databaseId: f.id,
      standbyNodeId: f.other,
    },
  );
  const read = await request(path, f.admin);
  expect(read.status).toBe(200);
  expect(await read.json()).toMatchObject({
    status: "building",
    primary: null,
  });
  const failover = (body?: unknown) =>
    request(`${path}/failover`, f.admin, "POST", body);
  for (const body of [{}, { accept_unconfirmed_commits: false }])
    expect(await refusal(await failover(body))).toMatchObject({
      status: 400,
      code: "invalid_request",
    });
  expect(
    (await refusal(await failover({ accept_unconfirmed_commits: true })))
      .status,
  ).toBe(409);
  expect((await request(path, f.admin, "DELETE")).status).toBe(202);
});
