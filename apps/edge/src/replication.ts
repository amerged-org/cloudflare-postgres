// SPDX-License-Identifier: Apache-2.0
// The stream of a standby to its primary on another node. The standby's agent presents the grant
// the API signed; the Edge checks it and that it names the signing node's own gateway, adds the
// Access token a node does not hold, and attaches the primary's gateway, which checks the grant
// again against its agent's table.
import { nodeGatewayHost } from "@pgcf/contracts/ids-core";
import {
  parseRouteKeyring,
  REPLICATION_GRANT_HEADER,
  REPLICATION_PATH,
  verifyReplicationGrant,
} from "@pgcf/contracts/route-token-core";
import type { Env } from "./env.ts";
import { GatewayConfigError, GatewayRefusal, openGateway } from "./gateway.ts";

/** How long the primary's gateway may take to answer the upgrade. */
const OPEN_DEADLINE_MS = 10_000;

export async function serveReplication(
  request: Request,
  env: Env,
): Promise<Response> {
  if (
    request.method !== "GET" ||
    request.headers.get("Upgrade")?.toLowerCase() !== "websocket"
  )
    return new Response("WebSocket upgrade required", { status: 426 });
  const grant = request.headers.get(REPLICATION_GRANT_HEADER);
  const claims = await verifyReplicationGrant(
    grant,
    parseRouteKeyring(env.ROUTE_MASTER_KEYS),
  );
  // Nothing is logged for a caller without a grant: anyone can reach this path.
  if (claims === null || grant === null)
    return Response.json({ error: "replication_denied" }, { status: 401 });
  const started = Date.now();
  const line: Record<string, unknown> = {
    event: "replication_stream",
    database_id: claims.db,
    region_id: claims.rg,
    primary: claims.node,
    standby: claims.standby,
    operation: claims.op,
    outcome: "accepted",
  };
  // The bound ends with the upgrade: a signal that fired later would end the stream.
  const opening = new AbortController();
  const bound = setTimeout(() => opening.abort(), OPEN_DEADLINE_MS);
  try {
    const gateway = new URL(REPLICATION_PATH, claims.gw);
    // A node holds the key its grants are signed with, so `gw` alone could name any host.
    if (
      env.NODE_GATEWAY_DOMAIN === undefined ||
      gateway.host !== nodeGatewayHost(claims.node, env.NODE_GATEWAY_DOMAIN)
    )
      throw new GatewayConfigError("gateway_host_not_of_node");
    const socket = await openGateway(
      {
        id: claims.rg,
        gateway_url: gateway.href,
        gateway_binding: null,
      },
      { [REPLICATION_GRANT_HEADER]: grant },
      env,
      opening.signal,
    );
    // Unopened, as for a client connection: the runtime carries the stream.
    return new Response(null, { status: 101, webSocket: socket });
  } catch (error) {
    line.outcome = "gateway_unavailable";
    if (error instanceof GatewayRefusal) {
      line.gateway_status = error.status;
      if (error.code !== undefined) line.gateway_error = error.code;
    } else if (error instanceof GatewayConfigError)
      line.config_error = error.code;
    return Response.json({ error: "gateway_unavailable" }, { status: 503 });
  } finally {
    clearTimeout(bound);
    console.log(
      JSON.stringify({ ...line, gateway_connect_ms: Date.now() - started }),
    );
  }
}
