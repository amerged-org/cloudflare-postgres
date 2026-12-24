-- SPDX-License-Identifier: Apache-2.0
-- Replication of a database inside its region (ULTRA plan 9.11): one standby on another node, for a
-- database an administrator chose. No row means no replica, which is every existing database.
--
-- The row is the only right to promote the standby. `epoch` orders its decisions and grows over all
-- replicas a database ever had, because a node never acts on a lower one than it applied.
-- `synchronous` is the only status a turn may start from: the primary has confirmed that its commits
-- wait for the standby's flush, and was not told otherwise since. Each turn has an epoch of its own.
--
-- building: the standby is made. arming: the primary is told to wait for it. synchronous: it does.
-- degraded: the primary goes on alone; nothing may be promoted. switching: the primary proves its
-- sleep. fencing: proof is awaited that the primary is stopped for good. promoting: the standby
-- takes over. withdrawing: a promotion is taken back, once the standby is stopped for good.
-- removing: the primary is told to wait for nobody. promoted, removed, failed: over.
CREATE TABLE database_replicas (
  operation TEXT PRIMARY KEY NOT NULL
    CHECK (length(operation) = 23 AND substr(operation, 1, 3) = 'op_' AND NOT substr(operation, 4) GLOB '*[^a-z0-9]*'),
  database_id TEXT NOT NULL REFERENCES databases(id) ON DELETE CASCADE,
  project_id TEXT NOT NULL REFERENCES projects(id),
  region_id TEXT NOT NULL REFERENCES regions(id),
  primary_node_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  primary_storage_generation INTEGER NOT NULL CHECK (primary_storage_generation >= 1),
  primary_archive_path TEXT NOT NULL CHECK (length(primary_archive_path) <= 512),
  -- The base backup of the primary the standby is built from.
  backup_id TEXT NOT NULL CHECK (length(backup_id) = 15),
  standby_node_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  storage_generation INTEGER NOT NULL,
  archive_path TEXT NOT NULL CHECK (length(archive_path) <= 512),
  status TEXT NOT NULL CHECK (status IN ('building', 'arming', 'synchronous', 'degraded', 'switching', 'fencing',
    'promoting', 'withdrawing', 'removing', 'promoted', 'removed', 'failed')),
  epoch INTEGER NOT NULL CHECK (epoch >= 1),
  -- The switchover or failover that is running or was the last one.
  turn TEXT CHECK (turn IS NULL OR (length(turn) = 23 AND substr(turn, 1, 3) = 'op_')),
  turn_kind TEXT CHECK (turn_kind IS NULL OR turn_kind IN ('switchover', 'failover')),
  -- The primary's proven-sleep record, which the standby must hold before it is promoted.
  end_json TEXT CHECK (end_json IS NULL OR json_valid(end_json)),
  failure TEXT CHECK (failure IS NULL OR (length(failure) BETWEEN 1 AND 64 AND NOT failure GLOB '*[^a-z0-9_]*')),
  -- What each node last said of its part, and when Cloudflare received it.
  primary_json TEXT CHECK (primary_json IS NULL OR json_valid(primary_json)),
  primary_at TEXT,
  standby_json TEXT CHECK (standby_json IS NULL OR json_valid(standby_json)),
  standby_at TEXT,
  status_since TEXT NOT NULL CHECK (length(status_since) = 24 AND status_since GLOB '????-??-??T??:??:??.???Z'),
  created_at TEXT NOT NULL CHECK (length(created_at) = 24 AND created_at GLOB '????-??-??T??:??:??.???Z'),
  completed_at TEXT CHECK (completed_at IS NULL OR (length(completed_at) = 24 AND completed_at GLOB '????-??-??T??:??:??.???Z')),
  -- The volume of the primary a promotion left behind was ordered away.
  source_removed_at TEXT,
  -- The archive this replica left behind is deleted: the old primary's, or the standby's.
  archive_deleted_at TEXT,
  retention_checked_at TEXT,
  CHECK (primary_node_id <> standby_node_id),
  CHECK (storage_generation > primary_storage_generation),
  CHECK ((turn IS NULL) = (turn_kind IS NULL)),
  CHECK (status NOT IN ('switching', 'fencing', 'promoting', 'withdrawing', 'promoted') OR turn IS NOT NULL),
  CHECK (status <> 'promoting' OR turn_kind = 'failover' OR end_json IS NOT NULL),
  CHECK (status <> 'failed' OR failure IS NOT NULL),
  CHECK ((status IN ('promoted', 'removed', 'failed')) = (completed_at IS NOT NULL)),
  CHECK (archive_deleted_at IS NULL OR completed_at IS NOT NULL)
);
CREATE UNIQUE INDEX database_replicas_active_idx ON database_replicas(database_id) WHERE completed_at IS NULL;
CREATE UNIQUE INDEX database_replicas_storage_idx ON database_replicas(database_id, storage_generation);
CREATE INDEX database_replicas_primary_idx ON database_replicas(primary_node_id) WHERE completed_at IS NULL;
CREATE INDEX database_replicas_standby_idx ON database_replicas(standby_node_id) WHERE completed_at IS NULL;
CREATE INDEX database_replicas_archive_idx ON database_replicas(completed_at) WHERE completed_at IS NOT NULL AND archive_deleted_at IS NULL;

