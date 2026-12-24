// SPDX-License-Identifier: Apache-2.0
// Rolls the software of a commit out to installed nodes, one at a time, without a reboot (ULTRA plan
// 9.3; docs/operations/recovery.md, "Software releases").
//
//   node scripts/operations/rollout-release.ts plan   --commit SHA [--node ID]...
//   node scripts/operations/rollout-release.ts apply  --commit SHA --node ID [--node ID]...
//     [--allow-gateway-change] [--allow-unit-restarts] [--timeout-seconds N] [--hold-seconds N]
//   node scripts/operations/rollout-release.ts follow --commit SHA --region ID
//
//   plan    reads only: for each node, the registered release of the commit whose kernel and
//           packages are the ones the node runs, and what the change does on it.
//   apply   gives each node that release, in the order given, and waits until it runs it, has its
//           host files, and has done so for the hold time on the boot, the kernel and the packages
//           it had. A node that does not is given its former release again, and no other node is
//           touched. The default times are 600 s to converge and 60 s to hold.
//   follow  makes the commit's release of the next image the region's own, once every node of the
//           region runs the commit's software: what a node that is installed from now on runs. The
//           nodes that were given that same release follow the region again; a node on another
//           package lock keeps its own release until its maintenance cycle.
//
// A release with another gateway needs --allow-gateway-change. An agent from this change on lets
// the gateway serve its sessions and restarts it when there are none; the one before it restarted
// the gateway at once, which ends every session. A release with a changed host file that restarts
// a unit needs --allow-unit-restarts: the unit restarts at once.
//
// Credentials come from PGCF_API_URL and PGCF_API_KEY (an administrator key), in memory only.
import { randomUUID } from "node:crypto";
import { parseArgs } from "node:util";
import { NodeInventory } from "../../packages/contracts/src/node-inventory.ts";
import {
  FleetNodeReleaseAssignment,
  FleetRegionReleaseStatus,
  FleetRelease,
  commitReleaseId,
  type FleetNodeReleaseUpdate,
  type FleetRegionReleaseUpdate,
} from "../../packages/contracts/src/releases.ts";
import { apiCredentials } from "./register-node-image.ts";

type Fetch = (url: URL, init: RequestInit) => Promise<Response>;
interface Schema<T> {
  parse(value: unknown): T;
}
export interface Client {
  call<T>(schema: Schema<T>, path: string, put?: object): Promise<T>;
}
/** The management API with an administrator key, which no error names. */
export function client(
  api: { apiUrl: string; apiKey: string },
  fetchImpl: Fetch = fetch,
): Client {
  const origin = new URL(api.apiUrl);
  if (origin.protocol !== "https:")
    throw new Error("PGCF_API_URL must be an https URL");
  return {
    async call(schema, path, put) {
      const response = await fetchImpl(new URL(path, origin), {
        method: put ? "PUT" : "GET",
        headers: {
          authorization: `Bearer ${api.apiKey}`,
          ...(put
            ? {
                "content-type": "application/json",
                "idempotency-key": randomUUID(),
              }
            : {}),
        },
        ...(put ? { body: JSON.stringify(put) } : {}),
        signal: AbortSignal.timeout(30_000),
      });
      const body: unknown = await response.json().catch(() => null);
      if (!response.ok) {
        const error = (
          body as { error?: { code?: string; message?: string } } | null
        )?.error;
        throw new Error(
          `${put ? "PUT" : "GET"} ${path}: ${response.status} ${error?.code ?? "error"}: ${error?.message ?? "no message"}`,
        );
      }
      return schema.parse(body);
    },
  };
}
const Page: Schema<{ data: unknown[]; next_cursor: string | null }> = {
  parse(value) {
    const page = value as { data?: unknown; next_cursor?: unknown } | null;
    if (
      !Array.isArray(page?.data) ||
      (page.next_cursor !== null && typeof page.next_cursor !== "string")
    )
      throw new Error("the API answered with something that is no list");
    return { data: page.data, next_cursor: page.next_cursor };
  },
};
async function all<T>(
  api: Client,
  item: Schema<T>,
  path: string,
): Promise<T[]> {
  const items: T[] = [];
  let cursor: string | null = null;
  do {
    const query: string = cursor
      ? `?limit=100&cursor=${encodeURIComponent(cursor)}`
      : "?limit=100";
    const page = await api.call(Page, `${path}${query}`);
    items.push(...page.data.map((value) => item.parse(value)));
    cursor = page.next_cursor;
  } while (cursor !== null);
  return items;
}
const releasesOf = async (api: Client, commit: string) => {
  const main = commitReleaseId(commit);
  return (await all(api, FleetRelease, "/v1/fleet/releases")).filter(
    ({ id }) => id === main || id.startsWith(`${main}-os-`),
  );
};
const readNode = (api: Client, id: string) =>
  api.call(NodeInventory, `/v1/nodes/${encodeURIComponent(id)}`);
