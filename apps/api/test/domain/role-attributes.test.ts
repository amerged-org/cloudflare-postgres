// SPDX-License-Identifier: Apache-2.0
import { env } from "cloudflare:workers";
import { DatabaseWithOperation, Role, listEnvelope } from "@pgcf/contracts";
import { afterEach, describe, expect, it } from "vitest";
import {
  cleanupFixtures,
  desiredPage,
  fixture,
  request,
  report,
  qualifyExtendedNative,
} from "./fixtures.ts";

afterEach(cleanupFixtures);

type Fixture = Awaited<ReturnType<typeof fixture>>;
const key = () => crypto.randomUUID();
const inOneHour = () => new Date(Date.now() + 3_600_000).toISOString();
async function database(f: Fixture): Promise<string> {
  const response = await f.create("roles");
  expect(response.status).toBe(202);
  return DatabaseWithOperation.parse(await response.json()).database.id;
}
/** `null` sends no Idempotency-Key. */
const createRole = (
  f: Fixture,
  id: string,
  body: unknown,
  idempotency: string | null = key(),
  as: string = f.integrator,
) =>
  request(
    `/v1/databases/${id}/roles`,
    as,
    "POST",
    body,
    idempotency ?? undefined,
  );
/** `null` sends no Idempotency-Key. */
const updateRole = (
  f: Fixture,
  id: string,
  name: string,
  limit: unknown,
  idempotency: string | null = key(),
  as: string = f.integrator,
) =>
  request(
    `/v1/databases/${id}/roles/${name}`,
    as,
    "PATCH",
    { connection_limit: limit },
    idempotency ?? undefined,
  );
const listRoles = async (f: Fixture, id: string) =>
  listEnvelope(Role).parse(
    await (await request(`/v1/databases/${id}/roles`, f.integrator)).json(),
  ).data;
async function desiredRoles(f: Fixture, id: string): Promise<unknown[]> {
  return (await desiredPage(f)).databases.find((db) => db.id === id)!.roles;
}