CREATE TRIGGER database_replicas_epoch BEFORE INSERT ON database_replicas
WHEN NEW.epoch <= COALESCE((SELECT MAX(epoch) FROM database_replicas WHERE database_id = NEW.database_id), 0)
BEGIN SELECT RAISE(ABORT, 'database_replica_epoch'); END;
-- What a replica is never changes, its epoch never falls, and each status is reached only from the
-- ones that may precede it: above all a failover only from `synchronous`, a promotion only from a
-- primary that is proven stopped, and never a primary that goes on alone while a promotion may run.
CREATE TRIGGER database_replicas_monotonic BEFORE UPDATE ON database_replicas
WHEN NEW.operation <> OLD.operation OR NEW.database_id <> OLD.database_id OR NEW.created_at <> OLD.created_at
  OR NEW.primary_node_id <> OLD.primary_node_id OR NEW.primary_storage_generation <> OLD.primary_storage_generation
  OR NEW.primary_archive_path <> OLD.primary_archive_path OR NEW.standby_node_id <> OLD.standby_node_id
  OR NEW.storage_generation <> OLD.storage_generation OR NEW.archive_path <> OLD.archive_path
  OR NEW.epoch < OLD.epoch OR NEW.completed_at IS NOT OLD.completed_at AND OLD.completed_at IS NOT NULL
  OR (NEW.status <> OLD.status AND NOT (CASE NEW.status
    WHEN 'arming' THEN OLD.status IN ('building', 'degraded')
    WHEN 'synchronous' THEN OLD.status IN ('arming', 'switching')
    WHEN 'degraded' THEN OLD.status IN ('arming', 'synchronous') OR (OLD.status = 'promoting' AND OLD.turn_kind = 'switchover')
    WHEN 'switching' THEN OLD.status = 'synchronous'
    WHEN 'fencing' THEN OLD.status = 'synchronous'
    WHEN 'promoting' THEN OLD.status IN ('switching', 'fencing')
    WHEN 'withdrawing' THEN OLD.status = 'promoting' AND OLD.turn_kind = 'switchover'
    WHEN 'removing' THEN OLD.status IN ('building', 'arming', 'synchronous', 'degraded', 'switching', 'withdrawing')
    WHEN 'promoted' THEN OLD.status = 'promoting'
    WHEN 'removed' THEN OLD.completed_at IS NULL
    WHEN 'failed' THEN OLD.completed_at IS NULL
    ELSE 0 END))
  -- A primary is freed from its standby only at a new epoch, and a switchover that was given up leaves
  -- its own behind: what was proven for it counts for no later one.
  OR (NEW.status IN ('arming', 'degraded', 'removing', 'promoting') AND NEW.status <> OLD.status AND NEW.epoch = OLD.epoch)
  OR (NEW.status = 'synchronous' AND OLD.status = 'switching' AND NEW.epoch = OLD.epoch)
  OR (OLD.status IN ('switching', 'fencing', 'promoting', 'withdrawing') AND NEW.turn IS NOT OLD.turn)
BEGIN SELECT RAISE(ABORT, 'database_replica_transition'); END;

-- The two nodes of a replica hold the same resources and settings, and nothing else stages a storage
-- generation of the database meanwhile. The API says so first; these also cover a race.
CREATE TRIGGER replica_holds_database_config BEFORE UPDATE OF size_class_id, sleep_after_seconds, own_memory_mib, own_cpu_millicores, own_storage_mib ON databases
WHEN (NEW.size_class_id <> OLD.size_class_id OR NEW.sleep_after_seconds IS NOT OLD.sleep_after_seconds OR NEW.own_memory_mib IS NOT OLD.own_memory_mib
    OR NEW.own_cpu_millicores IS NOT OLD.own_cpu_millicores OR NEW.own_storage_mib IS NOT OLD.own_storage_mib)
  AND EXISTS (SELECT 1 FROM database_replicas r WHERE r.database_id = OLD.id AND r.completed_at IS NULL)
BEGIN SELECT RAISE(ABORT, 'database_replicated'); END;
CREATE TRIGGER replica_holds_size_class BEFORE UPDATE ON size_classes
WHEN (NEW.memory_mib <> OLD.memory_mib OR NEW.cpu_millicores <> OLD.cpu_millicores OR NEW.storage_mib <> OLD.storage_mib
    OR NEW.max_connections <> OLD.max_connections OR NEW.sleep_after_seconds IS NOT OLD.sleep_after_seconds)
  AND EXISTS (SELECT 1 FROM database_replicas r JOIN databases d ON d.id = r.database_id
    WHERE d.size_class_id = OLD.id AND r.completed_at IS NULL)
BEGIN SELECT RAISE(ABORT, 'database_replicated'); END;
CREATE TRIGGER replica_excludes_move BEFORE INSERT ON database_moves
WHEN EXISTS (SELECT 1 FROM database_replicas r WHERE r.database_id = NEW.database_id AND r.completed_at IS NULL)
BEGIN SELECT RAISE(ABORT, 'database_replicated'); END;
CREATE TRIGGER replica_excludes_replacement BEFORE INSERT ON database_replacements
WHEN EXISTS (SELECT 1 FROM database_replicas r WHERE r.database_id = NEW.database_id AND r.completed_at IS NULL)
BEGIN SELECT RAISE(ABORT, 'database_replicated'); END;
CREATE TRIGGER replica_excludes_cold_storage BEFORE INSERT ON database_cold_storage
WHEN EXISTS (SELECT 1 FROM database_replicas r WHERE r.database_id = NEW.database_id AND r.completed_at IS NULL)
BEGIN SELECT RAISE(ABORT, 'database_replicated'); END;