const readAssignment = (api: Client, id: string) =>
  api.call(
    FleetNodeReleaseAssignment,
    `/v1/nodes/${encodeURIComponent(id)}/release-assignment`,
  );

/** What a node must be before its software changes: what a failed rollout would be told from. */
function unhealthy(node: NodeInventory): string | null {
  if (node.lost_at) return "is lost";
  if (!node.node_uid || !node.os) return "has never reported";
  if (!node.ready) return "is not ready";
  if (node.release.state !== "converged")
    return `does not run its release (${node.release.state})`;
  return null;
}
export interface Change {
  node: string;
  from: string;
  to: string;
  /** The node runs the release already. */
  none: boolean;
  gateway: boolean;
  /** The units the release's changed host files restart at once. */
  units: string[];
  /** The files of the present release that the new one no longer has. */
  removed: string[];
}
/**
 * The release of the commit for one node: the one whose kernel and packages the node runs. The
 * difference is taken from the release the node reports, which is the software it has.
 */
export function change(
  node: NodeInventory,
  releases: readonly FleetRelease[],
  present: FleetRelease,
): Change {
  const problem = unhealthy(node);
  if (problem) throw new Error(`${node.id} ${problem}`);
  const target = releases.find(
    ({ spec }) =>
      spec.os.kernel_release === node.os!.kernel_release &&
      spec.os.packages_sha256 === node.os!.packages_sha256,
  );
  if (!target)
    throw new Error(
      `${node.id} runs kernel ${node.os!.kernel_release} with packages ${node.os!.packages_sha256.slice(0, 12)}, and the commit has no registered release with them: ${releases.map(({ id }) => id).join(", ") || "none is registered"}. Retain the node's package lock (infra/node-image/retained-locks) or give the node its maintenance cycle first`,
    );
  const held = new Map(
      present.spec.os.host_files.map((file) => [
        file.path,
        JSON.stringify(file),
      ]),
    ),
    next = new Set(target.spec.os.host_files.map((file) => file.path));
  const units = target.spec.os.host_files
    .filter((file) => held.get(file.path) !== JSON.stringify(file))
    .flatMap(({ apply }) =>
      apply.startsWith("restart_unit:")
        ? [apply.slice("restart_unit:".length)]
        : [],
    );
  return {
    node: node.id,
    from: present.id,
    to: target.id,
    none: present.id === target.id,
    gateway:
      present.spec.binaries["pgcf-native-gateway"].sha256 !==
      target.spec.binaries["pgcf-native-gateway"].sha256,
    units: [...new Set(units)].sort(),
    removed: [...held.keys()].filter((path) => !next.has(path)).sort(),
  };
}
async function changeOf(api: Client, commit: string, id: string) {
  const node = await readNode(api, id);
  const observed = node.release.observed_release_id;
  if (!observed) throw new Error(`${id} has never reported a release`);
  const present = await api.call(
    FleetRelease,
    `/v1/fleet/releases/${encodeURIComponent(observed)}`,
  );
  return { node, change: change(node, await releasesOf(api, commit), present) };
}
const describe = (c: Change) =>
  `${c.node}: ${c.from} -> ${c.to}${
    c.none
      ? ", which it runs"
      : `; kernel and packages stay; the agent restarts; ${
          c.gateway
            ? "ANOTHER GATEWAY, which takes over when no session is open"
            : "the gateway stays"
        }; ${c.units.length > 0 ? `RESTARTS ${c.units.join(", ")}` : "no unit restarts"}${
          c.removed.length > 0 ? `; removes ${c.removed.join(", ")}` : ""
        }`
  }`;

