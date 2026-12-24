# Native gateway

This Rust gateway runs on every node beside the node agent and carries the node's PostgreSQL
traffic: WebSocket connections and HTTP SQL from the Edge, through cloudflared (ULTRA plan 5.7).
Local protocol tests do not establish database, backup or restore acceptance; the ULTRA plan
records those.

## Configuration

`PGCF_REGION_ID`, `PGCF_NODE_ID`, the node's derived `PGCF_ROUTE_KEY`, `PGCF_GATEWAY_PORT`,
`PGCF_GATEWAY_MEMORY_BYTES`, `PGCF_GATEWAY_DATABASE_MEMORY_BYTES`, `PGCF_GATEWAY_RESERVE_BYTES`,
`PGCF_GATEWAY_GUARANTEED_BYTES` (the byte budgets, see Connections), `PGCF_GATEWAY_TOTAL_SESSIONS`
(the sessions of all databases, 1 to 24,000, default 2,000), `PGCF_GATEWAY_HANDSHAKES` (the
connections whose request is being read at once, 1 to 4,096, default 128),
`PGCF_GATEWAY_SQL_SESSIONS_PER_ROLE` (the PostgreSQL sessions of HTTP SQL per database and role, 1
to 32, default 4, see HTTP SQL) and `PGCF_AGENT_SOCKET`
(default `/run/pgcf/agent/gateway.sock`). The node agent writes the memory, reserve, total-session and
handshake variables from the node's memory and cores (`gateway_environment` in
`apps/node-agent/src/machine.rs`) into `gateway.env`, and the gateway reads them when it starts: a
node release installs its binaries and restarts the gateway before the new agent has rewritten the
file, so the derived values are live from the gateway's next restart after that (for example the
following release), not from the release that brings them. A variable that is not set keeps the
default above, and one that is set to anything but a plain number within its bounds stops the
gateway with a `gateway_limit_invalid` event that names the variable. The gateway listens on loopback only, for cloudflared. On a
node it serves the socket that `pgcf-gateway.socket` holds and passes to it as descriptor 3
(`LISTEN_PID`, `LISTEN_FDS`; a socket that is not on loopback is refused, and `PGCF_GATEWAY_PORT` is
not read); started by hand it binds `127.0.0.1:PGCF_GATEWAY_PORT` itself. It holds no provider credentials and no PostgreSQL credentials of its own.

## The agent's table

The gateway's writers are the node agent's table, which the agent sends over its local channel
(`PGCF_AGENT_SOCKET`; the messages are `pgcf_native_protocol::agent`, one JSON object per line).
Only the gateway's user may connect to that socket; the databases reach the agent on its separate
archive socket.

- The agent sends its whole table first and then every change. Each database names its generation
  and operation, its route revision, its mode (`running`, `quiesce`, `sleeping`, `retired`) and,
  while PostgreSQL runs, its unit: the Unix socket, the database's uid, the unit's main PID and the
  unit's invocation ID.
- A route is admitted only on a running unit, and only as a v6 route made for this node (its
  key is derived for the node, and the route names it) whose generation, route revision and
  instance (the unit's invocation ID) are the table's. The dial is the database's socket; the
  connection is kept only when the kernel's peer credentials are the unit's uid and main PID.
  Nothing is written to any other process, and a failed check logs the outcome `peer_mismatch`.
- The agent's `control` requests are `begin` (quiesce), `close` (close idle sessions with 1000
  "database sleeping") and `status`, each for a generation, answered with the session counts.
  `activity` answers the gateway's measurements of a database.
- Without the channel the gateway admits nothing new and releases no wake, and `/readyz` answers
  503; established sessions keep their unit, which only the agent stops. A database the next table
  leaves out, or the agent removes, closes its sessions. The agent's first message on every channel
  is its table.

## Connections

- Cloudflare signs single-use, short-lived route tokens for the node. The original StartupMessage
  and authentication bytes pass through unchanged; database and role must match the token before
  any byte reaches PostgreSQL. The dial begins with the admission, so it overlaps the client's own
  round trips.
