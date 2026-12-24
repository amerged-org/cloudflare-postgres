// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import test from "node:test";
import { NodeInventory } from "../../packages/contracts/src/node-inventory.ts";
import {
  FleetNodeReleaseUpdate,
  FleetRegionReleaseUpdate,
  FleetRelease,
  fleetReleaseSpec,
  hostFilesSha256,
  type FleetReleaseSpec,
} from "../../packages/contracts/src/releases.ts";
import {
  OutcomeUnknown,
  client,
  follow,
  rollOut,
  type RolloutOptions,
} from "./rollout-release.ts";

type FleetHostFile = FleetReleaseSpec["os"]["host_files"][number];
const [OLD, NEW] = ["a".repeat(40), "b".repeat(40)];
const BOOT = "0f6c2d8e-5b7a-4c1e-9a3b-2d4e6f8a0b1c";
const NOW = "2026-12-24T12:00:00.000Z";
const digest = (seed: string) => ({
  sha256: seed.repeat(64).slice(0, 64),
  size_bytes: 1000,
});
const unit = (path: string, seed: string, apply: string) =>
  ({
    path,
    kind: "file",
    mode: "0644",
    sha256: digest(seed).sha256,
    size_bytes: 10,
    apply,
  }) as FleetHostFile;
interface Shape {
  lock?: string;
  gateway?: string;
  files?: FleetHostFile[];
}
const sysctl = unit("/usr/lib/sysctl.d/90-pgcf.conf", "1", "daemon_reload");
/** A release as the API stores it; `lock` stands for the packages and the kernel of the lock. */
async function release(id: string, shape: Shape = {}): Promise<FleetRelease> {
  const files = shape.files ?? [sysctl],
    lock = shape.lock ?? "5";
  return FleetRelease.parse({
    id,
    spec: fleetReleaseSpec("https://api.example.org", id, {
      image: { ...digest("a"), raw_sha256: "b".repeat(64), raw_bytes: 4096 },
      binaries: {
        "pgcf-agent": digest(id.slice(4, 5)),
        "pgcf-native-gateway": digest(shape.gateway ?? "2"),
        "pgcf-archive": digest("3"),
        "pgcf-wal-fetch": digest("4"),
      },
      os: {
        debian_snapshot: "20261016T000000Z",
        package_lock: digest(lock),
        packages_sha256: digest(lock).sha256,
        kernel_release: `6.12.${lock}+deb13-amd64`,
        host_files: files,
        host_files_sha256: await hostFilesSha256(files),
      },
      signature: "5".repeat(128),
    }),
    spec_sha256: "c".repeat(64),
    approved_at: NOW,
  });
}
const oldId = "sha-aaaaaaaaaaaa",
  newId = "sha-bbbbbbbbbbbb",
  retained = `${newId}-os-555555555555`;

interface FakeNode {
  own: string | null;
  revision: number;
  runs: string;
  boot: string;
  /** When the kernel says it booted: a time that is computed anew by every agent that starts. */
  booted?: string;
  lock: string;
}
/**
 * The management API's four resources over nodes that take a release at once, unless `faults` says
 * what happens to a node when it is given one.
 */
