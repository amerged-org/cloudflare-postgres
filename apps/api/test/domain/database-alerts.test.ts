// SPDX-License-Identifier: Apache-2.0
import { env } from "cloudflare:workers";
import {
  DatabaseWithOperation,
  INFRA_ALERT_ACTIONS,
  InfraAlert,
  NODE_DATABASE_STALE_MS,
  newNodeId,
  type InfraAlertKind,
} from "@pgcf/contracts";
import { afterEach, expect, it, vi } from "vitest";
import {
  deliverAlertRows,
  infrastructureAlertStatus,
  runInfrastructureHealthAlerts,
} from "../../src/domain/infrastructure-alerts.ts";
import { evaluateAlerts } from "../../src/cron-watchdog.ts";
import {
  cleanupFixtures,
  fixture,
  nodeRequest,
  report,
  request,
  verdicts,
} from "./fixtures.ts";

afterEach(async () => {
  vi.restoreAllMocks();
  await env.DB.prepare(
    "UPDATE infrastructure_backup_config SET notification_recipient=NULL,notification_sender=NULL WHERE singleton=1",
  ).run();
  await cleanupFixtures();
});

type Fixture = Awaited<ReturnType<typeof fixture>>;
const ago = (now: number, ms: number) => new Date(now - ms).toISOString();
const HOUR = 3_600_000;

async function database(
  f: Fixture,
  name: string,
  columns: Record<string, string | number | null> = {},
) {
  const created = DatabaseWithOperation.parse(
    await (await f.create(name)).json(),
  );
  const id = created.database.id,
    keys = Object.keys(columns);
  // The create's own lifecycle event is "now"; these databases claim an older history.
  await env.DB.prepare("DELETE FROM lifecycle_events WHERE database_id=?")
    .bind(id)
    .run();
  if (keys.length)
    await env.DB.prepare(
      `UPDATE databases SET ${keys.map((key) => `${key}=?`).join(",")} WHERE id=?`,
    )
      .bind(...Object.values(columns), id)
      .run();
  return id;
}
const awake = (now: number, extra: Record<string, string | number | null>) => ({
  observed_state: "ready",
  observed_power: "awake",
  created_at: ago(now, 100 * HOUR),
  ...extra,
});
/** Record warnings and recoveries separately; the existing assertions count warning episodes. */
function receiver() {
  const events: { event: InfraAlert; key: string | null }[] = [];
  const recoveries: typeof events = [];
  const fetcher: typeof fetch = async (_url, init) => {
    const event = InfraAlert.parse(JSON.parse(init!.body as string));
    (event.state === "resolved" ? recoveries : events).push({
      event,
      key: new Headers(init!.headers).get("Idempotency-Key"),
    });
    return new Response(null, { status: 204 });
  };
  return {
    events,
    recoveries,
    fetcher,
    env: {
      ...env,
      INFRASTRUCTURE_ALERT_WEBHOOK_URL: "https://receiver.invalid/events",
      INFRASTRUCTURE_ALERT_WEBHOOK_TOKEN: "test-alert-receiver-token",
    },
  };
}
const status = async (f: Fixture, kind: InfraAlertKind) =>
  (await infrastructureAlertStatus(env.DB, f.region)).find(
    (value) => value.kind === kind,
  );

it("alarms a failing WAL archive once, with the databases and the runbook action, by email", async () => {
  const f = await fixture(),
    now = Date.now(),
    failing = await database(
      f,
      "archive-a",
      awake(now, {
        archiving_health: "failing",
        archiving_health_since: ago(now, 20 * 60_000),
      }),
    );
  await database(f, "archive-ok", awake(now, { archiving_health: "ok" }));
  await database(
    f,
    "archive-unknown",
    awake(now, { archiving_health: "unknown" }),
  );
  await env.DB.prepare(
    "UPDATE infrastructure_backup_config SET notification_recipient=?,notification_sender=? WHERE singleton=1",
  )
    .bind("operator@example.com", "alerts@example.com")
    .run();
  const sent: {
    body: Record<string, unknown>;
    key: string | null;
    agent: string | null;
  }[] = [];
  const mail: typeof fetch = async (_url, init) => {
    const headers = new Headers(init!.headers);
    sent.push({
      body: JSON.parse(init!.body as string),
      key: headers.get("Idempotency-Key"),
      agent: headers.get("User-Agent"),
    });
    return new Response(null, { status: 202 });
  };
  const binding = { ...env, RESEND_API_KEY: "test-private-resend-key" };
  await runInfrastructureHealthAlerts(binding, now, mail);
  await runInfrastructureHealthAlerts(binding, now + 61_000, mail);
  expect(sent).toHaveLength(1);
  const episode = await status(f, "database_archive_failing");
  expect(episode).toMatchObject({ active: true });
  expect(sent[0]!.key).toBe(
    `${episode!.event_id}:${episode!.occurred_at}:${episode!.deliveries.find((delivery) => delivery.channel === "email")!.destination_id}`,
  );
  // The mail API asks for a user agent; a Worker's outbound request does not always carry one.
  expect(sent[0]!.agent).toBe("pgcf-infrastructure-alerts");
  expect(sent[0]!.body.subject).toBe(
    `PGCF infrastructure: database_archive_failing (${f.region})`,
  );
  const event = InfraAlert.parse(JSON.parse(String(sent[0]!.body.text)));
  expect(event).toMatchObject({
    kind: "database_archive_failing",
    region_id: f.region,
    database_ids: [failing],
    action: INFRA_ALERT_ACTIONS.database_archive_failing,
  });
});

