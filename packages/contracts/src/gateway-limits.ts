// SPDX-License-Identifier: Apache-2.0
// The gateway's defaults, which it runs with when its environment names none: the node agent
// writes PGCF_GATEWAY_MEMORY_BYTES, PGCF_GATEWAY_RESERVE_BYTES, PGCF_GATEWAY_TOTAL_SESSIONS and
// PGCF_GATEWAY_HANDSHAKES from the node's memory and cores (`NodeSize::gateway_limits` in
// apps/node-agent/src/machine.rs), and none of them goes below the values here.
//
// The gateway's accounted buffer memory in all. A database within its guaranteed share may draw on
// all of it; beyond the share a database competes only for what is left after the reserve (96
// MiB), which one database can occupy alone. The reserve covers the guaranteed share of reserve /
// share = 32 databases at or below their share; beyond 32 the gateway logs it and a database at
// its share may be refused when the shared part is full.
export const DEFAULT_MEMORY_LIMIT_BYTES = 192 * 1024 * 1024;
export const DEFAULT_DATABASE_MEMORY_LIMIT_BYTES = 96 * 1024 * 1024;
export const DEFAULT_MEMORY_RESERVE_BYTES = 96 * 1024 * 1024;
// Twenty sessions of the smallest size class at 144 KiB each, with room for their frames.
export const DEFAULT_DATABASE_GUARANTEED_MEMORY_BYTES = 3 * 1024 * 1024;
export const MAX_PAYLOAD_BYTES = 32 * 1024 * 1024;
export const MAX_FRAME_BYTES = 64 * 1024;
export const MAX_STARTUP_BUFFER_BYTES = 64 * 1024;
export const DEFAULT_DATABASE_CONNECTION_LIMIT = 200;
export const DEFAULT_TOTAL_CONNECTION_LIMIT = 2_000;
export const MAX_ACTIVITY_RECORDS = 2000;
