// SPDX-License-Identifier: Apache-2.0
import type { DatabaseWakeAdmission } from "@pgcf/contracts/database-admission";
export type { DatabaseWakeAdmission } from "@pgcf/contracts/database-admission";

export interface DatabaseActorNamespace {
  idFromName(name: string): DurableObjectId;
  get(
    id: DurableObjectId,
    options?: DurableObjectNamespaceGetDurableObjectOptions,
  ): {
    admitWake(
      databaseId: string,
      user: string,
      options: { deadline: number; waiterId: string },
    ): Promise<DatabaseWakeAdmission>;
    cancelWakeWaiter(databaseId: string, waiterId: string): Promise<boolean>;
  };
}

export interface Env {
  readonly DATABASE_ACTOR: DatabaseActorNamespace;
  /** Every route of one source network together, whatever database it names (`admission.ts`). */
  readonly SOURCE_RATE_LIMITER: RateLimit;
  readonly CONNECTION_RATE_LIMITER: RateLimit;
  /** Callers on a service binding (no CF-Connecting-IP), per database and role. */
  readonly BINDING_CONNECTION_RATE_LIMITER: RateLimit;
  readonly DATABASE_CONNECTION_RATE_LIMITER: RateLimit;
  readonly ROUTE_MASTER_KEYS: string;
  /**
   * The Cloudflare Access service token that the Edge presents to a gateway on the public network:
   * both secrets, which a public gateway requires. A gateway on a service binding does not go
   * through Access.
   */
  readonly ACCESS_CLIENT_ID?: string;
  readonly ACCESS_CLIENT_SECRET?: string;
  /**
   * The API Worker's NODE_GATEWAY_DOMAIN. A standby's stream goes only to the signing node's own
   * gateway under it; without it the Edge carries no stream.
   */
  readonly NODE_GATEWAY_DOMAIN?: string;
  /** Where the API creates DatabaseActor objects, e.g. "weur"; the Edge passes the same hint. */
  readonly DATABASE_ACTOR_LOCATION_HINT?: string;
  readonly [binding: string]: unknown;
}