it("never alarms an unknown archive, keeps an episode through an unknown reading and clears it once ok", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    id = await database(
      f,
      "archive",
      awake(now, { archiving_health: "unknown" }),
    ),
    set = (health: string) =>
      env.DB.prepare("UPDATE databases SET archiving_health=? WHERE id=?")
        .bind(health, id)
        .run();
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(await status(f, "database_archive_failing")).toBeUndefined();
  await set("failing");
  await runInfrastructureHealthAlerts(hook.env, now + 1000, hook.fetcher);
  const first = await status(f, "database_archive_failing");
  expect(first).toMatchObject({ active: true });
  // A controller restart reports the archive unknown for a while: neither a clear nor a new event.
  await set("unknown");
  await runInfrastructureHealthAlerts(hook.env, now + 2000, hook.fetcher);
  expect(await status(f, "database_archive_failing")).toMatchObject({
    active: true,
    event_id: first!.event_id,
  });
  await set("ok");
  await runInfrastructureHealthAlerts(hook.env, now + 3000, hook.fetcher);
  expect(await status(f, "database_archive_failing")).toMatchObject({
    active: false,
  });
  await set("failing");
  await runInfrastructureHealthAlerts(hook.env, now + 4000, hook.fetcher);
  const second = await status(f, "database_archive_failing");
  // The same error is the same id however often it comes back; the episode is told apart by when
  // it started, and the cleared row is delivered again for it.
  expect(second).toMatchObject({
    active: true,
    event_id: first!.event_id,
    delivered_at: new Date(now + 4000).toISOString(),
  });
  expect(second!.occurred_at).not.toBe(first!.occurred_at);
  expect(hook.recoveries).toHaveLength(1);
  expect(hook.recoveries[0]!.event).toMatchObject({
    state: "resolved",
    episode_started_at: first!.occurred_at,
  });
  expect(hook.events.map((value) => value.event.kind)).toEqual([
    "database_archive_failing",
    "database_archive_failing",
  ]);
  expect(hook.events.map((value) => value.event.event_id)).toEqual([
    first!.event_id,
    first!.event_id,
  ]);
  expect(hook.events.map((value) => value.event.occurred_at)).toEqual([
    first!.occurred_at,
    second!.occurred_at,
  ]);
  // Each episode has its own Idempotency-Key, which a mail provider that refuses a changed body
  // under one key needs; a retry of an episode keeps it.
  expect(hook.events.map((value) => value.key)).toEqual([
    `${first!.event_id}:${first!.occurred_at}`,
    `${second!.event_id}:${second!.occurred_at}`,
  ]);
  // The open episode is not delivered again.
  await runInfrastructureHealthAlerts(hook.env, now + 70_000, hook.fetcher);
  expect(hook.events).toHaveLength(2);
});

it("alarms a node whose oldest waiting WAL is over 15 minutes old although no upload fails", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    report = async (
      at: number,
      ready: number | null,
      oldest: number | null,
    ) => {
      await env.DB.prepare(
        "UPDATE nodes SET last_observed_at=?,last_sample_json=? WHERE id=?",
      )
        .bind(
          new Date(at).toISOString(),
          JSON.stringify({
            archive: { ready_files: ready, oldest_ready_seconds: oldest },
          }),
          f.node,
        )
        .run();
      await runInfrastructureHealthAlerts(hook.env, at, hook.fetcher);
      return status(f, "database_archive_failing");
    };
  expect(await report(now, 40, 900)).toBeUndefined();
  expect(await report(now + 1000, 400, 1800)).toMatchObject({ active: true });
  expect(hook.events[0]!.event).toMatchObject({ node_ids: [f.node] });
  // An unknown backlog keeps the episode; a drained one ends it.
  expect(await report(now + 2000, null, null)).toMatchObject({ active: true });
  expect(await report(now + 3000, 0, null)).toMatchObject({ active: false });
  expect(hook.events).toHaveLength(1);
});

it("does not alarm a database that cannot archive and announces each database that newly fails", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver();
  await database(
    f,
    "hibernated",
    awake(now, { observed_power: "hibernated", archiving_health: "failing" }),
  );
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(await status(f, "database_archive_failing")).toBeUndefined();
  const a = await database(
      f,
      "a",
      awake(now, {
        archiving_health: "failing",
        archiving_health_since: ago(now, 3 * HOUR),
      }),
    ),
    b = await database(f, "b", awake(now, { archiving_health: "ok" })),
    set = (id: string, health: string) =>
      env.DB.prepare("UPDATE databases SET archiving_health=? WHERE id=?")
        .bind(health, id)
        .run();
  await runInfrastructureHealthAlerts(hook.env, now + 1000, hook.fetcher);
  expect(hook.events).toHaveLength(1);
  expect(hook.events[0]!.event.database_ids).toEqual([a]);
  // A second database failing while the first still fails is announced, listing both.
  await set(b, "failing");
  await runInfrastructureHealthAlerts(hook.env, now + 2000, hook.fetcher);
  expect(hook.events).toHaveLength(2);
  expect(new Set(hook.events[1]!.event.database_ids)).toEqual(new Set([a, b]));
  expect(hook.events[1]!.event.event_id).not.toBe(
    hook.events[0]!.event.event_id,
  );
  // Neither a listed database recovering nor failing again adds a message.
  await set(a, "ok");
  await runInfrastructureHealthAlerts(hook.env, now + 3000, hook.fetcher);
  await set(a, "failing");
  await runInfrastructureHealthAlerts(hook.env, now + 4000, hook.fetcher);
  expect(hook.events).toHaveLength(2);
});

