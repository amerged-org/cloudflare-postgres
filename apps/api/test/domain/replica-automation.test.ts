// SPDX-License-Identifier: Apache-2.0
// The switchovers Cloudflare starts itself (ULTRA plan 9.11), on real D1. Each guard is switched off
// and on again around the same run, so that a guard that is missing starts a switchover and fails.
import { env } from "cloudflare:workers";
import { newDatabaseId, newOperationId } from "@pgcf/contracts";
import { afterEach, expect, it, vi } from "vitest";
import { runCron } from "../../src/cron.ts";
import type { Env } from "../../src/env.ts";
import {
  readReplica,
  removeReplica,
  runReplicas,
  turnReplica,
} from "../../src/domain/database-replicas.ts";
import { startNodeMaintenance } from "../../src/domain/lifecycle-orders.ts";
import { configureNodeRegionPolicy } from "../../src/domain/node-state.ts";
import {
  cancelNodeHandover,
  readNodeHandover,
  runReplicaAutomation,
  scheduleNodeHandover,
  setReplicaAutomation,
} from "../../src/domain/replica-automation.ts";
import { refusal, request } from "./fixtures.ts";
import { addNode, cleanup, done, failed } from "./lifecycle-fixture.ts";
import { forgetSamples, seedSamples, steady } from "./node-samples.ts";
import { asleep, pair } from "./replica-fixture.ts";

afterEach(async () => {
  vi.useRealTimers();
  await env.DB.prepare("DELETE FROM node_handovers").run();
  await cleanup();
});
const MINUTE = 60_000;
const iso = (ms: number) => new Date(ms).toISOString();
type Pair = Awaited<ReturnType<typeof pair>>;

const run = (sql: string, ...values: (string | number | null)[]) =>
  env.DB.prepare(sql)
    .bind(...values)
    .run();
/** The replica has been synchronous for a while. */
const settle = (id: string) =>
  run(
    "UPDATE database_replicas SET status_since=? WHERE database_id=? AND completed_at IS NULL",
    iso(Date.now() - 6 * MINUTE),
    id,
  );
/** What an administrator does: reads the replica, and decides on what was read. */
async function consent(
  id: string,
  causes: { maintenance: boolean; pressure: boolean },
) {
  const read = (await readReplica(env.DB, id))!;
  return setReplicaAutomation(env, id, {
    replica: read.operation,
    revision: read.automation.revision,
    ...causes,
  });
}
/**
 * One run of the automation, with something that happens between its look and its write. `turn`
 * writes in a batch, which nothing before it does.
 */