export interface RolloutOptions {
  allowGatewayChange: boolean;
  allowUnitRestarts: boolean;
  timeoutMs: number;
  holdMs: number;
  pollMs: number;
  log: (line: string) => void;
}
/** Why the node is not (or no longer) what it was before, on the release; `null` once it is. */
function differs(
  before: NodeInventory,
  now: NodeInventory,
  release: string,
): { reason: string; final: boolean } | null {
  const [was, is] = [before.os!, now.os];
  if (now.node_uid !== before.node_uid)
    return { reason: "is another machine", final: true };
  if (is && is.boot_id !== was.boot_id)
    return { reason: "has rebooted", final: true };
  if (
    is &&
    (is.kernel_release !== was.kernel_release ||
      is.packages_sha256 !== was.packages_sha256)
  )
    return { reason: "has another kernel or other packages", final: true };
  if (
    now.release.observed_release_id !== release ||
    now.release.state !== "converged"
  )
    return { reason: `is ${now.release.state}`, final: false };
  if (now.os_converged !== true)
    return { reason: "lacks host files of the release", final: false };
  if (!now.ready) return { reason: "is not ready", final: false };
  return null;
}
/** Waits until the node runs `release` and has done so for the hold time. */
async function settled(
  api: Client,
  before: NodeInventory,
  release: string,
  options: RolloutOptions,
): Promise<void> {
  const deadline = Date.now() + options.timeoutMs;
  let since: number | null = null,
    reason = "has not reported";
  for (;;) {
    // One answer that fails (a deploy, the network) says nothing about the node.
    const now = await readNode(api, before.id).catch(() => null);
    const wrong = now
      ? differs(before, now, release)
      : { reason: "cannot be read", final: false };
    if (wrong) {
      if (wrong.final) throw new Error(`${before.id} ${wrong.reason}`);
      // A link that is reconnecting is told from a node that lost the release by the deadline.
      ({ reason } = wrong);
      since = null;
    } else {
      since ??= Date.now();
      if (Date.now() - since >= options.holdMs) return;
    }
    if (since === null && Date.now() >= deadline)
      throw new Error(`${before.id} ${reason} after ${options.timeoutMs} ms`);
    await new Promise((resolve) => setTimeout(resolve, options.pollMs));
  }
}
const assign = (api: Client, id: string, update: FleetNodeReleaseUpdate) =>
  api.call(
    FleetNodeReleaseAssignment,
    `/v1/nodes/${encodeURIComponent(id)}/release-assignment`,
    update,
  );

/** Rolls the commit out to the nodes, one after the other; the first that fails ends it. */
export async function rollOut(
  api: Client,
  commit: string,
  nodes: readonly string[],
  options: RolloutOptions,
): Promise<void> {
  // Every node is checked before the first one changes.
  for (const id of nodes) {
    const { change } = await changeOf(api, commit, id);
    options.log(describe(change));
    if (change.gateway && !options.allowGatewayChange)
      throw new Error(
        `${id} would get another gateway: state --allow-gateway-change once its agent defers the switch to a moment without sessions`,
      );
    if (change.units.length > 0 && !options.allowUnitRestarts)
      throw new Error(
        `${id} would restart ${change.units.join(", ")}: state --allow-unit-restarts, or leave it to a maintenance cycle`,
      );
  }
  for (const id of nodes) {
    const { node, change } = await changeOf(api, commit, id);
    if (change.none) {
      options.log(`${id} runs ${change.to} already`);
      continue;
    }
    const former = await readAssignment(api, id);
    const assigned = await assign(api, id, {
      expected_node_uid: node.node_uid!,
      expected_revision: former.revision,
      release_id: change.to,
    });
    options.log(`${id} was given ${change.to}`);
    try {
      await settled(api, node, change.to, options);
    } catch (error) {
      const failure = error instanceof Error ? error.message : "failed";
      options.log(`${failure}: ${id} is given its former release again`);
      try {
        await assign(api, id, {
          expected_node_uid: node.node_uid!,
          expected_revision: assigned.revision,
          release_id: former.release_id,
        });
        // The way back is told from what the node is now: it may have failed by a reboot.
        const now = await readNode(api, id);
        await settled(api, now.os ? now : node, change.from, {
          ...options,
          holdMs: 0,
        });
      } catch (again) {
        throw new Error(
          `${failure}. The way back failed too: ${again instanceof Error ? again.message : "failed"}`,
          { cause: again },
        );
      }
      throw new Error(`${failure}. ${id} runs ${change.from} again`, {
        cause: error,
      });
    }
    options.log(
      `${id} runs ${change.to} on the boot, kernel and packages it had`,
    );
  }
}

