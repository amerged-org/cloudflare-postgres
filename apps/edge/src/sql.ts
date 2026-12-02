// SPDX-License-Identifier: Apache-2.0
/**
 * HTTP SQL: `POST /sql` in the wire format of the Neon serverless driver's HTTP query mode
 * (`neon()`, `transaction()`). Each request is admitted as a WebSocket connection is admitted (the
 * same limiters, in buckets of their own, and the DatabaseActor's admission), signed a route and
 * forwarded once to the region's gateway, which runs it on a pooled PostgreSQL session
 * (`apps/native-gateway/src/sql.rs`). The limiters come first, from the headers alone, so that
 * a client over its budget costs no body read, no parsing and no validation; the Actor's admission
 * and the route follow the understood body (a route token lives 30 s, a slow upload must not
 * outlive it). The Edge never retries a forwarded request: from the send on, every failure (a
 * gateway that does not answer, an answer that does not come from the gateway or cannot be read)
 * is reported as an unknown outcome (08007), and 08006 is only ever a refusal before the send.
 *
 * A request may carry `Pgcf-Start-Within-Ms`, how long it may take until its statements are
 * sent to PostgreSQL. The Edge takes off its own time, refuses a request whose deadline has passed
 * before the send (57P03) and forwards what is left in the same header; the gateway holds the rest
 * of it through the wake, its queue and the login.
 *
 * The password of the connection string goes to the gateway in the request body only; it is
 * never logged, and neither are statements or parameters.
 */
import {
  CONNECTION_REFUSALS,
  refusalMessage,
  type ConnectionRefusalReason,
} from "@pgcf/contracts/connection-refusals";
import { refusalCode } from "@pgcf/contracts/edge-policy";
import {
  MAX_SQL_REQUEST_BYTES,
  START_WITHIN_HEADER,
  SqlFailure,
  authenticationFailed,
  connection,
  decodeBody,
  forwardBody,
  invalid,
  isObject,
  startWithin,
  statements,
  transaction,
  unknownOutcome,
  type Connection,
} from "@pgcf/contracts/edge-sql";
import { ROUTE_TOKEN_HEADER } from "@pgcf/contracts/route-token-core";
import {
  AdmissionFailure,
  admitRoute,
  bounded,
  callerNetwork,
  edgeShare,
  limitRoute,
  nextIsolateRequest,
  type AdmissionTimings,
} from "./admission.ts";
import type { Env } from "./env.ts";
import {
  accessHeaders,
  GatewayConfigError,
  readRefusal,
  type GatewayRegion,
} from "./gateway.ts";

/** Milliseconds of each stage that ran, logged with the request. */
interface Timings extends AdmissionTimings {
  /** Reading and understanding the body: a client that uploads slowly shows here, not in edge_ms. */
  body_ms?: number;
  /** The statements of the request, counted and never logged. */
  statements?: number;
  /** The gateway's answer, from the send to its response head. */
  gateway_ms?: number;
  gateway_status?: number;
  /** The error code of a gateway's refusal (`{"error": …}`), when it sent one. */
  gateway_error?: string;
  /** A configuration that kept the Edge from reaching the gateway: its name, never a value. */
  config_error?: string;
}

/** HTTP requests count in buckets of their own, so queries never take WebSocket handshakes. */
const SCOPE = ["sql"] as const;

/** A refusal of the HTTP answer with its closed reason; see `CONNECTION_REFUSALS`. */
function refused(reason: ConnectionRefusalReason): SqlFailure {
  return new SqlFailure(
    CONNECTION_REFUSALS[reason].sqlstate,
    refusalMessage(reason),
  );
}

/** An admission's refusal as the HTTP answer: a decoy is a refused password. */
function refusedAs(error: unknown): never {
  if (!(error instanceof AdmissionFailure)) throw error;
  throw error.decoy
    ? authenticationFailed()
    : new SqlFailure(error.sqlstate, error.message);
}

function json(body: unknown, status: number): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": "application/json",
      "Cache-Control": "no-store",
    },
  });
}

/** The body, read up to the gateway's bound. */
async function readBody(request: Request): Promise<string> {
  const tooLarge = () => new SqlFailure("54000", "request is too large");
  const declared = request.headers.get("Content-Length");
  if (declared !== null && Number(declared) > MAX_SQL_REQUEST_BYTES)
    throw tooLarge();
  if (request.body === null) throw invalid();
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > MAX_SQL_REQUEST_BYTES) {
      await reader.cancel();
      throw tooLarge();
    }
    chunks.push(value);
  }
  const bytes = new Uint8Array(size);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return decodeBody(bytes);
}

/**
 * Sends the request to the gateway once and passes its answer through. `startWithin` is the
 * request's start deadline in milliseconds and `arrived` the time it reached the Edge: the gateway
 * gets what is left of the deadline, and a request whose deadline has passed is refused before the
 * send. From the send on, every failure is an unknown outcome (08007), never a refusal before the
 * send (08006): the gateway may have run the statements.
 */