it("does not announce a node marked lost that holds no database", async () => {
  // Live, retired nodes kept a regional_node_stale episode open for days and the webhook kept
  // announcing a region whose only running node was healthy.
  const f = await fixture(),
    now = Date.now(),
    hook = receiver();
  await env.DB.prepare(
    "UPDATE nodes SET last_observed_at=?,lost_at=? WHERE id=?",
  )
    .bind(ago(now, 2 * HOUR), ago(now, HOUR), f.node)
    .run();
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(hook.events).toHaveLength(0);
  expect(await status(f, "regional_node_stale")).toBeUndefined();
});

it("announces a node marked lost while a database is placed on it and stops once it is deleted", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    id = await database(f, "on-lost-node");
  await env.DB.prepare(
    "UPDATE nodes SET last_observed_at=?,lost_at=? WHERE id=?",
  )
    .bind(ago(now, 2 * HOUR), ago(now, HOUR), f.node)
    .run();
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(hook.events).toHaveLength(1);
  expect(hook.events[0]!.event.node_ids).toEqual([f.node]);
  await env.DB.prepare(
    "UPDATE databases SET desired_state='deleted',deleted_at=? WHERE id=?",
  )
    .bind(new Date(now).toISOString(), id)
    .run();
  await runInfrastructureHealthAlerts(hook.env, now + 1000, hook.fetcher);
  expect((await status(f, "regional_node_stale"))?.active).toBe(false);
});

it("announces a node that goes stale after another was marked lost", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver();
  await database(f, "on-lost-node");
  await env.DB.prepare(
    "UPDATE nodes SET last_observed_at=?,lost_at=? WHERE id=?",
  )
    .bind(ago(now, 2 * HOUR), ago(now, HOUR), f.node)
    .run();
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(hook.events).toHaveLength(1);
  expect(hook.events[0]!.event.node_ids).toEqual([f.node]);
  const second = newNodeId(),
    at = new Date(now).toISOString();
  await env.DB.prepare(
    "INSERT INTO nodes(id,region_id,hostname,ready,allocatable_memory_mib,allocatable_cpu_millicores,storage_gib_total,platform_reserved_memory_mib,platform_reserved_cpu_millicores,last_observed_at,created_at,updated_at,node_uid) VALUES (?,?,?,1,4096,2000,30,128,100,?,?,?,?)",
  )
    .bind(
      second,
      f.region,
      `${f.nodeName}-second`,
      ago(now, 10 * 60_000),
      at,
      at,
      crypto.randomUUID(),
    )
    .run();
  // The lost node keeps the episode active, yet the node that went stale now is not hidden by it.
  await runInfrastructureHealthAlerts(hook.env, now + 1000, hook.fetcher);
  expect(hook.events).toHaveLength(2);
  expect(new Set(hook.events[1]!.event.node_ids)).toEqual(
    new Set([f.node, second]),
  );
});

it("alarms a base backup older than 36 h of awake time and excludes hibernated, unknown and skipped ones", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    sample = {
      backup_health: "ok",
      backup_observed_at: ago(now, 10_000),
    };
  const stale = await database(
    f,
    "stale",
    awake(now, { ...sample, backup_last_completed_at: ago(now, 40 * HOUR) }),
  );
  // Routine changes (a role's password, a resize) bump the generation and write a `ready` event
  // without making the database any more backed up.
  await env.DB.prepare(
    "INSERT INTO lifecycle_events(database_id,kind,node_id,size_class_id,generation,occurred_at) SELECT id,'ready',node_id,size_class_id,generation,? FROM databases WHERE id=?",
  )
    .bind(ago(now, HOUR), stale)
    .run();
  // Unchanged, so its node named it ten minutes ago and will again within the anti-entropy period.
  const quiet = await database(
    f,
    "quiet",
    awake(now, {
      backup_health: "ok",
      backup_observed_at: ago(now, 10 * 60_000),
      backup_last_completed_at: ago(now, 40 * HOUR),
    }),
  );
  // Slept through its 03:00 backup and woke an hour ago: the 36 h count starts at the wake.
  const woke = await database(
    f,
    "woke",
    awake(now, { ...sample, backup_last_completed_at: ago(now, 90 * HOUR) }),
  );
  await env.DB.prepare(
    "INSERT INTO lifecycle_events(database_id,kind,node_id,size_class_id,generation,occurred_at) SELECT id,'woke',node_id,size_class_id,generation,? FROM databases WHERE id=?",
  )
    .bind(ago(now, HOUR), woke)
    .run();
  // Both woke 1 h ago. One slept 50 h ago with its backup already overdue, so that backup failed;
  // the other slept 88 h ago, right after its backup, and has missed none.
  const lifecycle = async (
    id: string,
    kind: "woke" | "hibernated",
    hours: number,
  ) =>
    env.DB.prepare(
      "INSERT INTO lifecycle_events(database_id,kind,node_id,size_class_id,generation,occurred_at) SELECT id,?,node_id,size_class_id,generation,? FROM databases WHERE id=?",
    )
      .bind(kind, ago(now, hours * HOUR), id)
      .run();
  const [rewoken, rested] = [
    await database(
      f,
      "rewoken",
      awake(now, { ...sample, backup_last_completed_at: ago(now, 90 * HOUR) }),
    ),
    await database(
      f,
      "rested",
      awake(now, { ...sample, backup_last_completed_at: ago(now, 90 * HOUR) }),
    ),
  ];
  for (const [id, slept] of [
    [rewoken, 50],
    [rested, 88],
  ] as const) {
    await lifecycle(id, "woke", 89);
    await lifecycle(id, "hibernated", slept);
    await lifecycle(id, "woke", 1);
  }
  await database(
    f,
    "hibernated",
    awake(now, {
      ...sample,
      observed_power: "hibernated",
      backup_last_completed_at: ago(now, 90 * HOUR),
    }),
  );
  await database(
    f,
    "unknown",
    awake(now, {
      backup_health: "unknown",
      backup_observed_at: ago(now, 10_000),
      backup_last_completed_at: ago(now, 90 * HOUR),
    }),
  );
  await database(
    f,
    "old-sample",
    awake(now, {
      backup_health: "ok",
      backup_observed_at: ago(now, NODE_DATABASE_STALE_MS + 60_000),
      backup_last_completed_at: ago(now, 90 * HOUR),
    }),
  );
  await database(
    f,
    "fresh",
    awake(now, { ...sample, backup_last_completed_at: ago(now, 5 * HOUR) }),
  );
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(hook.events).toHaveLength(1);
  expect(hook.events[0]!.event).toMatchObject({
    kind: "database_base_backup_stale",
    database_ids: expect.arrayContaining([stale, quiet, rewoken]),
    action: INFRA_ALERT_ACTIONS.database_base_backup_stale,
  });
  expect(hook.events[0]!.event.database_ids).toHaveLength(3);
  // The next completed backup clears the episode.
  await env.DB.prepare(
    "UPDATE databases SET backup_last_completed_at=? WHERE id IN(?,?,?)",
  )
    .bind(ago(now, 1000), stale, quiet, rewoken)
    .run();
  await runInfrastructureHealthAlerts(hook.env, now + 1000, hook.fetcher);
  expect(await status(f, "database_base_backup_stale")).toMatchObject({
    active: false,
  });
});