- A connection or request is admitted on the database's running unit and keeps that admission for
  as long as the table shows the database running on that unit. An entry the agent publishes again
  for the same unit, such as the page that carries Cloudflare's claim of a wake moving the route
  revision, interrupts nothing, and a wake that was released is admitted under the revision of its
  release or a later one on every path that admits a ticket (a held connection, one routed at
  once, an HTTP request held or routed at once). Each calls `Gateway::admit_wake`; that is a
  convention, which the types do not enforce (`Gateway::admit` takes any `Route`), and a test per
  path pins it by landing the claim's entry between the path's two reads of the table. While a
  database quiesces, no client byte reaches PostgreSQL: it waits, and runs once the database runs
  again; an HTTP request that finds the database quiescing, asleep or retired before its first
  statement, also one that stops admitting between its dial check and the write of its
  StartupMessage, answers `57P03`: no statement reaches PostgreSQL, and before the StartupMessage
  nothing does. Quiescence includes partial WebSocket and PostgreSQL messages, authentication,
  outstanding queries, transactions and COPY. A unit that changes (another PID, socket or
  invocation ID) closes its sessions with 1012 and is never written to.
- Masked-frame lengths reserve memory before decoder allocation. Fragment and decoded-message
  charges remain owned until forwarding or closure. Startup buffering is bounded separately;
  ordinary messages support the existing 32 MiB limit and outbound frames are at most 64 KiB.
  Authenticated activity history preserves unknown/partial values and never invents zero usage.
- The table is the node's, and a tenant's PostgreSQL that stops reading its socket (a long
  statement while the client goes on sending) must not stop the other databases, so a write to
  PostgreSQL never holds the table while it waits for room in the socket. The table is asked
  under its read lock before a write's first bytes cross, and again after every wait for room;
  once the first bytes are in the socket the rest of that message follows outside the lock. The
  session is busy for as long, which is what the agent's quiesce waits for, so a published
  quiesce lets no new message begin to cross and no message is split. The write is bounded
  (`WRITE_BOUND`, 10 s) and a write that is not done by then ends its session or request. HTTP
  SQL writes its statements the same way.