async function forward(
  region: GatewayRegion,
  token: string,
  body: string,
  env: Env,
  signal: AbortSignal,
  timings: Timings,
  startWithin: number | undefined,
  arrived: number,
): Promise<Response> {
  const url = new URL(region.gateway_url);
  if (
    !["http:", "https:"].includes(url.protocol) ||
    (region.gateway_binding === null && url.protocol !== "https:") ||
    url.username ||
    url.password
  )
    throw refused("gateway_unavailable");
  url.pathname = "/sql";
  let send: (request: Request) => Promise<Response> = (request) =>
    fetch(request);
  if (region.gateway_binding !== null) {
    // Only an explicit configured service binding may bypass global fetch.
    const binding = env[region.gateway_binding];
    if (
      typeof binding !== "object" ||
      binding === null ||
      !("fetch" in binding) ||
      typeof binding.fetch !== "function"
    )
      throw refused("gateway_unavailable");
    send = (request) => (binding as Fetcher).fetch(request);
  }
  // Built before the send: a request that cannot be built was never sent, so it is no unknown
  // outcome.
  let gatewayRequest: Request;
  const remaining =
    startWithin === undefined
      ? undefined
      : startWithin - (Date.now() - arrived);
  if (remaining !== undefined && remaining < 1) throw refused("deadline");
  try {
    gatewayRequest = new Request(url, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        [ROUTE_TOKEN_HEADER]: token,
        ...(remaining === undefined
          ? {}
          : { [START_WITHIN_HEADER]: String(remaining) }),
        ...accessHeaders(region, env),
      },
      body,
      redirect: "manual",
      signal,
    });
  } catch (error) {
    if (error instanceof GatewayConfigError) timings.config_error = error.code;
    throw refused("gateway_unavailable");
  }
  const started = Date.now();
  let response: Response;
  try {
    response = await send(gatewayRequest);
  } catch {
    throw unknownOutcome();
  } finally {
    timings.gateway_ms = Date.now() - started;
  }
  try {
    timings.gateway_status = response.status;
    const typed = response.headers
      .get("Content-Type")
      ?.startsWith("application/json");
    if (response.status === 200 && typed)
      return new Response(response.body, {
        status: 200,
        headers: {
          "Content-Type": "application/json",
          "Cache-Control": "no-store",
        },
      });
    if (response.status === 400 && typed) {
      const text = await response.text();
      let answer: unknown;
      try {
        answer = JSON.parse(text);
      } catch {
        answer = null;
      }
      if (isObject(answer) && typeof answer.code === "string")
        return new Response(text, {
          status: 400,
          headers: {
            "Content-Type": "application/json",
            "Cache-Control": "no-store",
          },
        });
      timings.gateway_error = refusalCode(text);
    } else {
      timings.gateway_error = await readRefusal(response);
    }
  } catch {
    // The answer could not be read to its end: the request was sent, so its outcome is unknown.
  }
  throw unknownOutcome();
}

export async function serveSql(
  request: Request,
  env: Env,
  ctx: ExecutionContext,
): Promise<Response> {
  const started = Date.now();
  const isolateRequests = nextIsolateRequest();
  const cid = crypto.randomUUID();
  const timings: Timings = {};
  let target: Connection | null = null;
  let region: string | null = null;
  let outcome = "accepted";
  try {
    if (request.method !== "POST") throw refused("method_not_allowed");
    const routed = (target = connection(request.headers));
    const characteristics = transaction(request.headers);
    const deadline = startWithin(request.headers);
    // Before the body is read, parsed or validated: a limited client is refused as it arrives.
    await limitRoute(request, env, routed, timings, SCOPE).catch(refusedAs);
    const bodyStarted = Date.now();
    let understood: ReturnType<typeof statements>;
    try {
      understood = statements(await readBody(request));
    } finally {
      timings.body_ms = Date.now() - bodyStarted;
    }
    const { queries, batch } = understood;
    timings.statements = queries.length;
    if (batch && queries.length === 0) return json({ results: [] }, 200);
    const body = forwardBody(routed.password, understood, characteristics);
    // The limiters have counted the request; the Actor's admission and the route are left.
    const admitted = await bounded(request, ctx, (signal, deadline) =>
      admitRoute(
        request,
        env,
        routed,
        cid,
        signal,
        deadline,
        ctx,
        timings,
        SCOPE,
        true,
      ),
    ).catch(refusedAs);
    region = admitted.region.id;
    return await forward(
      admitted.region,
      admitted.token,
      body,
      env,
      request.signal,
      timings,
      deadline,
      started,
    );
  } catch (error) {
    const failure =
      error instanceof SqlFailure ? error : refused("gateway_unavailable");
    outcome = failure.code;
    return json(
      {
        message: failure.message,
        code: failure.code,
        severity: failure.severity,
      },
      400,
    );
  } finally {
    const duration = Math.max(0, Date.now() - started);
    console.log(
      JSON.stringify({
        event: "sql_admission",
        cid,
        // The Cloudflare location that admitted the request; none on a service binding.
        colo: request.cf?.colo ?? null,
        // Whose limiter counted it: a service binding (no address) or a public caller.
        network: callerNetwork(request),
        database_id: target?.database ?? null,
        user: target?.user ?? null,
        region_id: region,
        // From the request's arrival to the response head: the body streams after it.
        duration_ms: duration,
        // The part of it that was the Edge's own: all but the client's upload and the gateway.
        edge_ms: edgeShare(duration, timings.body_ms, timings.gateway_ms),
        // The database requests this isolate has taken, this one included; 1 is its first.
        isolate_requests: isolateRequests,
        ...timings,
        outcome,
      }),
    );
  }
}