function fleet(
  releases: FleetRelease[],
  locks: string[],
  faults: Record<string, (node: FakeNode, given: string) => void> = {},
) {
  const region = { release: oldId, revision: 7 };
  const nodes = new Map<string, FakeNode>(
    locks.map((lock, i) => [
      `nod_${String(i).repeat(20)}`,
      { own: null, revision: 0, runs: oldId, boot: BOOT, lock },
    ]),
  );
  /** The writes that were done, and the key of every request for one, also of those that were lost. */
  const puts: [string, unknown][] = [];
  const keys: string[] = [];
  /** What happens to the n-th request for a write, from 1: it gets lost, or its answer does. */
  const net: {
    lose: (request: number) => "request" | "answer" | undefined;
    /** Runs before every request that arrives. */
    arrives: (method: string, path: string) => void;
  } = { lose: () => undefined, arrives: () => {} };
  const done = new Map<string, number>();
  const inventory = (id: string, node: FakeNode) => {
    const desired = node.own ?? region.release;
    const spec = releases.find((r) => r.id === node.runs)!.spec;
    return NodeInventory.parse({
      id,
      node_uid: "1f6c2d8e-5b7a-4c1e-9a3b-2d4e6f8a0b1c",
      lost_at: null,
      lost_reason: null,
      region_id: "eu-test",
      hostname: id,
      provider_instance_id: null,
      provider_product: null,
      monthly_price: null,
      currency: null,
      ready: true,
      schedulable: true,
      allocatable_memory_mib: 1,
      allocatable_cpu_millicores: 1,
      storage_gib_total: 1,
      platform_reserved_memory_mib: 1,
      last_observed_at: NOW,
      created_at: NOW,
      updated_at: NOW,
      release: {
        desired_release_id: desired,
        desired_spec_sha256: "c".repeat(64),
        observed_release_id: node.runs,
        observed_at: NOW,
        state: node.runs === desired ? "converged" : "pending",
      },
      observation: { state: "current", observed_at: NOW, agent_version: "1" },
      os: {
        boot_id: node.boot,
        booted_at: node.booted ?? NOW,
        kernel_release: `6.12.${node.lock}+deb13-amd64`,
        packages_sha256: digest(node.lock).sha256,
        host_files_sha256: spec.os.host_files_sha256,
      },
      os_converged: node.runs === desired,
    });
  };
  const assignment = (id: string, node: FakeNode) => ({
    node_id: id,
    region_id: "eu-test",
    revision: node.revision,
    release_id: node.own,
    region_release_id: region.release,
    updated_at: null,
  });
  const api = client(
    { apiUrl: "https://api.example.org", apiKey: "pgcf_sk_secret" },
    async (url, init) => {
      if (init.method === "GET") return answer(url, init);
      const key = new Headers(init.headers).get("idempotency-key")!;
      keys.push(key);
      const lost = net.lose(keys.length);
      if (lost === "request") throw new Error("the connection was reset");
      // The API answers a key it has completed with the present resource, or refuses it once the
      // resource is no longer what the request made of it.
      let response = await answer(
        url,
        done.has(key) ? { ...init, method: "GET", body: null } : init,
      );
      if (done.has(key)) {
        const { revision } = (await response.clone().json()) as {
          revision: number;
        };
        if (revision !== done.get(key))
          response = Response.json(
            { error: { code: "conflict", message: "changed" } },
            { status: 409 },
          );
      } else if (response.ok)
        done.set(
          key,
          ((await response.clone().json()) as { revision: number }).revision,
        );
      if (lost === "answer") throw new Error("the connection was reset");
      return response;
    },
    1,
  );
  const answer = async (url: URL, init: RequestInit) => {
    net.arrives(init.method!, url.pathname);
    const [, , kind, id, sub] = url.pathname.split("/");
    const body: unknown = init.body ? JSON.parse(String(init.body)) : undefined;
    if (body) puts.push([url.pathname, body]);
    if (kind === "fleet") {
      const wanted = url.pathname.split("/")[4];
      // The list comes in two pages.
      const second = url.searchParams.has("cursor");
      return Response.json(
        wanted
          ? releases.find((r) => r.id === wanted)
          : second
            ? { data: releases.slice(1), next_cursor: null }
            : { data: releases.slice(0, 1), next_cursor: "next" },
      );
    }
    if (kind === "regions") {
      if (body) {
        const update = FleetRegionReleaseUpdate.parse(body);
        if (update.expected_revision !== region.revision)
          return Response.json(
            { error: { code: "conflict", message: "changed" } },
            { status: 409 },
          );
        region.revision += 1;
        region.release = update.release_id;
        for (const node of nodes.values())
          node.runs = node.own ?? region.release;
      }
      return Response.json({
        region_id: id,
        revision: region.revision,
        desired_release_id: region.release,
        updated_at: NOW,
      });
    }
    if (!id)
      return Response.json({
        data: [...nodes].map(([name, node]) => inventory(name, node)),
        next_cursor: null,
      });
    const node = nodes.get(id)!;
    if (sub !== "release-assignment") return Response.json(inventory(id, node));
    if (body) {
      const update = FleetNodeReleaseUpdate.parse(body);
      if (update.expected_revision !== node.revision)
        return Response.json(
          { error: { code: "conflict", message: "changed" } },
          { status: 409 },
        );
      if (update.release_id === null)
        assert.equal(update.expected_region_release_id, region.release);
      node.revision += 1;
      node.own = update.release_id;
      const given = node.own ?? region.release;
      if (faults[id]) faults[id](node, given);
      else node.runs = given;
    }
    return Response.json(assignment(id, node));
  };
  return { api, nodes, region, puts, keys, net };
}
const options = (over: Partial<RolloutOptions> = {}): RolloutOptions => ({
  allowGatewayChange: false,
  allowUnitRestarts: false,
  timeoutMs: 40,
  holdMs: 5,
  pollMs: 1,
  log: () => {},
  ...over,
});