- The accounted buffer memory is 192 MiB in all and at most 96 MiB for one database. 96 MiB of the
  total is a reserve. A database that stays within its guaranteed share (3 MiB: twenty 144-KiB
  sessions) may draw on the whole budget; beyond that share it competes only for the other 96 MiB.
  So databases that fill the shared part, for example with HTTP SQL answers that PostgreSQL has
  not finished (an answer's buffer is held until PostgreSQL ends the statement), cannot take a
  neighbour's guaranteed share. The price of keeping the total at 192 MiB is that the capacity
  above the shares of all databases together is 96 MiB, and one database can still occupy all of
  it (it equals the per-database cap): while that lasts, other databases' answers above their
  3 MiB share are refused; what is guaranteed is that sessions and frames within the share keep
  working. A refusal of an answer is `08007` for HTTP SQL (its statements were sent, so the
  outcome is unknown) with the outcome `memory_capacity`, and 503 `memory_capacity` for a
  WebSocket upgrade (429 when the database itself is at its limit). A refusal does not stall: a
  frame is charged twice its length plus 256 bytes and a refused charge closes the live
  connection, so a database that holds its 3 MiB share with many sessions (twenty use 2.8 MiB)
  can have a connection closed by its next large frame while the shared part is full.
- The guarantee holds while at most 32 databases that hold memory are at or below their share
  (the reserve divided by the share, 96 MiB / 3 MiB). Beyond that it degrades gracefully: a
  database at its share still draws on whatever is free, but can be refused when the shared part
  is full. Nothing else limits that number, so the gateway logs `memory_reserve_outgrown`
  (`holders_within_share`, `guaranteed_bytes`, `reserve_bytes`) when more than 32 databases are
  at or below their share and hold memory (a database above its share draws on the shared part
  and is not counted); the first line comes at once and a lasting stretch is logged again at the
  first growth of any database's memory after each minute (a release does not trigger the check). Under the `reserved` memory rule a 12 GB node holds about 37
  awake databases of 256 MiB, which is more than 32. The default rule, `measured`, does not cap
  the number of awake databases, so there the line can appear on a node with many small awake
  databases. To cover more databases, raise `PGCF_GATEWAY_MEMORY_BYTES` first and then
  `PGCF_GATEWAY_RESERVE_BYTES` by the same amount, 3 MiB for each database more (37 need a
  reserve of 111 MiB and a total of 207 MiB). Raising the reserve alone is possible while it
  stays below the total, but it takes the extra from the shared part (a reserve of 111 MiB in
  192 MiB leaves 81 MiB, below the cap of one database), and a reserve at or above the total
  makes the gateway refuse to start naming both variables. A larger total raises the memory the
  gateway may account, and use, by the same amount, from the node's headroom beyond its memory
  floor, so check the node's available memory first. The budgets are accounted bytes, not a limit
  on the process's memory.
- There is no PostgreSQL write retry, credential replay or query replay after transport handoff.

## The stream of a standby

`/replication` carries the replication connection of a standby on another node
(`src/replication.rs`). It takes a grant signed for this node instead of a route, and only while the
agent's table names the same replica operation and storage generation. The first message must be the
StartupMessage of the replication role. The stream is no client session: it is not counted, wakes
nothing, and a quiesce leaves it, because the standby needs the record of the shutdown. It ends with the
PostgreSQL behind it, with the operation in the table, or with this gateway.

## Restart and drain

A release that changes the gateway's binary, a change of its credentials and a reboot stop the
gateway with SIGTERM. It drains:

- It stops accepting. The listening socket is systemd's, so a connection that arrives until the next
  gateway starts waits in the socket's queue and is accepted by that one, which accepts nothing
  before the agent's first table has arrived (`FIRST_TABLE_BOUND`, 5 s; after the bound it accepts
  and refuses with `fenced`, as it always did without a table): nothing that waited is refused or
  reset. (A gateway that bound its own socket loses that queue with its process.) The connections
  that waited meet the new gateway at once; those beyond the 128 whose request is being read wait
  for a slot in the socket instead of being accepted and reset. The one exception is a connection
  the old gateway had accepted and not yet read when the signal arrived: it gets the refusal below
  and is retried.
- Work that was accepted before and is read after the drain began is refused with a defined error:
  HTTP 503 `gateway_draining` for a WebSocket upgrade, `08006` "gateway restarting" for HTTP SQL and
  for a held wake. `/healthz` answers `draining` (200) and `/readyz` 503.
- A session that is not busy is closed at once with WebSocket close code 1012 "gateway restarting".
  A busy one (a transaction open, a statement running, COPY, half a message) keeps its time and is
  closed the same way as soon as it is idle, so a transaction that commits is kept.
