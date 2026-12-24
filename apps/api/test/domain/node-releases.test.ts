// SPDX-License-Identifier: Apache-2.0
import { env } from "cloudflare:workers";
import {
  FleetNodeReleaseAssignment,
  FleetNodeReleaseStatus,
  RELEASE_BINARY_FILES,
} from "@pgcf/contracts/releases";
import { NodeInventory } from "@pgcf/contracts";
import { afterEach, expect, it } from "vitest";
import {
  addNode,
  cleanupFixtures,
  fixture,
  nodeOs,
  nodeRequest,
  refusal,
  request,
  resigned,
  setNodePolicy,
  stageRelease,
} from "./fixtures.ts";

// Nodes keep the kernel and the packages they have while software releases reach them one by one
// (plan 9.3): the release of a node takes precedence over its region's.
const releases: string[] = [];
afterEach(async () => {
  await cleanupFixtures();
  for (const id of releases.splice(0))
    await env.DB.prepare("DELETE FROM fleet_releases WHERE id=?")
      .bind(id)
      .run();
});
type Fixture = Awaited<ReturnType<typeof fixture>>;
const INSTALLED = {
  kernel_release: "6.12.117+deb13-amd64",
  packages_sha256: "1".repeat(64),
};
const REFRESHED = {
  kernel_release: "6.12.122+deb13-amd64",
  packages_sha256: "2".repeat(64),
};
/** Registers a release of `software` for a node that runs `os`. */
async function registered(f: Fixture, software: string, os = INSTALLED) {
  const id = `release-${crypto.randomUUID()}`;
  releases.push(id);
  const staged = await stageRelease(id, {
    bodies: Object.fromEntries(
      RELEASE_BINARY_FILES.map((file) => [
        file,
        new TextEncoder().encode(`${software}/${file}`),
      ]),
    ),
  });
  const response = await request(
    `/v1/fleet/releases/${id}`,
    f.admin,
    "PUT",
    await resigned(id, { ...staged, os: { ...staged.os, ...os } }),
  );
  expect(response.status).toBe(200);
  return id;
}
const qualified = () => ({
  NATIVE_EXTENDED_RESOURCES_RELEASE_IDS: JSON.stringify(releases),
});
const assignRegion = (f: Fixture, revision: number, body: object) =>
  request(
    `/v1/regions/${f.region}/release`,
    f.admin,
    "PUT",
    { expected_revision: revision, ...body },
    undefined,
    undefined,
    qualified(),
  );
const assignNode = (
  f: Fixture,
  revision: number,
  body: object,
  key?: string,
  bindings: object = qualified(),
) =>
  request(
    `/v1/nodes/${f.node}/release-assignment`,
    f.admin,
    "PUT",
    { expected_node_uid: f.nodeUid, expected_revision: revision, ...body },
    key,
    undefined,
    bindings,
  );
/** The node says which release it runs, and on which operating system. */
const reports = (node: string, release: string, os = INSTALLED) =>
  env.DB.prepare(
    `UPDATE nodes SET reported_release_id=?,os_boot_id=?,os_booted_at=?,os_kernel_release=?,
    os_packages_sha256=?,os_host_files_sha256=?,last_observed_at=? WHERE id=?`,
  )
    .bind(
      release,
      ...(({ boot_id, booted_at, host_files_sha256 }) => [
        boot_id,
        booted_at,
        os.kernel_release,
        os.packages_sha256,
        host_files_sha256,
      ])(nodeOs()),
      new Date().toISOString(),
      node,
    )
    .run();
const createSmall = (f: Fixture, bindings: object = qualified()) =>
  request(
    "/v1/databases",
    f.admin,
    "POST",
    {
      project_id: f.project,
      region_id: f.region,
      size_class_id: f.size,
      name: `small-${crypto.randomUUID()}`,
      resources: { storage_mib: 500 },
    },
    undefined,
    undefined,
    bindings,
  );
const paged = async (f: Fixture) =>
  (
    (await (
      await nodeRequest(f, "/node/v1/desired", { bindings: qualified() })
    ).json()) as { release: { id: string } | null }
  ).release?.id;
const status = async (f: Fixture) =>
  FleetNodeReleaseStatus.parse(
    await (await request(`/v1/nodes/${f.node}/release`, f.admin)).json(),
  );
const converged = async (f: Fixture) =>
  NodeInventory.parse(
    await (await request(`/v1/nodes/${f.node}`, f.admin)).json(),
  ).os_converged;
/** A node that runs `first` on the installed operating system, as its region says. */
async function installed() {
  const f = await fixture();
  await setNodePolicy(f);
  const first = await registered(f, "first");
  expect((await assignRegion(f, 0, { release_id: first })).status).toBe(200);
  await reports(f.node, first);
  return { ...f, first };
}