const setBackup = (id: string, columns: Record<string, string | null>) =>
  env.DB.prepare(
    `UPDATE databases SET ${Object.keys(columns)
      .map((key) => `${key}=?`)
      .join(",")} WHERE id=?`,
  )
    .bind(...Object.values(columns), id)
    .run();
const lifecycle = (id: string, kind: string, at: string) =>
  env.DB.prepare(
    "INSERT INTO lifecycle_events(database_id,kind,node_id,size_class_id,generation,occurred_at) SELECT id,?,node_id,size_class_id,generation,? FROM databases WHERE id=?",
  )
    .bind(kind, at, id)
    .run();
/** An awake database whose last base backup is `hours` old and that has been awake since. */
const overdue = (f: Fixture, name: string, now: number, hours: number) =>
  database(
    f,
    name,
    awake(now, {
      backup_health: "ok",
      backup_observed_at: ago(now, 10_000),
      backup_last_completed_at: ago(now, hours * HOUR),
    }),
  );
/** The columns a sleep leaves behind, idle or asked for. */
const asleep = (id: string, reason: "idle" | "manual" = "idle") =>
  setBackup(id, {
    desired_state: "suspended",
    suspension_reason: reason,
    observed_state: "provisioning",
    observed_power: "hibernated",
  });

it("keeps a stale base backup alarmed through the node's sleeps and wakes until a new one completes", async () => {
  // Live (EU1, 2026-12-23): one database without a base backup since 2026-12-01 woke and slept
  // many times a day. Every sleep sent a recovery and every wake the alarm again.
  const f = await fixture(),
    hook = receiver(),
    old = {
      backup: {
        backup_id: "20261201T073900",
        timeline: 1,
        completed_at: ago(Date.now(), 23 * 24 * HOUR),
      },
    },
    evaluate = async () => {
      await runInfrastructureHealthAlerts(hook.env, Date.now(), hook.fetcher);
      return status(f, "database_base_backup_stale");
    },
    id = await database(f, "sleeper", {
      created_at: ago(Date.now(), 40 * 24 * HOUR),
    });
  expect(await verdicts(await report(f, id, 1, "ready", old))).toEqual([
    "accept",
  ]);
  const first = await evaluate();
  expect(first).toMatchObject({ active: true });
  expect(hook.events.map((value) => value.event.database_ids)).toEqual([[id]]);
  let generation = 1;
  for (let round = 0; round < 2; round++) {
    // The base backup fails, the idle sleep goes on without it.
    expect(
      await verdicts(await report(f, id, generation, "asleep", old)),
    ).toEqual(["accept"]);
    expect(await evaluate()).toEqual(first);
    const resumed = await request(
      `/v1/databases/${id}/resume`,
      f.integrator,
      "POST",
    );
    expect(resumed.status).toBe(202);
    expect(await evaluate()).toEqual(first);
    generation += 2;
    expect(
      await verdicts(await report(f, id, generation, "ready", old)),
    ).toEqual(["accept"]);
    expect(await evaluate()).toEqual(first);
  }
  expect(hook.events).toHaveLength(1);
  expect(hook.recoveries).toHaveLength(0);
  // The idle sleep takes the backup that is due and reports it with the sleep.
  expect(
    await verdicts(
      await report(f, id, generation, "asleep", {
        backup: {
          backup_id: "20261224T060100",
          timeline: 1,
          completed_at: new Date().toISOString(),
        },
      }),
    ),
  ).toEqual(["accept"]);
  expect(await evaluate()).toMatchObject({ active: false });
  await evaluate();
  expect(hook.events).toHaveLength(1);
  expect(hook.recoveries).toHaveLength(1);
  expect(hook.recoveries[0]!.event).toMatchObject({
    event_id: first!.event_id,
    episode_started_at: first!.occurred_at,
  });
});