/** Makes the commit's release of the next image the region's, and lets its nodes follow it. */
export async function follow(
  api: Client,
  commit: string,
  region: string,
  log: (line: string) => void,
): Promise<void> {
  const target = commitReleaseId(commit);
  const nodes = (await all(api, NodeInventory, "/v1/nodes")).filter(
    (node) => node.region_id === region && !node.lost_at && node.node_uid,
  );
  const ids = new Set((await releasesOf(api, commit)).map(({ id }) => id));
  if (!ids.has(target)) throw new Error(`${target} is not registered`);
  for (const node of nodes) {
    const problem = unhealthy(node);
    if (problem) throw new Error(`${node.id} ${problem}`);
    if (!ids.has(node.release.observed_release_id!))
      throw new Error(
        `${node.id} runs ${node.release.observed_release_id}, not the commit's software: roll it out first`,
      );
  }
  const path = `/v1/regions/${encodeURIComponent(region)}/release`;
  const status = await api.call(FleetRegionReleaseStatus, path);
  if (status.desired_release_id !== target) {
    const update: FleetRegionReleaseUpdate = {
      expected_revision: status.revision,
      release_id: target,
    };
    await api.call(FleetRegionReleaseStatus, path, update);
  }
  log(`${region} has ${target}`);
  for (const node of nodes) {
    const own = await readAssignment(api, node.id);
    if (own.release_id !== target) {
      if (own.release_id !== null)
        log(`${node.id} keeps ${own.release_id} until its maintenance cycle`);
      continue;
    }
    await assign(api, node.id, {
      expected_node_uid: node.node_uid!,
      expected_revision: own.revision,
      release_id: null,
    });
    log(`${node.id} follows its region`);
  }
}

function seconds(value: string | undefined, fallback: number): number {
  const number = value === undefined ? fallback : Number(value);
  if (!Number.isInteger(number) || number < 0 || number > 7200)
    throw new Error("a time is a whole number of seconds up to 7200");
  return number * 1000;
}
async function main(
  argv: string[],
  environment: Record<string, string | undefined>,
) {
  const {
    positionals: [command, ...rest],
    values,
  } = parseArgs({
    args: argv,
    allowPositionals: true,
    options: {
      commit: { type: "string" },
      node: { type: "string", multiple: true, default: [] },
      region: { type: "string" },
      "allow-gateway-change": { type: "boolean", default: false },
      "allow-unit-restarts": { type: "boolean", default: false },
      "timeout-seconds": { type: "string" },
      "hold-seconds": { type: "string" },
    },
  });
  const { commit, node: nodes, region } = values;
  const log = (line: string) => console.log(line);
  if (rest.length === 0 && commit && new Set(nodes).size === nodes.length) {
    const api = client(apiCredentials(environment));
    if (command === "plan" && !region) {
      const targets =
        nodes.length > 0
          ? nodes
          : (await all(api, NodeInventory, "/v1/nodes"))
              .filter((node) => !node.lost_at && node.node_uid)
              .map(({ id }) => id);
      let failed = false;
      for (const id of targets)
        try {
          log(describe((await changeOf(api, commit, id)).change));
        } catch (error) {
          failed = true;
          console.error(error instanceof Error ? error.message : "failed");
        }
      if (failed) process.exitCode = 1;
      return;
    }
    if (command === "apply" && !region && nodes.length > 0)
      return rollOut(api, commit, nodes, {
        allowGatewayChange: values["allow-gateway-change"],
        allowUnitRestarts: values["allow-unit-restarts"],
        timeoutMs: seconds(values["timeout-seconds"], 600),
        holdMs: seconds(values["hold-seconds"], 60),
        pollMs: 5000,
        log,
      });
    if (command === "follow" && region && nodes.length === 0)
      return follow(api, commit, region, log);
  }
  throw new Error(
    "usage: rollout-release.ts plan --commit SHA [--node ID]... | apply --commit SHA --node ID [--node ID]... [--allow-gateway-change] [--allow-unit-restarts] [--timeout-seconds N] [--hold-seconds N] | follow --commit SHA --region ID",
  );
}

if (import.meta.main) {
  main(process.argv.slice(2), process.env).catch((error: unknown) => {
    console.error(error instanceof Error ? error.message : "failed");
    process.exitCode = 1;
  });
}