it("a region's release with other packages is refused while a node follows the region, and small databases keep being created", async () => {
  const f = await installed();
  const refreshed = await registered(f, "second", REFRESHED);
  const refused = await assignRegion(f, 1, { release_id: refreshed });
  expect(await refusal(refused)).toMatchObject({
    status: 409,
    code: "conflict",
  });
  expect((await status(f)).desired_release_id).toBe(f.first);
  expect(await converged(f)).toBe(true);
  expect((await createSmall(f)).status).toBe(202);
  // The same packages under a new release need no consent.
  const second = await registered(f, "second");
  expect((await assignRegion(f, 1, { release_id: second })).status).toBe(200);
});

it("a node takes new software on the packages it has while its region already names a newer operating system", async () => {
  const f = await installed();
  const second = await registered(f, "second"),
    refreshed = await registered(f, "second", REFRESHED);
  const key = crypto.randomUUID();
  const assigned = await assignNode(f, 0, { release_id: second }, key);
  expect(assigned.status).toBe(200);
  const assignment = FleetNodeReleaseAssignment.parse(await assigned.json());
  expect(assignment).toMatchObject({
    node_id: f.node,
    revision: 1,
    release_id: second,
    region_release_id: f.first,
  });
  expect(
    await (await assignNode(f, 0, { release_id: second }, key)).json(),
  ).toEqual(assignment);
  expect(await paged(f)).toBe(second);
  expect((await status(f)).state).toBe("pending");
  await reports(f.node, second);
  expect((await status(f)).state).toBe("converged");
  expect(await converged(f)).toBe(true);
  // The region moves on for the nodes installed from now on; this node does not notice.
  expect((await assignRegion(f, 1, { release_id: refreshed })).status).toBe(
    200,
  );
  expect(await paged(f)).toBe(second);
  expect(await converged(f)).toBe(true);
  expect((await createSmall(f)).status).toBe(202);
  expect(
    FleetNodeReleaseAssignment.parse(
      await (
        await request(`/v1/nodes/${f.node}/release-assignment`, f.admin)
      ).json(),
    ),
  ).toMatchObject({ release_id: second, region_release_id: refreshed });
});

it("refuses a node release that does not fit: other packages, another node, a stale revision, a lost node", async () => {
  const f = await installed();
  const second = await registered(f, "second"),
    refreshed = await registered(f, "second", REFRESHED),
    kernel = await registered(f, "second", {
      ...INSTALLED,
      kernel_release: REFRESHED.kernel_release,
    });
  for (const body of [
    { release_id: refreshed },
    { release_id: kernel },
    { release_id: second, expected_node_uid: crypto.randomUUID() },
    { release_id: second, expected_revision: 1 },
  ])
    expect((await assignNode(f, 0, body)).status).toBe(409);
  expect((await assignNode(f, 0, { release_id: "missing" })).status).toBe(404);
  expect(
    (
      await request(
        `/v1/nodes/${f.node}/release-assignment`,
        f.integrator,
        "PUT",
        {
          expected_node_uid: f.nodeUid,
          expected_revision: 0,
          release_id: second,
        },
      )
    ).status,
  ).toBe(403);
  // A node whose operating system is not known is not assumed to fit.
  await env.DB.prepare("UPDATE nodes SET os_packages_sha256=NULL WHERE id=?")
    .bind(f.node)
    .run();
  expect((await assignNode(f, 0, { release_id: second })).status).toBe(409);
  await reports(f.node, f.first);
  await env.DB.prepare("UPDATE nodes SET lost_at=? WHERE id=?")
    .bind(new Date().toISOString(), f.node)
    .run();
  expect((await assignNode(f, 0, { release_id: second })).status).toBe(409);
  expect(
    await env.DB.prepare("SELECT 1 FROM fleet_node_releases WHERE node_id=?")
      .bind(f.node)
      .first(),
  ).toBeNull();
});

it("a release the region's formats are not qualified for is refused for a node as it is for the region", async () => {
  const f = await installed();
  expect((await createSmall(f)).status).toBe(202);
  const only = {
    NATIVE_EXTENDED_RESOURCES_RELEASE_IDS: JSON.stringify([f.first]),
  };
  const second = await registered(f, "second");
  expect(
    await refusal(
      await assignNode(f, 0, { release_id: second }, undefined, only),
    ),
  ).toMatchObject({ status: 409, reason: "not_ready" });
  expect((await assignNode(f, 0, { release_id: second })).status).toBe(200);
});