test("each node is given the release of the commit with the packages it runs, one after the other, and the region follows once all run it", async () => {
  const f = fleet(
    [
      await release(oldId),
      await release(newId, { lock: "6" }),
      await release(retained),
    ],
    ["5", "6"],
  );
  await rollOut(
    f.api,
    NEW,
    ["nod_11111111111111111111", "nod_00000000000000000000"],
    options(),
  );
  assert.deepEqual(
    f.puts.map(([path, body]) => [
      path,
      (body as { release_id: string }).release_id,
    ]),
    [
      ["/v1/nodes/nod_11111111111111111111/release-assignment", newId],
      ["/v1/nodes/nod_00000000000000000000/release-assignment", retained],
    ],
  );
  // No assignment consents to another operating system or to one during a maintenance cycle.
  for (const [, body] of f.puts)
    assert.deepEqual(Object.keys(body as object).sort(), [
      "expected_node_uid",
      "expected_revision",
      "release_id",
    ]);
  // A second run finds nothing to do.
  await rollOut(
    f.api,
    NEW,
    ["nod_11111111111111111111", "nod_00000000000000000000"],
    options(),
  );
  assert.equal(f.puts.length, 2);
  await follow(f.api, NEW, "eu-test", () => {});
  assert.equal(f.region.release, newId);
  assert.equal(f.nodes.get("nod_11111111111111111111")!.own, null);
  assert.equal(f.nodes.get("nod_00000000000000000000")!.own, retained);
});

test("a node that does not come to run the release, or reboots, gets its former release and ends the rollout", async () => {
  const releases = [await release(oldId), await release(newId)];
  const stuck = fleet(releases, ["5", "5"], {
    nod_00000000000000000000: (node, given) => {
      if (given === oldId) node.runs = given;
    },
  });
  await assert.rejects(
    rollOut(
      stuck.api,
      NEW,
      ["nod_00000000000000000000", "nod_11111111111111111111"],
      options(),
    ),
    /nod_00000000000000000000 is pending after 40 ms\. nod_00000000000000000000 runs sha-aaaaaaaaaaaa again/,
  );
  // Its release by name, not its region's: the region can have moved on meanwhile.
  assert.deepEqual(stuck.nodes.get("nod_00000000000000000000"), {
    own: oldId,
    revision: 2,
    runs: oldId,
    boot: BOOT,
    lock: "5",
  });
  assert.equal(stuck.nodes.get("nod_11111111111111111111")!.revision, 0);
  const rebooted = fleet(releases, ["5"], {
    nod_00000000000000000000: (node, given) => {
      node.runs = given;
      node.boot = "2f6c2d8e-5b7a-4c1e-9a3b-2d4e6f8a0b1c";
    },
  });
  await assert.rejects(
    rollOut(rebooted.api, NEW, ["nod_00000000000000000000"], options()),
    /nod_00000000000000000000 has rebooted\. nod_00000000000000000000 runs sha-aaaaaaaaaaaa again/,
  );
  // The region gets another release while the node is on trial.
  const moved = fleet([...releases, await release(retained)], ["5"], {
    nod_00000000000000000000: (node, given) => {
      moved.region.release = retained;
      if (given === oldId) node.runs = given;
    },
  });
  await assert.rejects(
    rollOut(moved.api, NEW, ["nod_00000000000000000000"], options()),
    /runs sha-aaaaaaaaaaaa again, as a release of its own/,
  );
  assert.equal(moved.nodes.get("nod_00000000000000000000")!.own, oldId);
});