- A session that is still busy after `DRAIN_BOUND` (10 s) is told what became of it and closed
  (nothing is sent while half a message of PostgreSQL's is on its way). Ending the gateway's
  connection to PostgreSQL does not stop a statement that is running: PostgreSQL finishes it, and the
  `COMMIT` the client sent behind it, and notices that the client is gone only when it writes its
  answer. So a session with a statement in flight (`PostgresActivity::in_flight`) gets a FATAL
  `08007` (transaction_resolution_unknown) and the close, and its work may commit after that
  message, up to the statement's run time later; an HTTP SQL request still running then is answered
  `08007` in the same way if its statements were sent (it is not retried), else `08006`. Only a
  session idle in a transaction, where PostgreSQL waits for the client and the end of the
  connection ends the transaction, gets `57P01` (admin_shutdown), and that transaction is rolled
  back. The outcome of an `08007` is settled only when PostgreSQL has finished the statement:
  repeat only an idempotent write, or check its effect after the statement's run time has passed.
  A cancel (`CancelRequest` with the session's `BackendKeyData`) would shorten that window but not
  close it, because PostgreSQL may have run the statement's `COMMIT` before it arrives or ignore it;
  it is not built.
- The process exits when the last session has ended. For a new connection the gap is therefore the
  longest busy session, at most `DRAIN_BOUND` plus the start of the next gateway and its first
  table, inside the integrators' retry rule (1, 2, 4 and 8 s). `tests/drain.rs` holds each of these
  against a real PostgreSQL, and the gap against the real binary with the socket passed as systemd
  passes it, with WebSocket upgrades as the new connections: they pass only if the new gateway
  admits the route, which it does only with the table.

The release that brings the drain and the socket does not get either itself. The agent installs the
binaries and restarts the gateway at once, before it writes the host files (the unit files), so the
first restart stops the previous binary, which has the old drain: it holds every WebSocket for up to
29 s, also an idle one, keeps its port without accepting for up to 30 s and then resets the
connections that waited. The second restart, after the unit files, stops the new binary that bound
its own port: the shorter drain, but no handover (a connection that arrives meanwhile waits in that
process's queue and is reset when it exits, at most `DRAIN_BOUND` plus the grace later). Only the
restart of the release after that one hands the socket over. The gap of the first restart is a
one-time outage of up to 30 s for new connections, longer than the integrators' retry rule, and it
is recorded in `docs/operations/integrator-handover.md` (7.1).

A rollback to a release older than the socket unit, and a roll forward after it, need care. The old
binary does not take the socket, so under the current units it exits at once (address in use) and
`Restart=always` restarts it every second until the old release's host files are applied; the reload
that removes the socket file closes the socket, and the old gateway then binds its own port. Do not stop
`pgcf-gateway.socket` first: that stops the gateway, and the install restart starts the socket again.
After the roll forward the socket unit is active without a descriptor and the new gateway binds its own
port (`"inherited":false` in its `gateway_listening` line), without the handover, until
`systemctl restart pgcf-gateway.socket` (which restarts the gateway too) or a reboot. A release applies a
changed socket file with the reload only, so the same holds after any later change of that file.
(Measured with systemd 257.13, the plan's section 11.1, `gateway-drain-proof`.)

## Wakes

A v5 route is the Edge's wake ticket for a sleeping database: the operation and generation the
wake claims, the admission route revision and the hash of the role revisions. The gateway checks
its `cid` against the replay cache, answers the upgrade at once, answers SSLRequest, and reads and
checks the StartupMessage, which it holds with whatever the client sends behind it; nothing is
dialled. It keeps one ticket per database (a higher generation replaces it), at most 32 held
connections per database and 512 in total, refused with HTTP 429 or 503 before the upgrade.

The gateway sends the agent the wake before it answers the upgrade (`wake`, again after 3 s
without a result). The release is the table entry that shows the unit running at the ticket's
generation and operation, at the ticket's route revision or a later one. The connection is then
routed as the route of that unit; a ticket the table has already released is routed at once.
The agent's `wake_result` is `started` or `refused`; a refusal, 25 s without release, or a table
that moves past the ticket answer FATAL 57P03; a draining gateway and a failed dial answer 08006.
A refusal for want of room carries the DETAIL "storage", one for awake capacity the DETAIL "node
at awake capacity" and the HINT "retry after <n> s" (the agent's retry hint), on a WebSocket and
in the JSON error of HTTP SQL alike; the other reasons answer the 57P03 alone
(`refusalFields` of `packages/contracts/src/node-local.ts`).
The reason `wake_in_progress` is no result: the agent already serves that wake, so the held
connections keep waiting for the answer of the first delivery and the ticket is delivered again
after 3 s (`WAKE_AGAIN_REASON`).

## Logs

Every connection that passes route verification logs one `conn_stages` JSON line to stdout when
it ends: the database ID, a fixed `outcome` class, monotonic milliseconds `upgrade_ms`,
`startup_ms`, `dial_ms`, `first_backend_ms` and `session_ms`, null when a stage was not reached,
and `wake_path`: `warm` when the route was admitted on the running unit when the connection
arrived, `cold` when the connection was held for its wake, null when it was refused before
either. A held wake adds `held_outcome`, `wake_wait_ms` (upgrade to release), and the agent's
`wake_reason` and `agent_ms` once its result arrived. Roles, addresses, tokens and payload bytes
are never logged.

A connection held for a wake (`wake_path` `cold`) also sends its marks to the agent on the channel
when it ends, as the message `conn_stages` (`FromGateway::ConnStages`): the database ID, the
`outcome`, `held_outcome` and `wake_reason` tokens and the milliseconds it reached, without
`agent_ms` (the agent has its own steps in its `wake` event). The agent logs them as the event
`conn_stages`, which reaches Cloudflare in an observation report. The marks wait in a queue of 64
of their own and are dropped when it is full; no connection ever waits for them. The channel's
writer takes a mark only when no wake or answer waits, so the marks delay neither. HTTP SQL
requests send none.

## HTTP SQL

`POST /sql` (`src/sql.rs`) serves the Neon driver's HTTP query mode for the Edge. It checks the
same single-use route token and unit as a connection, holds a wake ticket's request as a held
connection is held, and runs the request (one statement, or a transaction between `BEGIN` and
`COMMIT`) as one extended-protocol pipeline. Its PostgreSQL sessions are authenticated with
SCRAM-SHA-256 using the password the Edge forwards in the request body; the password is wiped
after use and never logged or stored. A session is kept after `DISCARD ALL` for at most 60 s (idle
or in all), reused only for a password that derives its SCRAM StoredKey, on the same
writer and at the generation of the route (a role change moves the generation, so the request
logs in itself and PostgreSQL decides; the route revision does not matter), and closed by the
agent's actions like any idle session. Statement bytes are never resent: a session lost after the
write answers `08007`, as does an answer the gateway has no memory for (outcome `memory_capacity`;
`54000` is only an answer over 10 MiB). The answers are read while the pipeline is
still being written, so large early results cannot stall it. A request that meets a session made at
a newer generation than its route is the stale one and is refused `57P03`, nothing sent. Each request logs one `sql_stages` line with the database
ID, a fixed `outcome`, `pooled`, `wake_path` (`warm`, `cold` or null, as for a connection), the statement
count and `dial_ms`, `auth_ms`, `query_ms` and `request_ms`; roles, statements, parameters and
passwords are never logged.

**Sessions and the queue.** HTTP SQL holds at most `PGCF_GATEWAY_SQL_SESSIONS_PER_ROLE` PostgreSQL
sessions for one database and role, idle ones included. A request that finds no idle session it
may use and no room for another waits in the pair's queue for at most 10 s or until its start
deadline, in order of arrival. The queues are bounded: 256 requests for a role, 512 for a database
(all its roles), and for the gateway as a whole what its descriptor limit leaves after two for each
session, one for each handshake and held wake, and 512 for the process (`transport::waiter_cap`;
at least 10,000). A request that finds a queue full, or waits the 10 s, is refused `53300 too
many connections (pgcf: sql_queue_full)` before anything was sent for it, which an integrator may
retry. A request that waits leaves its place when its client goes away (the gateway watches the
connection until the statements are sent, and looks once more right before it sends them), and
nothing is sent for a client that is gone.

A session that has been cleaned goes straight to the first waiting request whose password it does
not contradict: a session logs in with one password's verifier, and a request whose password
derives another StoredKey for the same salt is not given it. Such a request waits for room, so a
guess never takes a session from the requests it serves and never ends one. A request whose salt
the gateway did not know when it began to wait may still be handed a session; it matches the
password, and the session goes on to the next request when it is not that password's. When the
pair has room again (a session ended, or the limit PostgreSQL showed has been forgotten after 30 s)
the room goes to the waiting requests first, and a session that was parked while a request looked
for one makes the request look again, so a session that is free is never left idle beside a request
that waits.

When PostgreSQL refuses a new session for a limit of its own (`53300`: the role's or the
database's `connection_limit`, or `max_connections`) while other sessions of the pair are in use,
the request joins the queue at its front instead of failing, and the pair opens no more sessions
than it had when PostgreSQL refused, for 30 s; when none is in use, PostgreSQL's refusal is the
answer. An idle session is ended to make room only for a request whose signed route shows it to be
stale (a role or database change moved the generation on after the session logged in), never for a
password that was not proved. After an in-SQL `ALTER ROLE ... PASSWORD`, which moves no generation,
a parked session therefore still serves its old password for up to its 60 s of idle life, and a
request with the new password waits for room (or for such a session to end) until then; a role
change through the control plane retires the pooled sessions of the role at once. `sql_stages`
adds `queue_ms`, the time a request waited in the queue.

The queue comes before the password is checked: a request for a role that exists and whose sessions
are all busy waits, and may end as `sql_queue_full`, whatever its password, which shows that the
role exists and is busy. (A role or database that does not exist is refused at the Edge as
`28P01`, as a wrong password is.)

**Start deadline.** The Edge forwards the header `Pgcf-Start-Within-Ms` (an integer, 1 to 60,000,
what is left of the caller's deadline after the Edge's own time). When the deadline passes during
the hold of a wake, the wait in the queue, the checkout of a session or the login, or before the
statements are written, the request is refused `57P03 request deadline passed before it was sent
(pgcf: deadline)` and nothing is sent to PostgreSQL; a login that was begun is ended, and a session
that is clean goes back to the pool. The last check is made under the agent table's guard, before
the first byte of the StartupMessage or of the statements crosses. The deadline counts from the
gateway's receipt of the request: the time the request took from the Edge to the gateway is in no
deadline, so a start can be late by that transit (a start is at most the caller's deadline plus
the transit). A header that is anything else is refused `08P01`. Without the header only the
queue's 10 s and the other bounds apply.

**Salted passwords.** The SCRAM login derives the salted password (PBKDF2, 4,096 rounds) once per
salt, iteration count and password: after PostgreSQL has proved a password (its server signature
was checked) the gateway keeps the salted password in memory for at most 60 s, for at most 4,096
passwords and at most 256 of one database (a database at its quota gives up its own oldest, and
never pushes out another database's), and a later login or checkout for the same database, role,
salt, iteration count and password costs one HMAC instead. An entry is found by HMAC-SHA-256 under
a key that is random for the process of the database, role, salt, iteration count and password,
each part with its length, so no password, salted password or role is a key anywhere. Only a
salted password that the cache itself derived for exactly those inputs is kept, and only once
PostgreSQL has proved it, so wrong guesses cannot fill the cache or push a proved password out.

What is true of the memory. The salted password is enough to log in as the role, and the gateway
keeps it: in a box of its own that is zeroized when the entry is dropped, not inside the map (the
maps have their full capacity from the start, so no growth moves a copy), copied into a login only
as a pointer, and with `zeroize` enabled in the `sha2` and `hmac` crates so that their state is
wiped too. An expired entry leaves the cache when it is looked up, when the next one is kept and
every 10 s by a sweep, so it can stay in memory for up to 70 s, and the cache is not locked into
memory. The process sets itself non-dumpable at start (`prctl(PR_SET_DUMPABLE, 0)`: no core dump
and no `ptrace` or `/proc/<pid>/mem` of the same user), and `pgcf-gateway.service` has `LimitCORE=0`
and `MemorySwapMax=0`: no core file and no swap. The key is not rotated while the process runs.
A changed password is another input and never matches; a rotated one still stops being accepted
within 60 s, as before, because a session and an entry are both gone by then. See the decision
record in the ULTRA plan (11.4).

**Accepting connections.** An `accept` that fails because the process or the system is out of
descriptors (`EMFILE`, `ENFILE`) or because a client left before it was accepted does not stop the
gateway: it pauses 100 ms and goes on.

## Tests and contracts

`packages/contracts/native/generate.ts` derives native schemas, wire constants and deterministic
behavior vectors from the shared Zod contracts and TypeScript implementations. The existing
contracts test command checks the generated files. `tests/transport.rs` and `tests/sql.rs` run
real loopback WebSocket and HTTP connections against a PostgreSQL double that the test process
serves on a Unix socket as the unit. `tests/local.rs` runs the gateway against a real PostgreSQL 18
that the test starts (`PGCF_TEST_POSTGRES_BINDIR`, see `packages/test-postgres`), with the test as
the agent on its channel.

`--version` reports the compiled source, Rust and input-lock identities without loading
credentials. Local unstamped builds report a null source revision.