it("follows the region again, but not to packages the node does not run", async () => {
  const f = await installed();
  const second = await registered(f, "second"),
    refreshed = await registered(f, "third", REFRESHED);
  expect((await assignNode(f, 0, { release_id: second })).status).toBe(200);
  // What following means is stated: the region may have moved on since the operator looked.
  expect((await assignNode(f, 1, { release_id: null })).status).toBe(400);
  expect(
    (
      await assignNode(f, 1, {
        release_id: null,
        expected_region_release_id: second,
      })
    ).status,
  ).toBe(409);
  expect(
    (
      await assignNode(f, 1, {
        release_id: null,
        expected_region_release_id: f.first,
      })
    ).status,
  ).toBe(200);
  expect(await paged(f)).toBe(f.first);
  expect((await assignNode(f, 2, { release_id: second })).status).toBe(200);
  expect((await assignRegion(f, 1, { release_id: refreshed })).status).toBe(
    200,
  );
  expect(
    (
      await assignNode(f, 3, {
        release_id: null,
        expected_region_release_id: refreshed,
      })
    ).status,
  ).toBe(409);
  expect(await paged(f)).toBe(second);
});

it("an operating system change is stated, and the region stays usable until its maintenance when the software is qualified on the old packages", async () => {
  const f = await installed();
  const refreshed = await registered(f, "second", REFRESHED);
  expect(
    (await assignNode(f, 0, { release_id: refreshed, os_change: true })).status,
  ).toBe(200);
  await reports(f.node, refreshed);
  expect((await status(f)).state).toBe("converged");
  expect(await converged(f)).toBe(false);
  // Nobody has booted this software on these packages.
  expect((await createSmall(f)).status).toBe(409);
  // Other software on these packages proves nothing about this one.
  await registered(f, "third");
  expect((await createSmall(f)).status).toBe(409);
  const same = await registered(f, "second");
  // A release that is registered and not qualified proves nothing either.
  expect(
    (
      await createSmall(f, {
        NATIVE_EXTENDED_RESOURCES_RELEASE_IDS: JSON.stringify(
          releases.filter((id) => id !== same),
        ),
      })
    ).status,
  ).toBe(409);
  expect((await createSmall(f)).status).toBe(202);
  expect(await converged(f)).toBe(false);
  // The ordinary cycle installs the packages of the release the node was given.
  const maintenance = await request(
    `/v1/nodes/${f.node}/maintenance`,
    f.admin,
    "POST",
    { expected_node_uid: f.nodeUid },
    crypto.randomUUID(),
  );
  expect(maintenance.status).toBe(202);
  expect((await assignNode(f, 1, { release_id: same })).status).toBe(409);
  expect(
    (
      await assignNode(f, 1, {
        release_id: same,
        during_maintenance: true,
      })
    ).status,
  ).toBe(200);
});

it("one node's release leaves the other nodes of the region where they are, and both count as qualified", async () => {
  const f = await installed();
  const other = await addNode(f.region);
  await env.DB.prepare("UPDATE nodes SET node_uid=?,public_key=? WHERE id=?")
    .bind(crypto.randomUUID(), f.nodePublicKey, other)
    .run();
  await reports(other, f.first);
  const second = await registered(f, "second");
  expect((await assignNode(f, 0, { release_id: second })).status).toBe(200);
  await reports(f.node, second);
  const neighbour = FleetNodeReleaseStatus.parse(
    await (await request(`/v1/nodes/${other}/release`, f.admin)).json(),
  );
  expect(neighbour).toMatchObject({
    desired_release_id: f.first,
    state: "converged",
  });
  expect((await createSmall(f)).status).toBe(202);
  // A node that runs what nobody qualified holds the region back.
  await reports(other, "release-unknown");
  expect((await createSmall(f)).status).toBe(409);
});

/** Opens a maintenance cycle of the fixture's node, as the operator does. */
const maintain = async (f: Fixture) =>
  expect(
    (
      await request(
        `/v1/nodes/${f.node}/maintenance`,
        f.admin,
        "POST",
        { expected_node_uid: f.nodeUid },
        crypto.randomUUID(),
      )
    ).status,
  ).toBe(202);

it("small databases are created while a node is between two qualified releases, and only then", async () => {
  const f = await installed();
  const second = await registered(f, "second");
  expect((await assignNode(f, 0, { release_id: second })).status).toBe(200);
  // The node has not said the new release yet.
  expect((await status(f)).state).toBe("pending");
  const except = (id: string) => ({
    NATIVE_EXTENDED_RESOURCES_RELEASE_IDS: JSON.stringify(
      releases.filter((other) => other !== id),
    ),
  });
  // Both releases have to be qualified, and the node has to run the operating system and the host
  // files of the one it reports.
  expect((await createSmall(f, except(f.first))).status).toBe(409);
  expect((await createSmall(f, except(second))).status).toBe(409);
  await env.DB.prepare("UPDATE nodes SET os_host_files_sha256=? WHERE id=?")
    .bind("9".repeat(64), f.node)
    .run();
  expect((await createSmall(f)).status).toBe(409);
  await reports(f.node, f.first, REFRESHED);
  expect((await createSmall(f)).status).toBe(409);
  await reports(f.node, f.first);
  expect((await status(f)).state).toBe("pending");
  expect((await createSmall(f)).status).toBe(202);
  // The page that carries the new release is delivered with the small database on it.
  expect(await paged(f)).toBe(second);
  await reports(f.node, second);
  expect((await createSmall(f)).status).toBe(202);
});