test("a node that changed since all of them were checked is given nothing, whatever the change", async () => {
  const [first, second] = [
    "nod_00000000000000000000",
    "nod_11111111111111111111",
  ];
  const changes: ((
    node: FakeNode,
    region: { release: string; revision: number },
  ) => void)[] = [
    // Somebody else assigned it a release, even the one it runs.
    (node) => {
      node.own = oldId;
      node.revision += 1;
    },
    (node) => {
      node.boot = "2f6c2d8e-5b7a-4c1e-9a3b-2d4e6f8a0b1c";
    },
    // A maintenance cycle gave it packages that another release of the commit is for.
    (node) => {
      node.lock = "6";
    },
    // Its region has another release, which would change its gateway back from what was allowed.
    (node, region) => {
      region.release = "sha-cccccccccccc";
      node.runs = region.release;
    },
  ];
  for (const change of changes) {
    const f = fleet(
      [
        await release(oldId),
        await release(newId, { lock: "6" }),
        await release(retained),
        await release("sha-cccccccccccc", { gateway: "9" }),
      ],
      ["5", "5"],
      {
        [first]: (node, given) => {
          node.runs = given;
          change(f.nodes.get(second)!, f.region);
        },
      },
    );
    await assert.rejects(
      rollOut(f.api, NEW, [first, second], options()),
      /nod_11111111111111111111 is not as it was checked/,
    );
    assert.deepEqual(
      f.puts.map(([path]) => path),
      [`/v1/nodes/${first}/release-assignment`],
    );
  }
});

test("the same boot with a time that differs by a second is the same node", async () => {
  const id = "nod_00000000000000000000";
  const f = fleet([await release(oldId), await release(newId)], ["5"]);
  let looks = 0;
  f.net.arrives = (method, path) => {
    if (method === "GET" && path === `/v1/nodes/${id}`)
      f.nodes.get(id)!.booted =
        ++looks === 1 ? "2026-12-24T09:03:40.000Z" : "2026-12-24T09:03:39.000Z";
  };
  await rollOut(f.api, NEW, [id], options());
  assert.equal(f.nodes.get(id)!.runs, newId);
});

test("a write whose answer is lost is one write: the same key again, then what the assignment says", async () => {
  const node = "nod_00000000000000000000";
  const f = async (
    lose: (request: number) => "request" | "answer" | undefined,
  ) => {
    const it = fleet([await release(oldId), await release(newId)], ["5"]);
    it.net.lose = lose;
    return it;
  };
  const given = { own: newId, revision: 1, runs: newId, boot: BOOT, lock: "5" };
  const cases: [Parameters<typeof f>[0], number][] = [
    // The write was done and its answer lost, or the request never arrived.
    [(n: number) => (n === 1 ? "answer" : undefined), 2],
    [(n: number) => (n === 1 ? "request" : undefined), 2],
    // No answer ever comes: the assignment itself says that the write was done.
    [() => "answer", 4],
  ];
  for (const [lose, requests] of cases) {
    const it = await f(lose);
    await rollOut(it.api, NEW, [node], options());
    assert.deepEqual(it.nodes.get(node), given);
    assert.equal(it.puts.length, 1);
    assert.equal(it.keys.length, requests);
    assert.equal(new Set(it.keys).size, 1);
  }
  // Nothing says whether it will still arrive: no other write follows, not even a way back.
  const never = await f(() => "request");
  await assert.rejects(
    rollOut(never.api, NEW, [node], options()),
    (error: Error) =>
      error instanceof OutcomeUnknown &&
      /still at revision 0, and the request may yet arrive/.test(error.message),
  );
  assert.equal(new Set(never.keys).size, 1);
  assert.deepEqual(never.puts, []);
  // Somebody else's write is not taken for this one, and this one is not repeated over it.
  const other = await f(() => "request");
  other.net.arrives = () => {
    if (other.keys.length === 0) return;
    Object.assign(other.nodes.get(node)!, { own: oldId, revision: 1 });
  };
  await assert.rejects(
    rollOut(other.api, NEW, [node], options()),
    /at revision 1 and is not what was asked for, so somebody else changed it/,
  );
  assert.deepEqual(other.puts, []);
  // The same of a write that was done, replaced by another, and then refused under its key.
  const replaced = await f((n) => (n === 1 ? "answer" : undefined));
  replaced.net.arrives = () => {
    if (replaced.keys.length === 2)
      Object.assign(replaced.nodes.get(node)!, { own: oldId, revision: 2 });
  };
  await assert.rejects(
    rollOut(replaced.api, NEW, [node], options()),
    /at revision 2/,
  );
});

