// SPDX-License-Identifier: Apache-2.0
import { env } from "cloudflare:workers";
import { createExecutionContext } from "cloudflare:test";
import { newDatabaseId, newNodeId, newOperationId } from "@pgcf/contracts";
import {
  parseRouteKeyring,
  REPLICATION_GRANT_HEADER,
  signReplicationGrant,
} from "@pgcf/contracts/route-token-core";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Env } from "../src/env.ts";
import worker from "../src/index.ts";

const testEnv = env as unknown as Env & { GATEWAY: Fetcher };
const bindings = {
  ...testEnv,
  ACCESS_CLIENT_ID: "test-id",
  ACCESS_CLIENT_SECRET: "test-secret",
} as Env;
const gateway = `https://${["gateway", "invalid"].join(".")}`;
const observed = async () =>
  (await (await testEnv.GATEWAY.fetch(`${gateway}/stats`)).json()) as {
    path: string;
    headers: Record<string, string>;
    bytes: number[];
  }[];
const grant = (now?: number) =>
  signReplicationGrant({
    keyring: parseRouteKeyring(testEnv.ROUTE_MASTER_KEYS),
    region: "eu-test",
    db: newDatabaseId(),
    node: newNodeId(),
    gateway: `${gateway}/pg`,
    standby: newNodeId(),
    operation: newOperationId(),
    storageGeneration: 1,
    ...(now === undefined ? {} : { now }),
  });
const open = (token: string, used = bindings) =>
  worker.fetch(
    new Request(`https://${["edge", "invalid"].join(".")}/replication`, {
      headers: { Upgrade: "websocket", [REPLICATION_GRANT_HEADER]: token },
    }),
    used,
    createExecutionContext(),
  );

let logs: ReturnType<typeof vi.spyOn>;
beforeEach(async () => {
  logs = vi.spyOn(console, "log").mockImplementation(() => {});
  await testEnv.GATEWAY.fetch(`${gateway}/reset`);
});
afterEach(() => vi.restoreAllMocks());

it("carries a standby's stream to the gateway its grant names, behind Access", async () => {
  const token = await grant();
  const response = await open(token);
  expect(response.status).toBe(101);
  const socket = response.webSocket!;
  socket.accept();
  socket.send(new Uint8Array([1, 2, 3]));
  await expect
    .poll(async () => (await observed())[0]?.bytes)
    .toEqual([1, 2, 3]);
  const [stream] = await observed();
  expect(stream!.path).toBe("/replication");
  expect(stream!.headers[REPLICATION_GRANT_HEADER]).toBe(token);
  expect(stream!.headers["cf-access-client-id"]).toBe("test-id");
  expect(JSON.stringify(logs.mock.calls)).not.toContain(token);
  socket.close(1000);
});

it("sends nothing for a grant that is altered or over, or without the Access token", async () => {
  const token = await grant();
  const [prefix, payload, signature] = token.split(".") as [
    string,
    string,
    string,
  ];
  const claims = JSON.parse(atob(payload)) as object;
  const elsewhere = btoa(
    JSON.stringify({ ...claims, gw: "https://attacker.invalid" }),
  ).replace(/=+$/, "");
  for (const refused of [
    "",
    `${prefix}.${elsewhere}.${signature}`,
    await grant(Date.now() - 2 * 86_400_000),
  ])
    expect((await open(refused)).status).toBe(401);
  expect(logs).not.toHaveBeenCalled();
  expect((await open(token, testEnv)).status).toBe(503);
  expect(await observed()).toHaveLength(0);
});