it("a pending release with packages the node does not run closes the region to small databases, unless its software is qualified on the present ones", async () => {
  const f = await installed();
  const refreshed = await registered(f, "second", REFRESHED);
  expect(
    (await assignNode(f, 0, { release_id: refreshed, os_change: true })).status,
  ).toBe(200);
  expect((await status(f)).state).toBe("pending");
  expect((await createSmall(f)).status).toBe(409);
  await registered(f, "second");
  expect((await createSmall(f)).status).toBe(202);
});

it("a region's release has to fit what each following node runs, also when that is not what the region held", async () => {
  const f = await installed();
  // The region already names other packages by consent; the node still runs the installed ones.
  const refreshed = await registered(f, "second", REFRESHED),
    next = await registered(f, "third", REFRESHED);
  expect(
    (await assignRegion(f, 1, { release_id: refreshed, os_change: true }))
      .status,
  ).toBe(200);
  expect(
    await refusal(await assignRegion(f, 2, { release_id: next })),
  ).toMatchObject({ status: 409, code: "conflict" });
  // What the node runs fits, so the way back needs no consent.
  expect((await assignRegion(f, 2, { release_id: f.first })).status).toBe(200);
  // A node whose operating system is not known is not assumed to fit.
  const second = await registered(f, "second");
  await env.DB.prepare("UPDATE nodes SET os_kernel_release=NULL WHERE id=?")
    .bind(f.node)
    .run();
  expect((await assignRegion(f, 3, { release_id: second })).status).toBe(409);
  // Nor is one that is being installed from the release the region holds.
  await env.DB.prepare(
    "UPDATE nodes SET reported_release_id=NULL,os_boot_id=NULL WHERE id=?",
  )
    .bind(f.node)
    .run();
  expect((await assignRegion(f, 3, { release_id: next })).status).toBe(409);
  // A lost node is nobody's obstacle.
  await env.DB.prepare("UPDATE nodes SET lost_at=? WHERE id=?")
    .bind(new Date().toISOString(), f.node)
    .run();
  expect((await assignRegion(f, 3, { release_id: next })).status).toBe(200);
});

it("no region release reaches a node during its maintenance cycle, not even with consent to other packages", async () => {
  const f = await installed();
  const second = await registered(f, "second"),
    third = await registered(f, "third"),
    refreshed = await registered(f, "second", REFRESHED);
  await maintain(f);
  for (const body of [
    { release_id: second },
    { release_id: refreshed, os_change: true },
  ])
    expect(await refusal(await assignRegion(f, 1, body))).toMatchObject({
      status: 409,
      code: "conflict",
    });
  expect(await paged(f)).toBe(f.first);
  // A node with a release of its own does not notice the region's.
  expect(
    (await assignNode(f, 0, { release_id: third, during_maintenance: true }))
      .status,
  ).toBe(200);
  expect((await assignRegion(f, 1, { release_id: second })).status).toBe(200);
  expect(await paged(f)).toBe(third);
});

it.each(["region", "node"])(
  "a maintenance cycle that opens between the check and the write of a %s's release refuses the write",
  async (scope) => {
    const f = await installed();
    const second = await registered(f, "second");
    // The cycle opens when the write itself is reached, after every check has passed.
    let opened = false;
    const db = new Proxy(env.DB, {
      get(target, property) {
        if (property === "batch")
          return async (statements: D1PreparedStatement[]) => {
            if (!opened) {
              opened = true;
              await maintain(f);
            }
            return target.batch(statements);
          };
        const value = Reflect.get(target, property) as unknown;
        return typeof value === "function"
          ? (value as (...args: unknown[]) => unknown).bind(target)
          : value;
      },
    });
    const bindings = { ...qualified(), DB: db };
    const response =
      scope === "node"
        ? await assignNode(f, 0, { release_id: second }, undefined, bindings)
        : await request(
            `/v1/regions/${f.region}/release`,
            f.admin,
            "PUT",
            { expected_revision: 1, release_id: second },
            undefined,
            undefined,
            bindings,
          );
    expect(opened).toBe(true);
    expect(response.status).toBe(409);
    expect(await paged(f)).toBe(f.first);
  },
);