test("a refusal of the API ends the rollout after one request", async () => {
  const f = fleet([await release(oldId), await release(newId)], ["5"]);
  const node = f.nodes.get("nod_00000000000000000000")!;
  // The assignment changes after the last look at it.
  f.net.arrives = (method) => {
    if (method === "PUT") node.revision = 5;
  };
  await assert.rejects(
    rollOut(f.api, NEW, ["nod_00000000000000000000"], options()),
    { message: /: 409 conflict: changed$/ },
  );
  assert.equal(f.keys.length, 1);
  assert.equal(node.own, null);
});

test("a region that changes while its nodes are checked is not given the release", async () => {
  const f = fleet([await release(oldId), await release(newId)], ["5"]);
  await rollOut(f.api, NEW, ["nod_00000000000000000000"], options());
  f.net.arrives = (method, path) => {
    if (method === "GET" && path === "/v1/nodes") f.region.revision = 9;
  };
  await assert.rejects(
    follow(f.api, NEW, "eu-test", () => {}),
    /409 conflict/,
  );
  assert.equal(f.region.release, oldId);
  assert.equal(f.nodes.get("nod_00000000000000000000")!.own, newId);
});

test("nothing is assigned when a node has no release for its packages, or the release would restart what the operator did not allow", async () => {
  const none = fleet(
    [await release(oldId), await release(newId, { lock: "6" })],
    ["6", "5"],
  );
  await assert.rejects(
    rollOut(
      none.api,
      NEW,
      ["nod_00000000000000000000", "nod_11111111111111111111"],
      options(),
    ),
    /nod_11111111111111111111 runs kernel 6\.12\.5\+deb13-amd64 .*no registered release with them: sha-bbbbbbbbbbbb/,
  );
  assert.deepEqual(none.puts, []);
  const gateway = fleet(
    [await release(oldId), await release(newId, { gateway: "9" })],
    ["5"],
  );
  await assert.rejects(
    rollOut(gateway.api, NEW, ["nod_00000000000000000000"], options()),
    /--allow-gateway-change/,
  );
  await rollOut(
    gateway.api,
    NEW,
    ["nod_00000000000000000000"],
    options({ allowGatewayChange: true }),
  );
  const tunnel = unit(
    "/usr/lib/systemd/system/pgcf-cloudflared.service",
    "7",
    "restart_unit:pgcf-cloudflared.service",
  );
  const units = fleet(
    [await release(oldId), await release(newId, { files: [sysctl, tunnel] })],
    ["5"],
  );
  await assert.rejects(
    rollOut(units.api, NEW, ["nod_00000000000000000000"], options()),
    /would restart pgcf-cloudflared\.service/,
  );
  assert.deepEqual(units.puts, []);
  await rollOut(
    units.api,
    NEW,
    ["nod_00000000000000000000"],
    options({ allowUnitRestarts: true }),
  );
  assert.equal(units.nodes.get("nod_00000000000000000000")!.runs, newId);
});

test("a region follows only when every node of it runs the commit's software, and the way back is a rollout of the commit before", async () => {
  const f = fleet([await release(oldId), await release(newId)], ["5", "5"]);
  await rollOut(f.api, NEW, ["nod_00000000000000000000"], options());
  await assert.rejects(
    follow(f.api, NEW, "eu-test", () => {}),
    /nod_11111111111111111111 runs sha-aaaaaaaaaaaa, not the commit's software/,
  );
  assert.equal(f.region.release, oldId);
  await rollOut(f.api, OLD, ["nod_00000000000000000000"], options());
  assert.equal(f.nodes.get("nod_00000000000000000000")!.runs, oldId);
});

test("a refusal of the API is shown without the key, and only https is spoken to", async () => {
  const api = client(
    { apiUrl: "https://api.example.org", apiKey: "pgcf_sk_secret" },
    async () =>
      Response.json(
        { error: { code: "forbidden", message: "no" } },
        { status: 403 },
      ),
  );
  await assert.rejects(
    rollOut(api, NEW, ["nod_00000000000000000000"], options()),
    {
      message:
        "GET /v1/nodes/nod_00000000000000000000/release-assignment: 403 forbidden: no",
    },
  );
  assert.throws(
    () => client({ apiUrl: "http://api.example.org", apiKey: "k" }),
    /https/,
  );
});