it("carries an overdue sleeper into the event of the next overdue database and recovers only after both", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    evaluate = async (at: number) => {
      await runInfrastructureHealthAlerts(hook.env, at, hook.fetcher);
      return status(f, "database_base_backup_stale");
    },
    a = await overdue(f, "a", now, 90);
  await evaluate(now);
  await asleep(a);
  // Neither a report that names no backup, nor an older one, nor the node's silence is a backup.
  await setBackup(a, { backup_last_completed_at: null });
  expect(await evaluate(now + 1000)).toMatchObject({ active: true });
  await setBackup(a, {
    backup_last_completed_at: ago(now, 200 * HOUR),
    backup_health: "unknown",
    backup_observed_at: ago(now, 5 * HOUR),
  });
  expect(await evaluate(now + 2000)).toMatchObject({ active: true });
  expect(hook.events).toHaveLength(1);
  const b = await overdue(f, "b", now, 40);
  await evaluate(now + 3000);
  expect(hook.events).toHaveLength(2);
  expect(new Set(hook.events[1]!.event.database_ids)).toEqual(new Set([a, b]));
  await setBackup(b, { backup_last_completed_at: ago(now, 1000) });
  expect(await evaluate(now + 4000)).toMatchObject({ active: true });
  expect(hook.recoveries).toHaveLength(0);
  // The backup is a fact: it ends the episode although the node has not named the database since.
  await setBackup(a, { backup_last_completed_at: ago(now, 500) });
  expect(await evaluate(now + 5000)).toMatchObject({ active: false });
  expect(hook.events).toHaveLength(2);
  expect(hook.recoveries).toHaveLength(1);
});

it("keeps a suspended database with a stale base backup alarmed until it is deleted", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    evaluate = async (at: number) => {
      await runInfrastructureHealthAlerts(hook.env, at, hook.fetcher);
      return status(f, "database_base_backup_stale");
    },
    id = await overdue(f, "paused", now, 90);
  await evaluate(now);
  await asleep(id, "manual");
  await lifecycle(id, "suspended", ago(now, -1000));
  expect(await evaluate(now + 2000)).toMatchObject({ active: true });
  // Resumed, its count would start at the wake for a new alarm; the open one has no new backup.
  await lifecycle(id, "woke", ago(now, -3000));
  await setBackup(id, {
    desired_state: "running",
    suspension_reason: null,
    observed_state: "ready",
    observed_power: "awake",
    backup_observed_at: ago(now, -3000),
  });
  expect(await evaluate(now + 4000)).toMatchObject({ active: true });
  await setBackup(id, {
    desired_state: "deleted",
    deleted_at: ago(now, -5000),
  });
  expect(await evaluate(now + 6000)).toMatchObject({ active: false });
  expect(hook.events).toHaveLength(1);
  expect(hook.recoveries).toHaveLength(1);
});

it("announces a listed database that misses its backup again after a new one while another holds the episode", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    // At the later times the node is stale too, which is an event of its own.
    alarms = () =>
      hook.events
        .map((value) => value.event)
        .filter((event) => event.kind === "database_base_backup_stale"),
    evaluate = async (at: number) => {
      await runInfrastructureHealthAlerts(hook.env, at, hook.fetcher);
      return status(f, "database_base_backup_stale");
    },
    a = await overdue(f, "a", now, 90),
    b = await overdue(f, "b", now, 80);
  await evaluate(now);
  await asleep(b);
  await setBackup(a, { backup_last_completed_at: ago(now, 1000) });
  const later = now + 40 * HOUR;
  await setBackup(a, { backup_observed_at: ago(later, 10_000) });
  await evaluate(later);
  await evaluate(later + 1000);
  expect(alarms().map((event) => event.occurred_at)).toEqual([
    new Date(now).toISOString(),
    new Date(later).toISOString(),
  ]);
  expect(new Set(alarms()[1]!.database_ids)).toEqual(new Set([a, b]));
  // Asleep, it is held by the new episode after the other one has its backup.
  await asleep(a);
  await setBackup(b, { backup_last_completed_at: ago(later, 0) });
  expect(await evaluate(later + 2000)).toMatchObject({ active: true });
  expect(hook.recoveries).toHaveLength(0);
});

it("opens an episode again whose sleeping database recovered without a new base backup", async () => {
  // What the evaluation before this rule left behind: cleared at the sleep, no backup since.
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    // At the later times the node is stale too, which is an event of its own.
    alarms = () =>
      hook.events
        .map((value) => value.event)
        .filter((event) => event.kind === "database_base_backup_stale"),
    evaluate = async (at: number) => {
      await runInfrastructureHealthAlerts(hook.env, at, hook.fetcher);
      return status(f, "database_base_backup_stale");
    },
    id = await overdue(f, "hidden", now, 90);
  await evaluate(now);
  await asleep(id);
  await env.DB.prepare(
    "UPDATE infrastructure_alerts SET active=0,resolved_at=? WHERE region_id=? AND kind='database_base_backup_stale'",
  )
    .bind(ago(now, -1000), f.region)
    .run();
  expect(await evaluate(now + 2000)).toMatchObject({
    active: true,
    occurred_at: new Date(now + 2000).toISOString(),
  });
  await evaluate(now + 3000);
  expect(alarms()).toHaveLength(2);
  // Cleared by a backup, it stays cleared however long the database sleeps.
  await setBackup(id, { backup_last_completed_at: ago(now, -3500) });
  expect(await evaluate(now + 4000)).toMatchObject({ active: false });
  expect(await evaluate(now + 400 * HOUR)).toMatchObject({ active: false });
  expect(alarms()).toHaveLength(2);
});