describe("role attributes", () => {
  it("persists restrictive membership options through replay, password reset, listing and desired state", async () => {
    const f = await fixture(),
      id = await database(f),
      idempotency = key();
    await qualifyExtendedNative(f);
    await createRole(f, id, { name: "reader" });
    const body = {
      name: "limited",
      member_of: ["reader"],
      membership_options: { inherit: true, set: false },
    };
    for (const response of [
      await createRole(f, id, body, idempotency),
      await createRole(f, id, body, idempotency),
    ]) {
      expect(response.status).toBe(201);
      expect(Role.parse(await response.json())).toMatchObject(body);
    }
    const reset = await request(
      `/v1/databases/${id}/roles/limited/reset-password`,
      f.integrator,
      "POST",
      undefined,
      key(),
    );
    expect(reset.status).toBe(200);
    expect(Role.parse(await reset.json())).toMatchObject({
      ...body,
      password_revision: 2,
    });
    expect(
      (await listRoles(f, id)).find((role) => role.name === "limited"),
    ).toMatchObject(body);
    expect(
      (await desiredRoles(f, id)).find(
        (role) => (role as { name: string }).name === "limited",
      ),
    ).toMatchObject(body);
    expect(
      (
        await createRole(
          f,
          id,
          { ...body, membership_options: { inherit: false, set: false } },
          idempotency,
        )
      ).status,
    ).toBe(409);
  });

  it("omits explicitly requested default membership flags from public and node responses", async () => {
    const f = await fixture(),
      id = await database(f);
    await createRole(f, id, { name: "reader" });
    const response = await createRole(f, id, {
      name: "plain_member",
      member_of: ["reader"],
      membership_options: { inherit: true, set: true },
    });
    expect(response.status).toBe(201);
    expect(await response.json()).not.toHaveProperty("membership_options");
    expect(
      (await desiredRoles(f, id)).find(
        (role) => (role as { name: string }).name === "plain_member",
      ),
    ).not.toHaveProperty("membership_options");
  });

  it("creates a role with expiry, a connection limit, memberships and RLS bypass and lists them", async () => {
    const f = await fixture(),
      id = await database(f);
    expect((await createRole(f, id, { name: "reader" })).status).toBe(201);
    const until = inOneHour();
    const created = await createRole(f, id, {
      name: "report_job",
      valid_until: until,
      connection_limit: 5,
      member_of: ["reader"],
      bypass_rls: true,
    });
    expect(created.status).toBe(201);
    expect(Role.parse(await created.json())).toMatchObject({
      database_id: id,
      name: "report_job",
      owner: false,
      password_revision: 1,
      valid_until: until,
      connection_limit: 5,
      member_of: ["reader"],
      bypass_rls: true,
    });
    const listed = await listRoles(f, id);
    expect(listed.map((role) => role.name)).toEqual([
      "app",
      "reader",
      "report_job",
    ]);
    expect(listed[0]).toMatchObject({
      owner: true,
      valid_until: null,
      connection_limit: null,
      member_of: [],
      bypass_rls: false,
    });
    expect(listed[2]).toMatchObject({
      valid_until: until,
      connection_limit: 5,
      member_of: ["reader"],
      bypass_rls: true,
    });
  });

  it("takes the role names of the Kubernetes runtime as ordinary roles, in the list, the page and as membership targets", async () => {
    const f = await fixture(),
      id = await database(f);
    for (const name of ["cnpg_app", "streaming_replica"])
      expect((await createRole(f, id, { name })).status, name).toBe(201);
    const member = await createRole(f, id, {
      name: "pgcf_maintenance",
      member_of: ["cnpg_app", "streaming_replica"],
    });
    expect(member.status).toBe(201);
    expect(Role.parse(await member.json())).toMatchObject({
      name: "pgcf_maintenance",
      owner: false,
      member_of: ["cnpg_app", "streaming_replica"],
    });
    expect((await listRoles(f, id)).map((role) => role.name)).toEqual([
      "app",
      "cnpg_app",
      "pgcf_maintenance",
      "streaming_replica",
    ]);
    expect(
      ((await desiredRoles(f, id)) as { name: string }[]).map(
        (role) => role.name,
      ),
    ).toEqual(["app", "cnpg_app", "pgcf_maintenance", "streaming_replica"]);
  });

  it("sends the attributes to the node only for the role that has them", async () => {
    const f = await fixture(),
      id = await database(f);
    const until = inOneHour();
    await createRole(f, id, { name: "reader" });
    await createRole(f, id, {
      name: "report_job",
      valid_until: until,
      connection_limit: 5,
      member_of: ["reader"],
      bypass_rls: true,
    });
    const roles = (await desiredRoles(f, id)) as Record<string, unknown>[];
    // A plain role keeps the plain wire shape.
    expect(Object.keys(roles[1]!).sort()).toEqual([
      "name",
      "owner",
      "password",
      "revision",
    ]);
    expect(roles[2]).toMatchObject({
      name: "report_job",
      owner: false,
      valid_until: until,
      connection_limit: 5,
      member_of: ["reader"],
      bypass_rls: true,
    });
    const owner = roles[0]!;
    expect(Object.keys(owner).sort()).toEqual([
      "name",
      "owner",
      "password",
      "revision",
    ]);
  });

  it("refuses an expiry that is not in the future, unknown memberships, the owner as a target and the names a customer role cannot take", async () => {
    const f = await fixture(),
      id = await database(f);
    for (const body of [
      { name: "late", valid_until: new Date(Date.now() - 1000).toISOString() },
      // PostgreSQL applies an expiry at whole seconds, truncated: this one has begun already.
      {
        name: "begun",
        valid_until: new Date(
          Math.floor(Date.now() / 1000) * 1000 + 999,
        ).toISOString(),
      },
      { name: "alone", member_of: ["nobody"] },
      { name: "boss", member_of: ["app"] },
      { name: "boss", member_of: ["pg_read_all_data"] },
      { name: "limit", connection_limit: 0 },
      { name: "boss", member_of: ["pgcf_backup"] },
      { name: "postgres" },
      { name: "pg_monitor" },
      { name: "pgcf_backup" },
      // PostgreSQL refuses `CREATE ROLE public` and `none`: such a role would be registered, fail at
      // the node and stop its database from waking.
      { name: "public" },
      { name: "none" },
      { name: "boss", member_of: ["public"] },
    ]) {
      const response = await createRole(f, id, body);
      expect(response.status, JSON.stringify(body)).toBe(400);
      expect(await response.json()).toMatchObject({
        error: { code: "invalid_request" },
      });
    }
    expect(await listRoles(f, id)).toHaveLength(1);
    expect(
      await env.DB.prepare("SELECT generation FROM databases WHERE id=?")
        .bind(id)
        .first("generation"),
    ).toBe(1);
  });

  it("requires an Idempotency-Key on every role mutation", async () => {
    const f = await fixture(),
      id = await database(f);
    expect((await createRole(f, id, { name: "reader" }, null)).status).toBe(
      400,
    );
    expect(
      (
        await request(
          `/v1/databases/${id}/roles/app/reset-password`,
          f.integrator,
          "POST",
        )
      ).status,
    ).toBe(400);
    expect(await listRoles(f, id)).toHaveLength(1);
  });

  it("changes a role's connection limit through a new revision of the same password and treats an equal limit as no change", async () => {
    const f = await fixture(),
      id = await database(f);
    expect(
      (await createRole(f, id, { name: "runtime", connection_limit: 5 }))
        .status,
    ).toBe(201);
    const runtime = async () =>
      (await desiredRoles(f, id)).find(
        (role) => (role as { name: string }).name === "runtime",
      ) as { revision: number; password: string; connection_limit: number };
    const generation = async () =>
      env.DB.prepare("SELECT generation FROM databases WHERE id=?")
        .bind(id)
        .first<number>("generation");
    const before = await runtime(),
      generationBefore = await generation();
    const changed = await updateRole(f, id, "runtime", 10);
    expect(changed.status).toBe(200);
    expect(Role.parse(await changed.json())).toMatchObject({
      name: "runtime",
      connection_limit: 10,
      password_revision: 2,
    });
    // The node applies a role when its revision moves; the password it applies is the old one.
    expect(await runtime()).toEqual({
      ...before,
      connection_limit: 10,
      revision: before.revision + 1,
    });
    expect(await generation()).toBe(generationBefore! + 1);
    const audited = async () =>
      env.DB.prepare(
        "SELECT COUNT(*) count FROM audit_events WHERE method='PATCH' AND route='/v1/databases/{id}/roles/{name}'",
      ).first<number>("count");
    const auditedBefore = await audited();
    for (const as of [f.integrator, f.admin]) {
      const same = await updateRole(f, id, "runtime", 10, key(), as);
      expect(same.status).toBe(200);
      expect(Role.parse(await same.json())).toMatchObject({
        connection_limit: 10,
        password_revision: 2,
      });
    }
    // An administrator key's change is in the audit log like any other role mutation.
    expect(await audited()).toBe(auditedBefore! + 1);
    expect(await generation()).toBe(generationBefore! + 1);
    expect((await runtime()).revision).toBe(before.revision + 1);
  });

  it("refuses a connection limit change for an unknown role, the owner, a foreign project, a missing key and values outside 1 to the class's max_connections", async () => {
    const f = await fixture(),
      id = await database(f);
    await createRole(f, id, { name: "runtime", connection_limit: 5 });
    const generation = async () =>
      env.DB.prepare("SELECT generation FROM databases WHERE id=?")
        .bind(id)
        .first<number>("generation");
    const generationBefore = await generation();
    const status = async (response: Response) => {
      const { error } = (await response.json()) as { error: { code: string } };
      return [response.status, error.code];
    };
    expect(await status(await updateRole(f, id, "nobody", 10))).toEqual([
      404,
      "not_found",
    ]);
    expect(
      await status(await updateRole(f, id, "runtime", 10, key(), f.otherKey)),
    ).toEqual([404, "not_found"]);
    expect(await status(await updateRole(f, id, "app", 10))).toEqual([
      400,
      "invalid_request",
    ]);
    expect(await status(await updateRole(f, id, "runtime", 10, null))).toEqual([
      400,
      "invalid_request",
    ]);
    // The fixture's size class allows 50 connections.
    for (const limit of [0, -1, 1.5, "10", null, 51, 10001])
      expect(
        await status(await updateRole(f, id, "runtime", limit)),
        String(limit),
      ).toEqual([400, "invalid_request"]);
    expect((await updateRole(f, id, "runtime", 50)).status).toBe(200);
    expect(await generation()).toBe(generationBefore! + 1);
    expect(
      (await listRoles(f, id)).find((role) => role.name === "runtime"),
    ).toMatchObject({ connection_limit: 50, password_revision: 2 });
  });

  it("replays a creation with its expiry after the expiry has passed", async () => {
    const f = await fixture(),
      id = await database(f),
      idempotency = key();
    const body = {
      name: "short_lived",
      valid_until: new Date(Date.now() + 1500).toISOString(),
    };
    const first = await createRole(f, id, body, idempotency);
    expect(first.status).toBe(201);
    await new Promise((resolve) => setTimeout(resolve, 1800));
    // The same request is answered from the retained result, not refused as a past expiry.
    const replay = await createRole(f, id, body, idempotency);
    expect(replay.status).toBe(201);
    expect(Role.parse(await replay.json()).valid_until).toBe(body.valid_until);
    // A new request with the same expiry is a new attempt and is refused.
    expect((await createRole(f, id, { ...body, name: "other" })).status).toBe(
      400,
    );
  });

  it("answers a different body under the same key with a conflict", async () => {
    const f = await fixture(),
      id = await database(f),
      idempotency = key();
    expect(
      (
        await createRole(
          f,
          id,
          { name: "reader", connection_limit: 3 },
          idempotency,
        )
      ).status,
    ).toBe(201);
    const different = await createRole(
      f,
      id,
      { name: "reader", connection_limit: 4 },
      idempotency,
    );
    expect(different.status).toBe(409);
    expect(await different.json()).toMatchObject({
      error: { code: "idempotency_conflict" },
    });
  });

  it("bounds a database to one hundred roles and four-digit limits are accepted", async () => {
    const f = await fixture(),
      id = await database(f);
    for (let index = 1; index < 100; index++)
      await env.DB.prepare(
        "INSERT INTO roles(database_id,name,owner,password_ciphertext,password_iv,password_kid,password_revision,created_at,updated_at) SELECT database_id,?,0,password_ciphertext,password_iv,password_kid,1,created_at,updated_at FROM roles WHERE database_id=? AND name='app'",
      )
        .bind(`filler_${index}`, id)
        .run();
    const refused = await createRole(f, id, { name: "one_too_many" });
    expect(refused.status).toBe(409);
    expect(await listRoles(f, id)).toHaveLength(100);
    await env.DB.prepare("DELETE FROM roles WHERE database_id=? AND name=?")
      .bind(id, "filler_1")
      .run();
    expect(
      (
        await createRole(f, id, {
          name: "at_the_limit",
          connection_limit: 1000,
        })
      ).status,
    ).toBe(201);
  });

  it("leaves usage and metering records as role changes always left them", async () => {
    const f = await fixture(),
      id = await database(f);
    const post = (generation: number) => report(f, id, generation);
    const count = async (table: string) =>
      env.DB.prepare(`SELECT COUNT(*) count FROM ${table} WHERE database_id=?`)
        .bind(id)
        .first<number>("count");
    const kinds = async () =>
      (
        await env.DB.prepare(
          "SELECT DISTINCT kind FROM lifecycle_events WHERE database_id=? ORDER BY kind",
        )
          .bind(id)
          .all<{ kind: string }>()
      ).results.map((row) => row.kind);
    expect((await post(1)).status).toBe(200);
    const before = {
      operations: await count("operations"),
      samples: await count("usage_samples"),
      kinds: await kinds(),
    };
    expect(
      (
        await createRole(f, id, {
          name: "report_job",
          connection_limit: 2,
          bypass_rls: true,
        })
      ).status,
    ).toBe(201);
    expect((await post(2)).status).toBe(200);
    // The ready generation records its `ready` event as before; no resize, wake or sleep appears.
    expect({
      operations: await count("operations"),
      samples: await count("usage_samples"),
      kinds: await kinds(),
    }).toEqual(before);
  });
});