async function overtaken(on: Env, meanwhile: () => Promise<unknown>) {
  let raced = false;
  const DB = new Proxy(env.DB, {
    get(target, key) {
      if (key === "batch")
        return async (statements: D1PreparedStatement[]) => {
          if (!raced) {
            raced = true;
            await meanwhile();
          }
          return target.batch(statements);
        };
      const value: unknown = Reflect.get(target, key);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
  await runReplicaAutomation({ ...on, DB }, { start: true });
  expect(raced).toBe(true);
}
async function consenting(causes = { maintenance: true, pressure: false }) {
  const f = await pair();
  await f.synchronous();
  await settle(f.id);
  await consent(f.id, causes);
  const uid = (await env.DB.prepare("SELECT node_uid FROM nodes WHERE id=?")
    .bind(f.node)
    .first<string>("node_uid"))!;
  const window = async (from = -MINUTE, until = 60 * MINUTE) =>
    scheduleNodeHandover(f.configured, {
      nodeId: f.node,
      nodeUid: uid,
      previous: (await readNodeHandover(env.DB, f.node))?.operation ?? null,
      notBefore: iso(Date.now() + from),
      notAfter: iso(Date.now() + until),
    });
  const automate = () => runReplicaAutomation(f.configured, { start: true });
  const handover = async () => (await readNodeHandover(env.DB, f.node))!;
  return { ...f, uid, window, automate, handover };
}
/** The primary proves its sleep for the open order, and the standby takes over. */
async function complete(f: Pair) {
  const [order] = await f.orders(f.node);
  await f.primary({ held_by: order!.operation }, asleep, [
    done(order!.operation),
  ]);
  expect(await f.status()).toBe("promoting");
  await f.standby(
    {},
    {
      state: "ready",
      instance: "0f6a9c52-5f0e-4c3a-9a52-0d1f6d2b7c11",
      replication: undefined,
    },
  );
}
/** The replica of a database, written anew: no change of a row may do that. */
async function rewrite(id: string, change: Record<string, unknown>) {
  const row = {
    ...(await env.DB.prepare(
      "SELECT * FROM database_replicas WHERE database_id=?",
    )
      .bind(id)
      .first<Record<string, unknown>>())!,
    ...change,
  };
  await run("DELETE FROM database_replicas WHERE database_id=?", id);
  await insert("database_replicas", row);
}
const insert = (table: string, row: Record<string, unknown>) =>
  env.DB.prepare(
    `INSERT INTO ${table}(${Object.keys(row).join(",")}) VALUES(${Object.keys(
      row,
    )
      .map(() => "?")
      .join(",")})`,
  )
    .bind(...Object.values(row))
    .run();
/** Another replicated database on the same two nodes, a copy of the first. */
async function twin(f: Pair): Promise<string> {
  const id = newDatabaseId(),
    operation = newOperationId();
  const copy = async (table: string, change: Record<string, unknown>) => {
    const row = {
      ...(await env.DB.prepare(
        `SELECT * FROM ${table} WHERE ${table === "databases" ? "id" : "database_id"}=?`,
      )
        .bind(f.id)
        .first<Record<string, unknown>>())!,
      ...change,
    };
    await insert(table, row);
  };
  const archive = `s3://fixture-archive/${id}`;
  await copy("databases", { id, name: id, archive_path: archive });
  const replaced = (json: string) =>
    json.replaceAll(f.id, id).replaceAll(first.operation, operation);
  const first = (await env.DB.prepare(
    "SELECT operation,primary_json,standby_json FROM database_replicas WHERE database_id=?",
  )
    .bind(f.id)
    .first<{
      operation: string;
      primary_json: string;
      standby_json: string;
    }>())!;
  await copy("database_replicas", {
    operation,
    database_id: id,
    primary_archive_path: archive,
    archive_path: `${archive}-standby`,
    primary_json: replaced(first.primary_json),
    standby_json: replaced(first.standby_json),
  });
  return id;
}

it("hands over nothing without a consent, a window and its beginning", async () => {
  const f = await consenting({ maintenance: false, pressure: true });
  await expect(f.window()).rejects.toMatchObject({ code: "conflict" });
  await f.automate();
  expect(await f.status()).toBe("synchronous");

  await consent(f.id, { maintenance: true, pressure: false });
  // The consent alone starts nothing.
  await f.automate();
  expect(await f.status()).toBe("synchronous");
  for (const [from, until] of [
    [0, 19 * MINUTE],
    [0, 25 * 60 * MINUTE],
    [-60 * MINUTE, 10 * MINUTE],
    [31 * 24 * 60 * MINUTE, 31 * 24 * 60 * MINUTE + 60 * MINUTE],
  ])
    await expect(f.window(from, until)).rejects.toMatchObject({
      code: "invalid_request",
    });
  await expect(
    scheduleNodeHandover(f.configured, {
      nodeId: f.node,
      nodeUid: crypto.randomUUID(),
      previous: null,
      notBefore: iso(Date.now()),
      notAfter: iso(Date.now() + 60 * MINUTE),
    }),
  ).rejects.toMatchObject({ code: "conflict" });

  const open = await f.window(10 * MINUTE, 60 * MINUTE);
  expect(open).toMatchObject({
    status: "scheduled",
    waiting: [{ database_id: f.id, status: "synchronous", waits_for: null }],
  });
  await f.automate();
  expect(await f.status()).toBe("synchronous");
  expect(await f.orders(f.node)).toEqual([]);
});

it("hands the node's consenting databases over one at a time, and repeats nothing", async () => {
  const f = await consenting();
  const second = await twin(f);
  await run(
    "UPDATE database_replicas SET status_since=? WHERE database_id=?",
    iso(Date.now() - 7 * MINUTE),
    f.id,
  );
  const { operation } = await f.window();
  // Two crons at once, and one more: one switchover, one order.
  await Promise.all([f.automate(), f.automate()]);
  await f.automate();
  const turning = async () =>
    (
      await env.DB.prepare(
        "SELECT database_id FROM database_replicas WHERE status='switching' AND primary_node_id=?",
      )
        .bind(f.node)
        .all<{ database_id: string }>()
    ).results.map((row) => row.database_id);
  expect(await turning()).toEqual([f.id]);
  expect(await f.orders(f.node)).toHaveLength(1);
  const replica = await f.replica();
  expect(replica.turn).toMatchObject({ kind: "switchover", cause: "handover" });
  // The primary's page names the open turn, which holds it down.
  expect((await f.page(f.node))!.replication).toMatchObject({
    turn: replica.turn!.operation,
  });
  expect(await f.handover()).toMatchObject({ status: "running" });
  await complete(f);
  expect(await f.replica()).toMatchObject({ status: "promoted" });
  expect(await f.row()).toMatchObject({ node_id: f.other });
  expect(await f.handover()).toMatchObject({
    operation,
    status: "running",
    handed_over: [f.id],
    waiting: [{ database_id: second }],
  });

  // The window ends before the other one had its turn.
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(Date.now() + 55 * MINUTE);
  await f.automate();
  vi.useRealTimers();
  expect(await f.handover()).toMatchObject({
    status: "expired",
    reason: null,
    remaining: {
      primaries_without_consent: 0,
      standbys: 0,
      databases_without_replica: 0,
    },
  });
});

it("ends once every consenting database has moved, and leaves the maintenance to the operator", async () => {
  const f = await consenting();
  await f.window();
  await f.automate();
  await complete(f);
  await f.automate();
  expect(await f.handover()).toMatchObject({
    status: "done",
    handed_over: [f.id],
    waiting: [],
  });
  const maintenance = await env.DB.prepare(
    "SELECT COUNT(*) n FROM lifecycle_orders WHERE type='maintenance'",
  ).first<number>("n");
  expect(maintenance).toBe(0);
  const placement = await env.DB.prepare(
    "SELECT database_placement_closed_at FROM nodes WHERE id=?",
  )
    .bind(f.node)
    .first("database_placement_closed_at");
  expect(placement).toBeNull();
});

/** Every fact a switchover of its own needs, taken away and given back around the same run. */
const json = (side: string, path: string, value: string) =>
  `UPDATE database_replicas SET ${side}_json=json_set(${side}_json,'$.${path}',json('${value}')) WHERE database_id=?`;
const OLD = "2026-01-01T00:00:00.000Z";
const GUARDS: [string, (f: Pair) => [string, string, string]][] = [
  [
    "primary_release_too_old",
    (f) => [
      json("primary", "replication.durable_hold", "false"),
      json("primary", "replication.durable_hold", "true"),
      f.id,
    ],
  ],
  [
    "stream_absent",
    (f) => [
      json("primary", "replication.stream", '"absent"'),
      json("primary", "replication.stream", '"streaming"'),
      f.id,
    ],
  ],
  [
    "stream_absent",
    (f) => [
      json("standby", "replication.streaming", "false"),
      json("standby", "replication.streaming", "true"),
      f.id,
    ],
  ],
  [
    "archive_failing",
    (f) => [
      json("primary", "archive_failing_since", `"${OLD}"`),
      json("primary", "archive_failing_since", "null"),
      f.id,
    ],
  ],
  [
    "primary_not_ready",
    (f) => [
      json("primary", "replication.synchronous", "false"),
      json("primary", "replication.synchronous", "true"),
      f.id,
    ],
  ],
  [
    "primary_not_heard",
    (f) => [
      `UPDATE database_replicas SET primary_at='${OLD}' WHERE database_id=?`,
      `UPDATE database_replicas SET primary_at='${iso(Date.now())}' WHERE database_id=?`,
      f.id,
    ],
  ],
  [
    "standby_not_heard",
    (f) => [
      `UPDATE database_replicas SET standby_at='${OLD}' WHERE database_id=?`,
      `UPDATE database_replicas SET standby_at='${iso(Date.now())}' WHERE database_id=?`,
      f.id,
    ],
  ],
  [
    "settling",
    (f) => [
      `UPDATE database_replicas SET status_since='${iso(Date.now())}' WHERE database_id=?`,
      `UPDATE database_replicas SET status_since='${iso(Date.now() - 6 * MINUTE)}' WHERE database_id=?`,
      f.id,
    ],
  ],
];
it("starts none while any fact that it rests on is missing at the write", async () => {
  const f = await consenting();
  await f.window();
  for (const [reason, change] of GUARDS) {
    const [take, give, of] = change(f);
    await run(take, of);
    await f.automate();
    expect(await f.status(), take).toBe("synchronous");
    expect((await f.handover()).waiting, take).toMatchObject([
      { waits_for: reason },
    ]);
    await run(give, of);
  }
  // Another switchover of the region runs, whoever started it.
  const other = await twin(f);
  await consent(other, { maintenance: false, pressure: false });
  await turnReplica(f.configured, other, "switchover");
  await f.automate();
  expect(await f.status()).toBe("synchronous");
  await run(
    "UPDATE database_replicas SET status='synchronous',epoch=epoch+1 WHERE database_id=?",
    other,
  );
  await f.automate();
  expect(await f.status()).toBe("switching");
});

it("does not start what was cancelled, withdrawn or ended between its look and its write", async () => {
  for (const meanwhile of [
    (f: Awaited<ReturnType<typeof consenting>>) =>
      f
        .handover()
        .then((open) =>
          cancelNodeHandover(f.configured, f.node, open.operation),
        ),
    (f: Awaited<ReturnType<typeof consenting>>) =>
      consent(f.id, { maintenance: false, pressure: false }),
    (f: Awaited<ReturnType<typeof consenting>>) =>
      f.primary({
        synchronous: true,
        stream: "absent",
        absent_since: iso(Date.now()),
      }),
  ]) {
    const f = await consenting();
    await f.window();
    await overtaken(f.configured, () => meanwhile(f));
    expect(await f.status()).not.toBe("switching");
    expect(await f.orders(f.node)).toEqual([]);
    await run("DELETE FROM node_handovers");
  }
});

it("tries a busy database again and stops at any other refusal, until an administrator looks", async () => {
  const f = await consenting();
  await f.window();
  await f.automate();
  const [busy] = await f.orders(f.node);
  await f.primary({ synchronous: true }, {}, [
    failed(busy!.operation, "power_busy"),
  ]);
  expect(await f.replica()).toMatchObject({
    status: "synchronous",
    epoch: 3,
    automation: { maintenance: true, halted: null },
    turn: { cause: null },
  });
  await f.primary({ synchronous: true });
  await f.automate();
  expect(await f.status()).toBe("synchronous");
  await settle(f.id);
  await f.automate();
  expect(await f.status()).toBe("switching");

  // The archive did not drain: clients waited for it, so it is not simply tried again.
  const [archive] = await f.orders(f.node);
  await f.primary({ synchronous: true }, {}, [
    failed(archive!.operation, "power_archive"),
  ]);
  expect((await f.replica()).automation.halted).toBe("power_archive");
  await f.primary({ synchronous: true });
  await settle(f.id);
  await expect(f.automate()).rejects.toThrow("replica_automation_halted");
  expect(await f.status()).toBe("synchronous");
  expect(await f.handover()).toMatchObject({
    status: "stopped",
    reason: "power_archive",
  });
  await expect(f.window()).rejects.toMatchObject({ code: "conflict" });

  // An administrator still may, and their switchover halts nothing.
  await turnReplica(f.configured, f.id, "switchover");
  expect((await f.replica()).turn).toMatchObject({ cause: null });
  const [mine] = await f.orders(f.node);
  await f.primary({ synchronous: true }, {}, [
    failed(mine!.operation, "power_archive"),
  ]);
  await consent(f.id, { maintenance: true, pressure: false });
  expect((await f.replica()).automation.halted).toBeNull();
  await f.primary({ synchronous: true });
  await settle(f.id);
  await f.window();
  await f.automate();
  expect(await f.status()).toBe("switching");
});

it("takes a decision only on the replica and the revision it was made on", async () => {
  const f = await consenting({ maintenance: false, pressure: false });
  const read = await f.replica();
  const decide = (
    revision: number,
    maintenance: boolean,
    replica = read.operation,
  ) =>
    setReplicaAutomation(f.configured, f.id, {
      replica,
      revision,
      maintenance,
      pressure: false,
    });
  const first = read.automation.revision;
  const said = await decide(first, true);
  expect(said.automation).toEqual({
    maintenance: true,
    pressure: false,
    halted: null,
    revision: first + 1,
  });
  // The answer was lost: the same request changes nothing more, and another one on it is refused.
  expect((await decide(first, true)).automation).toEqual(said.automation);
  await expect(decide(first, false)).rejects.toMatchObject({
    code: "conflict",
  });

  // A switchover that is given up halts the automation. The request from before does not lift that.
  await f.window();
  await f.automate();
  const [order] = await f.orders(f.node);
  await f.primary({ synchronous: true }, {}, [
    failed(order!.operation, "power_archive"),
  ]);
  for (const revision of [first, first + 1])
    await expect(decide(revision, true)).rejects.toMatchObject({
      code: "conflict",
    });
  expect((await f.replica()).automation).toMatchObject({
    halted: "power_archive",
    revision: first + 2,
  });
  await decide(first + 2, false);
  // Nor does it bring back a consent that was withdrawn since.
  await expect(decide(first, true)).rejects.toMatchObject({
    code: "conflict",
  });
  expect((await f.replica()).automation.maintenance).toBe(false);
  // One that would change nothing was still not made on what is there.
  await expect(decide(first + 1, false)).rejects.toMatchObject({
    code: "conflict",
  });

  // The next replica of the database starts at the same revision, and hears none of it.
  const next = newOperationId();
  await rewrite(f.id, {
    operation: next,
    automation_revision: first,
    handover: null,
  });
  await expect(decide(first, true)).rejects.toMatchObject({
    code: "conflict",
  });
  expect(await f.replica()).toMatchObject({
    operation: next,
    automation: { maintenance: false, revision: first },
  });
});

it("schedules one handover after each, and cancels only the one it is asked to", async () => {
  const f = await consenting();
  const window = {
    nodeId: f.node,
    nodeUid: f.uid,
    notBefore: iso(Date.now()),
    notAfter: iso(Date.now() + 60 * MINUTE),
  };
  const schedule = (previous: string | null, change = {}) =>
    scheduleNodeHandover(f.configured, { ...window, previous, ...change });
  const count = () =>
    env.DB.prepare("SELECT COUNT(*) n FROM node_handovers").first<number>("n");
  const [first, twice] = await Promise.all([schedule(null), schedule(null)]);
  expect(twice).toEqual(first);
  const cancel = (operation: string) =>
    cancelNodeHandover(f.configured, f.node, operation);
  expect(await cancel(first.operation)).toMatchObject({ status: "cancelled" });
  // The request of the cancelled one arrives once more. It opens nothing.
  expect(await schedule(null)).toMatchObject({
    operation: first.operation,
    status: "cancelled",
  });
  for (const change of [
    { notAfter: iso(Date.now() + 90 * MINUTE) },
    { notBefore: iso(Date.now() + MINUTE) },
  ])
    await expect(schedule(null, change)).rejects.toMatchObject({
      code: "conflict",
    });
  await expect(schedule(newOperationId())).rejects.toMatchObject({
    code: "conflict",
  });
  await f.automate();
  expect(await f.status()).toBe("synchronous");
  expect(await count()).toBe(1);

  const second = await schedule(first.operation);
  expect(second.status).toBe("running");
  // So does the cancellation of the first, and the request that scheduled it.
  expect(await cancel(first.operation)).toMatchObject({
    operation: first.operation,
    status: "cancelled",
  });
  expect(await schedule(null)).toMatchObject({ operation: first.operation });
  expect(await f.handover()).toMatchObject({
    operation: second.operation,
    status: "running",
  });
  await expect(cancel(newOperationId())).rejects.toMatchObject({
    code: "not_found",
  });
  await expect(
    cancelNodeHandover(f.configured, f.other, second.operation),
  ).rejects.toMatchObject({ code: "not_found" });
  expect((await f.handover()).status).toBe("running");
  expect(await count()).toBe(2);
});

it("promotes on nothing but the held sleep of this replica, epoch and turn", async () => {
  const f = await consenting();
  await f.window();
  await f.automate();
  const [order] = await f.orders(f.node);
  const operation = order!.operation;
  const { epoch } = await f.replica();
  for (const wrong of [
    { held_by: newOperationId() },
    { held_by: operation, epoch: epoch - 1 },
    { held_by: operation, epoch: epoch + 1 },
    { held_by: operation, operation: newOperationId() },
    { held_by: operation, durable_hold: false },
    { held_by: operation, durable_hold: undefined },
  ]) {
    await f.primary(wrong, asleep, [done(operation)]);
    await runReplicas(f.configured, Date.now());
    expect(await f.status(), JSON.stringify(wrong)).toBe("switching");
  }
  await f.primary({ held_by: operation }, asleep, [done(operation)]);
  expect(await f.status()).toBe("promoting");
});

it("halts when the primary gives no proof in time or the standby refuses it", async () => {
  const f = await consenting();
  await f.window();
  await f.automate();
  // The primary's node goes silent: no answer is no proof, however long it lasts.
  await runReplicas(f.configured, Date.now() + 9 * MINUTE);
  expect(await f.status()).toBe("switching");
  await runReplicas(f.configured, Date.now() + 11 * MINUTE);
  expect(await f.replica()).toMatchObject({
    status: "synchronous",
    automation: { halted: "switchover_timeout" },
  });
  expect(await f.row()).toMatchObject({ node_id: f.node });
  await consent(f.id, { maintenance: true, pressure: false });

  const g = await consenting();
  await g.window();
  await g.automate();
  const [order] = await g.orders(g.node);
  await g.primary({ held_by: order!.operation }, asleep, [
    done(order!.operation),
  ]);
  await g.standby({ refusal: "wal_incomplete" });
  expect(await g.replica()).toMatchObject({
    status: "degraded",
    automation: { halted: "wal_incomplete" },
  });
  await expect(g.automate()).rejects.toThrow("replica_automation_halted");
  expect(await g.handover()).toMatchObject({
    status: "stopped",
    reason: "wal_incomplete",
  });
});

it("stops the handover when a replica is removed or the node is lost under it", async () => {
  const f = await consenting();
  await f.window();
  await f.automate();
  await removeReplica(f.configured, f.id);
  await f.automate();
  expect(await f.handover()).toMatchObject({
    status: "stopped",
    reason: "switchover_failed",
  });

  const g = await consenting();
  await g.window();
  await run("UPDATE nodes SET lost_at=? WHERE id=?", iso(Date.now()), g.node);
  await g.automate();
  expect(await g.handover()).toMatchObject({
    status: "stopped",
    reason: "node_lost",
  });
  // It is never failed over for it.
  expect(await g.status()).toBe("synchronous");
  await runReplicas(g.configured, Date.now());
  expect(await g.status()).toBe("synchronous");
});

it(
  "starts nothing in a cron whose replica step failed or did not end",
  // Three whole cron runs, one of which waits for a step that never ends.
  { timeout: 60_000 },
  async () => {
    const f = await consenting();
    await f.window();
    const broken = (all: () => Promise<never>) => ({
      ...f.configured,
      DB: new Proxy(env.DB, {
        get(target, key) {
          if (key === "prepare")
            return (sql: string) =>
              sql.startsWith(
                "SELECT operation,completed_at FROM database_replicas",
              )
                ? { all }
                : target.prepare(sql);
          const value: unknown = Reflect.get(target, key);
          return typeof value === "function" ? value.bind(target) : value;
        },
      }),
    });
    for (const [all, error_code] of [
      [() => Promise.reject(new Error("d1_unavailable")), "d1_unavailable"],
      [() => new Promise<never>(() => {}), "step_timeout"],
    ] as const) {
      const ran = await runCron(broken(all), Date.now(), 1500);
      expect(ran.step_failures).toContainEqual({
        step: "database_replicas",
        error_code,
      });
      expect(ran.step_ms).toHaveProperty("replica_automation");
      expect(await f.status()).toBe("synchronous");
      expect(await f.orders(f.node)).toEqual([]);
    }
    // A handover that is over still ends, and the next whole run starts what is due.
    await runReplicaAutomation(f.configured, { start: false });
    expect((await f.handover()).status).toBe("running");
    await runCron(f.configured);
    expect(await f.status()).toBe("switching");
    await complete(f);
    await runReplicaAutomation(f.configured, { start: false });
    expect((await f.handover()).status).toBe("done");
  },
);

it(
  "goes by the clock of the write, however late that comes",
  { timeout: 60_000 },
  async () => {
    const LATE = 1700,
      SOON = 1300;
    const late = () => new Promise((resolve) => setTimeout(resolve, LATE));
    const f = await consenting();
    const open = (until: number) =>
      run(
        "INSERT INTO node_handovers(operation,node_id,region_id,not_before,not_after,created_at) VALUES(?,?,?,?,?,?)",
        newOperationId(),
        f.node,
        f.region,
        iso(Date.now() - MINUTE),
        iso(until),
        iso(Date.now() - MINUTE),
      );
    const heard = async (primary = 0, standby = 0, nodes = [0, 0]) => {
      await run(
        "UPDATE database_replicas SET primary_at=?,standby_at=? WHERE database_id=?",
        iso(Date.now() - primary),
        iso(Date.now() - standby),
        f.id,
      );
      for (const [i, node] of [f.node, f.other].entries())
        await run(
          "UPDATE nodes SET last_observed_at=? WHERE id=?",
          iso(Date.now() - nodes[i]!),
          node,
        );
    };
    const fades = 5 * MINUTE - SOON,
      silent = 3 * MINUTE - SOON;
    for (const [what, prepare] of [
      [
        "the window has ten minutes left at the look only",
        async () => {
          await heard();
          await open(Date.now() + 10 * MINUTE + SOON);
        },
      ],
      ["the primary's report is old by then", () => heard(fades)],
      ["the standby's report is old by then", () => heard(0, fades)],
      ["the primary's node is silent by then", () => heard(0, 0, [silent, 0])],
      ["the standby's node is silent by then", () => heard(0, 0, [0, silent])],
    ] as const) {
      await run("DELETE FROM node_handovers");
      if (!what.startsWith("the window")) await open(Date.now() + 60 * MINUTE);
      await prepare();
      await overtaken(f.configured, late);
      expect(await f.status(), what).toBe("synchronous");
      expect(await f.orders(f.node), what).toEqual([]);
    }
    // Pressure too: a node that has not reported since is not known to be under any.
    await run("DELETE FROM node_handovers");
    await consent(f.id, { maintenance: false, pressure: true });
    await configureNodeRegionPolicy(env.DB, {
      region_id: f.region,
      capacity_alert_policy: {},
    });
    const measured = async (age: number) => {
      await heard();
      for (const [node, ramPpm] of [
        [f.node, 900_000],
        [f.other, 200_000],
      ] as const) {
        await forgetSamples(node);
        await seedSamples(node, steady(Date.now() - age, 32, { ramPpm }));
      }
    };
    await measured(silent);
    await overtaken(f.configured, late);
    expect(await f.status(), "old measurements").toBe("synchronous");
    // The same delay stops nothing whose facts still stand.
    await measured(0);
    await overtaken(f.configured, late);
    expect(await f.status()).toBe("switching");
  },
);

it("hands no further database over once a member of the handover was given up or failed", async () => {
  const other = (id: string) =>
    env.DB.prepare(
      "SELECT status FROM database_replicas WHERE database_id=? ORDER BY completed_at IS NULL DESC",
    )
      .bind(id)
      .first<string>("status");
  const f = await consenting();
  const second = await twin(f);
  await run(
    "UPDATE database_replicas SET status_since=? WHERE database_id=?",
    iso(Date.now() - 7 * MINUTE),
    f.id,
  );
  await f.window();
  await f.automate();
  expect(await f.status()).toBe("switching");
  const [order] = await f.orders(f.node);
  await f.primary({ synchronous: true }, {}, [
    failed(order!.operation, "power_archive"),
  ]);
  // The handover is over in the write that gave the switchover up, before any cron ran, so that
  // an administrator who lifts the halt at once does not make it go on.
  expect(await f.handover()).toMatchObject({
    status: "stopped",
    reason: "power_archive",
  });
  await consent(f.id, { maintenance: true, pressure: false });
  await f.automate();
  expect(await other(second)).toBe("synchronous");

  // A sibling that fails between the look at the second database and its write.
  for (const change of [
    "automation_halted='power_archive',automation_revision=automation_revision+1",
    "handover=(SELECT operation FROM node_handovers WHERE completed_at IS NULL),status='removing',epoch=epoch+1",
  ]) {
    await f.window();
    await run(
      "UPDATE database_replicas SET status_since=? WHERE database_id=?",
      iso(Date.now()),
      f.id,
    );
    await overtaken(f.configured, () =>
      run(`UPDATE database_replicas SET ${change} WHERE database_id=?`, f.id),
    );
    expect(await other(second), change).toBe("synchronous");
    await f.automate().catch(() => {});
    expect((await f.handover()).status, change).toBe("stopped");
    if (change.startsWith("automation"))
      await consent(f.id, { maintenance: true, pressure: false });
  }
  expect(
    await env.DB.prepare(
      "SELECT COUNT(*) n FROM lifecycle_orders WHERE type='move' AND database_id=?",
    )
      .bind(second)
      .first("n"),
  ).toBe(0);
});

it("refuses in D1 itself an automatic failover and a switchover without its consent", async () => {
  const f = await consenting({ maintenance: false, pressure: true });
  const start = (
    status: string,
    kind: string,
    cause: string,
    handover: string | null = null,
  ) =>
    run(
      "UPDATE database_replicas SET status=?,turn=?,turn_kind=?,turn_cause=?,handover=? WHERE database_id=?",
      status,
      newOperationId(),
      kind,
      cause,
      handover,
      f.id,
    );
  await expect(start("fencing", "failover", "pressure")).rejects.toThrow(
    "database_replica_automatic",
  );
  await expect(start("switching", "failover", "pressure")).rejects.toThrow(
    "database_replica_automatic",
  );
  await expect(start("switching", "switchover", "handover")).rejects.toThrow(
    "database_replica_automatic",
  );
  await consent(f.id, { maintenance: true, pressure: true });
  const { operation } = await f.window();
  await run(
    "UPDATE database_replicas SET automatic_maintenance=0,automation_revision=automation_revision+1 WHERE database_id=?",
    f.id,
  );
  await expect(
    start("switching", "switchover", "handover", operation),
  ).rejects.toThrow("database_replica_automatic");
  await run(
    "UPDATE database_replicas SET automation_halted='power_archive',automation_revision=automation_revision+1 WHERE database_id=?",
    f.id,
  );
  await expect(start("switching", "switchover", "pressure")).rejects.toThrow(
    "database_replica_automatic",
  );
  await run(
    "UPDATE database_replicas SET automation_halted=NULL,automation_revision=automation_revision+1 WHERE database_id=?",
    f.id,
  );
  // Nothing lifts a halt or a consent without counting it.
  for (const change of [
    "automatic_maintenance=1",
    "automatic_pressure=0",
    "automation_halted='power_archive'",
    "automation_revision=automation_revision+2",
    "automation_revision=0",
  ])
    await expect(
      run(`UPDATE database_replicas SET ${change} WHERE database_id=?`, f.id),
      change,
    ).rejects.toThrow("database_replica_automation_revision");
  await start("switching", "switchover", "pressure");
  // Nobody relabels a turn that runs.
  await expect(
    run(
      "UPDATE database_replicas SET turn_cause='handover' WHERE database_id=?",
      f.id,
    ),
  ).rejects.toThrow("database_replica_automatic");
});

it("moves a consenting database off a node under sustained pressure, to one that is not", async () => {
  const f = await consenting({ maintenance: false, pressure: true });
  const at = Date.now();
  const high = { ramPpm: 900_000 },
    low = { ramPpm: 200_000, cpuPpm: 200_000 };
  const samples = async (
    primary: Parameters<typeof steady>[2] | null,
    standby: Parameters<typeof steady>[2] | null,
    minutes = 32,
  ) => {
    for (const [node, load] of [
      [f.node, primary],
      [f.other, standby],
    ] as const) {
      await forgetSamples(node);
      if (load) await seedSamples(node, steady(at, minutes, load));
      else
        await run(
          "UPDATE nodes SET last_observed_at=? WHERE id=?",
          iso(at),
          node,
        );
    }
  };
  const stays = async (why: string) => {
    await f.automate();
    expect(await f.status(), why).toBe("synchronous");
  };
  await samples(high, low);
  await stays("no policy of the region says what pressure is");
  await configureNodeRegionPolicy(env.DB, {
    region_id: f.region,
    capacity_alert_policy: {},
  });
  await samples(high, low, 10);
  await stays("ten minutes are not the window");
  await samples(low, low);
  await stays("no pressure");
  await samples(high, high);
  await stays("the standby's node is under pressure too");
  await samples(high, null);
  await stays("nothing is known of the standby's node");
  await samples(null, low);
  await stays("nothing is known of the primary's node");
  // A third node of the region is under pressure, or is the only one that is not.
  const third = await addNode(f.region);
  await samples(low, low);
  await forgetSamples(third);
  await seedSamples(third, steady(at, 32, high));
  await stays("the pressure is on another node");
  await forgetSamples(third);
  await samples(high, high);
  await seedSamples(third, steady(at, 32, low));
  await stays("only a node without the standby has room");
  await samples(high, low);
  await consent(f.id, { maintenance: true, pressure: false });
  await stays("no consent for this cause");
  // Beside one that consents and is halted, and one that is not ready, it is still left alone.
  const second = await twin(f);
  const neighbour = (change: string) =>
    run(`UPDATE database_replicas SET ${change} WHERE database_id=?`, second);
  await neighbour(
    `automatic_pressure=1,automation_revision=automation_revision+1,status_since='${iso(at)}'`,
  );
  await stays("only its neighbour consents");
  await consent(f.id, { maintenance: false, pressure: true });
  await neighbour(
    `status_since='${iso(at - 8 * MINUTE)}',automation_halted='power_archive',automation_revision=automation_revision+1`,
  );
  // The halted one is passed over, and still reported.
  await expect(f.automate()).rejects.toThrow("replica_automation_halted");
  await neighbour(
    "automation_halted=NULL,automation_revision=automation_revision+1",
  );
  expect(await f.replica()).toMatchObject({
    status: "switching",
    turn: { kind: "switchover", cause: "pressure" },
  });
  await complete(f);
  expect(await f.row()).toMatchObject({ node_id: f.other });
  // The samples that remain are from before it: they are no evidence for the next one.
  const waits = async () =>
    env.DB.prepare("SELECT status FROM database_replicas WHERE database_id=?")
      .bind(second)
      .first("status");
  await f.automate();
  expect(await waits()).toBe("synchronous");
  // Its whole window has passed once more, and the pressure lasted.
  await rewrite(f.id, { completed_at: iso(at - 33 * MINUTE) });
  await f.automate();
  expect(await waits()).toBe("switching");
});

it("starts no switchover for pressure that is not exactly what it measured at the write", async () => {
  const f = await consenting({ maintenance: false, pressure: true });
  const at = Date.now();
  const high = { ramPpm: 900_000 },
    low = { ramPpm: 200_000, cpuPpm: 200_000 };
  await configureNodeRegionPolicy(env.DB, {
    region_id: f.region,
    capacity_alert_policy: {},
  });
  const measured = async () => {
    for (const [node, load] of [
      [f.node, high],
      [f.other, low],
    ] as const) {
      await forgetSamples(node);
      await seedSamples(node, steady(at, 32, load));
    }
  };
  const policy = "UPDATE node_region_policies SET capacity_alert_policy=";
  const newest = (node: string, load: typeof high) =>
    seedSamples(node, [{ at: at + 1000, ...load }]);
  for (const [what, meanwhile] of [
    ["the standby's node fills up", () => newest(f.other, high)],
    ["the standby's node reports again", () => newest(f.other, low)],
    ["the pressure ends", () => newest(f.node, low)],
    [
      "one minute of the pressure is corrected",
      () =>
        run(
          "UPDATE node_minutes SET memory_used_bytes_sum=0 WHERE node_id=? AND minute=?",
          f.node,
          Math.floor(at / MINUTE) - 10,
        ),
    ],
    [
      "the standby's node goes silent",
      () => run("UPDATE nodes SET last_sample_json=NULL WHERE id=?", f.other),
    ],
    [
      "the operator changes the thresholds",
      () => run(`${policy}NULL WHERE region_id=?`, f.region),
    ],
  ] as const) {
    await measured();
    await overtaken(f.configured, meanwhile);
    expect(await f.status(), what).toBe("synchronous");
    expect(await f.orders(f.node), what).toEqual([]);
  }
  await configureNodeRegionPolicy(env.DB, {
    region_id: f.region,
    capacity_alert_policy: {},
  });
  // The next look decides on what is measured then.
  await measured();
  await newest(f.other, low);
  await f.automate();
  expect(await f.status()).toBe("switching");
});

it("runs one statement a minute while nobody consented", async () => {
  await pair();
  let statements = 0;
  const DB = new Proxy(env.DB, {
    get(target, key) {
      if (key === "prepare" || key === "batch") statements++;
      const value: unknown = Reflect.get(target, key);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
  await runReplicaAutomation({ ...env, DB }, { start: true });
  expect(statements).toBe(1);
});

it("is looked at by the cron while a handover is open, also when no replica is left", async () => {
  expect(await runReplicas(env, Date.now())).toBe("none");
  const f = await consenting();
  await f.window();
  await run("DELETE FROM database_replicas WHERE database_id=?", f.id);
  expect(await runReplicas(env, Date.now())).toBe("looked");
  await f.automate();
  expect((await f.handover()).status).toBe("done");
  expect(await runReplicas(env, Date.now())).toBe("none");
});

it("keeps a node with a replica from its maintenance until the handover is through", async () => {
  const f = await consenting();
  const maintain = () =>
    startNodeMaintenance(f.configured, { nodeId: f.node, nodeUid: f.uid }, () =>
      env.DB.prepare("SELECT 1"),
    );
  await expect(maintain()).rejects.toMatchObject({ code: "conflict" });
  await f.window();
  await f.automate();
  await expect(maintain()).rejects.toMatchObject({ code: "conflict" });
  await complete(f);
  expect(await maintain()).toMatchObject({ status: "open" });
});

it("serves the automation and the handover to administrators only", async () => {
  const f = await consenting({ maintenance: false, pressure: false });
  const automation = `/v1/databases/${f.id}/replica/automation`,
    handover = `/v1/nodes/${f.node}/handover`,
    consent = {
      expected_operation: (await f.replica()).operation,
      expected_revision: (await f.replica()).automation.revision,
      maintenance: true,
      pressure: false,
    },
    window = {
      expected_node_uid: f.uid,
      previous_handover: null,
      not_before: iso(Date.now()),
      not_after: iso(Date.now() + 60 * MINUTE),
    };
  for (const [method, path, body] of [
    ["PUT", automation, consent],
    ["POST", handover, window],
    ["GET", handover, undefined],
    ["DELETE", `${handover}/${newOperationId()}`, undefined],
  ] as const)
    expect(
      (await refusal(await request(path, f.integrator, method, body))).code,
      `${method} ${path}`,
    ).toBe("forbidden");
  expect((await request(handover, f.admin)).status).toBe(404);
  expect((await request(handover, f.admin, "POST", window)).status).toBe(409);
  for (const missing of ["expected_operation", "expected_revision", "pressure"])
    expect(
      (
        await request(automation, f.admin, "PUT", {
          ...consent,
          [missing]: undefined,
        })
      ).status,
      missing,
    ).toBe(400);
  for (let i = 0; i < 2; i++) {
    const set = await request(automation, f.admin, "PUT", consent);
    expect(await set.json()).toMatchObject({
      automation: {
        maintenance: true,
        pressure: false,
        halted: null,
        revision: consent.expected_revision + 1,
      },
    });
  }
  expect(
    (
      await request(automation, f.admin, "PUT", {
        ...consent,
        maintenance: false,
      })
    ).status,
  ).toBe(409);
  expect(
    (
      await request(handover, f.admin, "POST", {
        ...window,
        previous_handover: undefined,
      })
    ).status,
  ).toBe(400);
  const first = await request(handover, f.admin, "POST", window);
  expect(first.status).toBe(202);
  const open = await first.json<{ operation: string }>();
  // The answer was lost, and the request comes again.
  const again = await request(handover, f.admin, "POST", window);
  expect(await again.json()).toEqual(open);
  expect(
    (
      await request(handover, f.admin, "POST", {
        ...window,
        not_after: iso(Date.now() + 90 * MINUTE),
      })
    ).status,
  ).toBe(409);
  for (let i = 0; i < 2; i++)
    expect(
      await (
        await request(`${handover}/${open.operation}`, f.admin, "DELETE")
      ).json(),
    ).toMatchObject({ status: "cancelled" });
});