it("does not alarm a database at its wake because its generation changed while it slept", async () => {
  // Live (US1, 2026-12-24): a resize of a sleeping database writes another `hibernated` event. It
  // was read as a sleep that missed its backup, and a healthy database was alarmed as it woke.
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    id = await overdue(f, "resized-asleep", now, 72);
  await lifecycle(id, "woke", ago(now, 72.1 * HOUR));
  await lifecycle(id, "hibernated", ago(now, 72 * HOUR));
  await lifecycle(id, "hibernated", ago(now, 23 * HOUR));
  await lifecycle(id, "woke", ago(now, 60_000));
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(await status(f, "database_base_backup_stale")).toBeUndefined();
  // Awake for 36 h without a backup, it is.
  const later = now + 36 * HOUR;
  await setBackup(id, { backup_observed_at: ago(later, 10_000) });
  await runInfrastructureHealthAlerts(hook.env, later, hook.fetcher);
  expect(await status(f, "database_base_backup_stale")).toMatchObject({
    active: true,
  });
});

it("still judges nodes when the database reads fail and keeps the unread kinds as they were", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver();
  await env.DB.prepare("UPDATE nodes SET last_observed_at=? WHERE id=?")
    .bind(ago(now, 10 * 60_000), f.node)
    .run();
  await database(
    f,
    "archive",
    awake(now, {
      archiving_health: "failing",
      archiving_health_since: ago(now, HOUR),
    }),
  );
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(await status(f, "regional_node_stale")).toMatchObject({
    active: true,
  });
  expect(await status(f, "database_archive_failing")).toMatchObject({
    active: true,
  });
  await env.DB.prepare("UPDATE nodes SET last_observed_at=? WHERE id=?")
    .bind(ago(now, 1000), f.node)
    .run();
  const logged = vi.spyOn(console, "error").mockImplementation(() => {});
  const broken = new Proxy(env.DB, {
    get(target, key) {
      if (key === "prepare")
        return (sql: string) => {
          if (sql.startsWith("WITH p AS (SELECT ? region"))
            throw new Error("injected_read_failure");
          return target.prepare(sql);
        };
      const value: unknown = Reflect.get(target, key, target);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
  await expect(
    runInfrastructureHealthAlerts(
      { ...hook.env, DB: broken },
      now + 1000,
      hook.fetcher,
    ),
  ).rejects.toThrow("injected_read_failure");
  // The node kind was judged and cleared; the unread database kind is unknown, so it stays.
  expect(await status(f, "regional_node_stale")).toMatchObject({
    active: false,
  });
  expect(await status(f, "database_archive_failing")).toMatchObject({
    active: true,
  });
  expect(logged).toHaveBeenCalled();
});

it("keeps a failing read of the pool-closed kind from holding back the database kinds", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver();
  await database(
    f,
    "archive",
    awake(now, {
      archiving_health: "failing",
      archiving_health_since: ago(now, HOUR),
    }),
  );
  const logged = vi.spyOn(console, "error").mockImplementation(() => {});
  // The read of the smallest class on offer is the pool-closed kind's own; only it fails.
  const broken = new Proxy(env.DB, {
    get(target, key) {
      if (key === "prepare")
        return (sql: string) => {
          if (sql.startsWith("SELECT * FROM size_classes WHERE enabled=1"))
            throw new Error("injected_class_read_failure");
          return target.prepare(sql);
        };
      const value: unknown = Reflect.get(target, key, target);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
  await expect(
    runInfrastructureHealthAlerts(
      { ...hook.env, DB: broken },
      now,
      hook.fetcher,
    ),
  ).rejects.toThrow("injected_class_read_failure");
  // The database kind was judged and raised; the pool-closed kind is unknown and starts nothing.
  expect(await status(f, "database_archive_failing")).toMatchObject({
    active: true,
  });
  expect(await status(f, "regional_node_pool_closed")).toBeUndefined();
  expect(logged).toHaveBeenCalled();
});

it("still judges every region's nodes and databases when the backup health read fails", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver();
  await env.DB.prepare("UPDATE nodes SET last_observed_at=? WHERE id=?")
    .bind(ago(now, 10 * 60_000), f.node)
    .run();
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(await status(f, "regional_node_stale")).toMatchObject({
    active: true,
  });
  await env.DB.prepare("UPDATE nodes SET last_observed_at=? WHERE id=?")
    .bind(ago(now, 1000), f.node)
    .run();
  vi.spyOn(console, "error").mockImplementation(() => {});
  // The backup health read is the first one of the run; only it fails.
  let first = true;
  const broken = new Proxy(env.DB, {
    get(target, key) {
      if (key === "prepare")
        return (sql: string) => {
          if (
            first &&
            sql ===
              "SELECT * FROM infrastructure_backup_config WHERE singleton=1"
          ) {
            first = false;
            throw new Error("injected_backup_health_failure");
          }
          return target.prepare(sql);
        };
      const value: unknown = Reflect.get(target, key, target);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
  await expect(
    runInfrastructureHealthAlerts(
      { ...hook.env, DB: broken },
      now + 1000,
      hook.fetcher,
    ),
  ).rejects.toThrow("injected_backup_health_failure");
  expect(await status(f, "regional_node_stale")).toMatchObject({
    active: false,
  });
});

it("logs a refused delivery with its status and nothing of the destination", async () => {
  const f = await fixture(),
    now = Date.now(),
    logged = vi.spyOn(console, "error").mockImplementation(() => {});
  await database(
    f,
    "archive",
    awake(now, {
      archiving_health: "failing",
      archiving_health_since: ago(now, HOUR),
    }),
  );
  const refused: typeof fetch = async () => new Response(null, { status: 403 });
  await runInfrastructureHealthAlerts(
    {
      ...env,
      INFRASTRUCTURE_ALERT_WEBHOOK_URL: "https://receiver.invalid/events",
      INFRASTRUCTURE_ALERT_WEBHOOK_TOKEN: "test-alert-receiver-token",
    },
    now,
    refused,
  );
  const lines = logged.mock.calls
    .map(([line]) => String(line))
    .filter((line) => line.includes("infrastructure_alert_delivery_failed"));
  expect(lines).toHaveLength(1);
  expect(JSON.parse(lines[0]!)).toMatchObject({
    event: "infrastructure_alert_delivery_failed",
    region_id: f.region,
    kind: "database_archive_failing",
    status: 403,
  });
  expect(lines[0]).not.toContain("test-alert-receiver-token");
  expect(await status(f, "database_archive_failing")).toMatchObject({
    active: true,
    delivered_at: null,
  });
});

it("warns of a volume that crosses 80 % between two quarter-hour marks, from the node's newest volume report", async () => {
  const f = await fixture(),
    hook = receiver(),
    id = await database(f, "filling", awake(Date.now(), {}));
  // Minutes 7 and 8 of a quarter hour that is over. The alert reads the newest report of the node
  // (`node_volumes`), not the stored storage samples, so it never waited for a quarter-hour mark.
  const start = Math.floor(Date.now() / 900_000) * 900_000 - 900_000,
    report = (minute: number, percent: number) => {
      const total = 5 * 1024 ** 3;
      return nodeRequest(f, "/node/v1/volumes", {
        method: "POST",
        body: {
          observed_at: new Date(start + minute * 60_000 + 1000).toISOString(),
          volumes: [
            {
              database: id,
              storage_generation: 1,
              mounted: true,
              size_bytes: total,
              pool_used_bytes: 0,
              filesystem: {
                total_bytes: total,
                used_bytes: Math.floor((total * percent) / 100),
                inodes_total: 327_680,
                inodes_used: 1500,
              },
            },
          ],
        },
      });
    },
    warnings = () =>
      hook.events.filter(
        (value) => value.event.kind === "database_volume_warning",
      );
  expect((await report(7, 50)).status).toBe(200);
  await runInfrastructureHealthAlerts(
    hook.env,
    start + 7 * 60_000 + 20_000,
    hook.fetcher,
  );
  expect(warnings()).toHaveLength(0);
  expect((await report(8, 85)).status).toBe(200);
  await runInfrastructureHealthAlerts(
    hook.env,
    start + 8 * 60_000 + 20_000,
    hook.fetcher,
  );
  expect(warnings()).toHaveLength(1);
  expect(warnings()[0]!.event).toMatchObject({
    region_id: f.region,
    database_ids: [id],
    action: INFRA_ALERT_ACTIONS.database_volume_warning,
  });
});

it("raises database_volume_critical at the first evaluation after a volume report crosses 90 %, for bytes and for inodes, and logs the episode it opened", async () => {
  const f = await fixture(),
    hook = receiver(),
    bytes = await database(f, "full-bytes", awake(Date.now(), {})),
    inodes = await database(f, "full-inodes", awake(Date.now(), {})),
    total = 5 * 1024 ** 3,
    logged = vi.spyOn(console, "log").mockImplementation(() => {});
  const reported = Date.now() - 30_000,
    volume = (database: string, usedBytes: number, usedInodes: number) => ({
      database,
      storage_generation: 1,
      mounted: true,
      size_bytes: total,
      pool_used_bytes: 0,
      filesystem: {
        total_bytes: total,
        used_bytes: usedBytes,
        inodes_total: 327_680,
        inodes_used: usedInodes,
      },
    });
  // One report of the node: the first volume is 91 % full in bytes, the second in inodes.
  expect(
    (
      await nodeRequest(f, "/node/v1/volumes", {
        method: "POST",
        body: {
          observed_at: new Date(reported).toISOString(),
          volumes: [
            volume(bytes, Math.floor(total * 0.91), 1500),
            volume(inodes, Math.floor(total * 0.1), 298_000),
          ],
        },
      })
    ).status,
  ).toBe(200);
  const evaluatedAt = Date.now();
  expect(
    (await evaluateAlerts(hook.env, evaluatedAt, hook.fetcher)).failed,
  ).toEqual([]);
  const episode = await status(f, "database_volume_critical"),
    stored = await env.DB.prepare(
      "SELECT MIN(observed_at) observed_at FROM node_volumes WHERE node_id=?",
    )
      .bind(f.node)
      .first<{ observed_at: string }>();
  expect(episode).toMatchObject({ active: true });
  // From the report's time in D1 to the start of the episode: one evaluation, not a quarter hour.
  expect(
    Date.parse(episode!.occurred_at!) - Date.parse(stored!.observed_at),
  ).toBeLessThanOrEqual(120_000);
  expect(await status(f, "database_volume_warning")).toBeUndefined();
  expect(
    hook.events
      .filter((value) => value.event.kind === "database_volume_critical")
      .map((value) => [...(value.event.database_ids ?? [])].sort()),
  ).toEqual([[bytes, inodes].sort()]);
  // The evaluation says which episode it opened, so that a delay can be attributed to its run.
  const opened = logged.mock.calls
    .map(([line]) => JSON.parse(String(line)) as Record<string, unknown>)
    .filter((line) => line.event === "alert_episode_opened");
  expect(opened).toEqual([
    {
      event: "alert_episode_opened",
      region_id: f.region,
      kind: "database_volume_critical",
      event_id: episode!.event_id,
      occurred_at: episode!.occurred_at,
    },
  ]);
});

it("leaves out a volume that a restore fills with replayed WAL, and names it once the restore has settled", async () => {
  const f = await fixture(),
    hook = receiver(),
    id = await database(f, "restored", awake(Date.now(), {})),
    total = 500 * 1024 ** 2,
    now = Date.now(),
    report = async () =>
      expect(
        (
          await nodeRequest(f, "/node/v1/volumes", {
            method: "POST",
            body: {
              observed_at: new Date(now - 30_000).toISOString(),
              volumes: [
                {
                  database: id,
                  storage_generation: 1,
                  mounted: true,
                  size_bytes: total,
                  pool_used_bytes: 0,
                  filesystem: {
                    total_bytes: total,
                    used_bytes: Math.floor(total * 0.95),
                    inodes_total: 32_768,
                    inodes_used: 1500,
                  },
                },
              ],
            },
          })
        ).status,
      ).toBe(200);
  await env.DB.prepare(
    "UPDATE operations SET kind='database.restore',status='running',completed_at=NULL WHERE database_id=?",
  )
    .bind(id)
    .run();
  await report();
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(hook.events).toEqual([]);
  // Nine minutes after it succeeded the volume has not settled yet.
  await env.DB.prepare(
    "UPDATE operations SET status='succeeded',completed_at=? WHERE database_id=?",
  )
    .bind(new Date(now - 540_000).toISOString(), id)
    .run();
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  expect(hook.events).toEqual([]);
  // What is still full after ten minutes is data.
  await runInfrastructureHealthAlerts(hook.env, now + 61_000, hook.fetcher);
  expect(hook.events.map((value) => value.event)).toMatchObject([
    { kind: "database_volume_critical", database_ids: [id] },
  ]);
});

/** The stored row of a kind, as the delivery reads it. */
const rowOf = async (f: Fixture, kind: InfraAlertKind) =>
  (await env.DB.prepare(
    "SELECT * FROM infrastructure_alerts WHERE region_id=? AND kind=?",
  )
    .bind(f.region, kind)
    .first<{
      kind: InfraAlertKind;
      active: number;
      event_id: string;
      payload: string;
      delivered_at: string | null;
      last_attempt_at: string | null;
    }>())!;

it("does not send what it read of an episode that has come back under the same id since", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    id = await database(
      f,
      "archive",
      awake(now, {
        archiving_health: "failing",
        archiving_health_since: ago(now, HOUR),
      }),
    ),
    set = (health: string) =>
      env.DB.prepare("UPDATE databases SET archiving_health=? WHERE id=?")
        .bind(health, id)
        .run();
  // Without a destination the episode is armed and stays pending.
  await runInfrastructureHealthAlerts(env, now);
  const stale = await rowOf(f, "database_archive_failing");
  await set("ok");
  await runInfrastructureHealthAlerts(env, now + 1000);
  await set("failing");
  await runInfrastructureHealthAlerts(env, now + 2000);
  const current = await rowOf(f, "database_archive_failing");
  expect(current.event_id).toBe(stale.event_id);
  expect(current.payload).not.toBe(stale.payload);
  // A delivery that still holds the first episode neither sends it nor takes its place.
  expect(
    await deliverAlertRows(
      hook.env,
      f.region,
      [stale],
      now + 3000,
      hook.fetcher,
    ),
  ).toEqual({ delivered: 0, pending: 1 });
  expect(hook.events).toHaveLength(0);
  expect(await rowOf(f, "database_archive_failing")).toEqual(current);
  expect(
    await deliverAlertRows(
      hook.env,
      f.region,
      [current],
      now + 3000,
      hook.fetcher,
    ),
  ).toEqual({ delivered: 1, pending: 0 });
  expect(hook.events.map((value) => value.event.occurred_at)).toEqual([
    InfraAlert.parse(JSON.parse(current.payload)).occurred_at,
  ]);
});

it("does not clear an episode that came back under the same id while its clearing was decided", async () => {
  const f = await fixture(),
    now = Date.now(),
    hook = receiver(),
    id = await database(
      f,
      "archive",
      awake(now, {
        archiving_health: "failing",
        archiving_health_since: ago(now, HOUR),
      }),
    );
  await runInfrastructureHealthAlerts(hook.env, now, hook.fetcher);
  const first = await rowOf(f, "database_archive_failing");
  await env.DB.prepare("UPDATE databases SET archiving_health='ok' WHERE id=?")
    .bind(id)
    .run();
  // Another evaluation re-opens the episode between this one's read and its clearing write.
  const reopened = InfraAlert.parse({
    ...JSON.parse(first.payload),
    occurred_at: new Date(now + 500).toISOString(),
  });
  const racing = new Proxy(env.DB, {
    get(target, key) {
      if (key === "prepare")
        return (sql: string) => {
          if (
            sql.startsWith(
              "UPDATE infrastructure_alerts SET active=0,resolved_at=? WHERE region_id=? AND kind=? AND event_id=?",
            )
          )
            void target
              .prepare(
                "UPDATE infrastructure_alerts SET payload=?,delivered_at=NULL,last_attempt_at=NULL WHERE region_id=? AND kind=?",
              )
              .bind(JSON.stringify(reopened), f.region, first.kind)
              .run();
          return target.prepare(sql);
        };
      const value: unknown = Reflect.get(target, key, target);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
  await runInfrastructureHealthAlerts(
    { ...hook.env, DB: racing },
    now + 1000,
    hook.fetcher,
  );
  expect(await rowOf(f, "database_archive_failing")).toMatchObject({
    active: 1,
    event_id: first.event_id,
    payload: JSON.stringify(reopened),
  });
});
