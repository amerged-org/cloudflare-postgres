-- SPDX-License-Identifier: Apache-2.0
-- Switchovers that Cloudflare starts itself (ULTRA plan 9.11), for replicas an administrator opted in.
-- Both consents are off for every replica, and end with it.
ALTER TABLE database_replicas ADD COLUMN automatic_maintenance INTEGER NOT NULL DEFAULT 0 CHECK (automatic_maintenance IN (0, 1));
ALTER TABLE database_replicas ADD COLUMN automatic_pressure INTEGER NOT NULL DEFAULT 0 CHECK (automatic_pressure IN (0, 1));
-- Why Cloudflare starts none any more, until an administrator sets the consents again.
ALTER TABLE database_replicas ADD COLUMN automation_halted TEXT
  CHECK (automation_halted IS NULL OR (length(automation_halted) BETWEEN 1 AND 64 AND NOT automation_halted GLOB '*[^a-z0-9_]*'));
-- Counts what an administrator decided and every halt, so that a decision is made on what was read.
ALTER TABLE database_replicas ADD COLUMN automation_revision INTEGER NOT NULL DEFAULT 0 CHECK (automation_revision >= 0);
-- Who started the turn of the row: NULL is an administrator.
ALTER TABLE database_replicas ADD COLUMN turn_cause TEXT CHECK (turn_cause IS NULL OR turn_cause IN ('handover', 'pressure'));

-- A window in which the databases that a node leads and that consented are handed over, one by one. It
-- orders no maintenance and touches no other database.
CREATE TABLE node_handovers (
  operation TEXT PRIMARY KEY NOT NULL
    CHECK (length(operation) = 23 AND substr(operation, 1, 3) = 'op_' AND NOT substr(operation, 4) GLOB '*[^a-z0-9]*'),
  node_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  region_id TEXT NOT NULL REFERENCES regions(id),
  -- The node's handover before this one: a request is made after one it names, and only once.
  previous TEXT REFERENCES node_handovers(operation),
  not_before TEXT NOT NULL CHECK (length(not_before) = 24 AND not_before GLOB '????-??-??T??:??:??.???Z'),
  not_after TEXT NOT NULL CHECK (length(not_after) = 24 AND not_after GLOB '????-??-??T??:??:??.???Z'),
  created_at TEXT NOT NULL CHECK (length(created_at) = 24 AND created_at GLOB '????-??-??T??:??:??.???Z'),
  completed_at TEXT CHECK (completed_at IS NULL OR (length(completed_at) = 24 AND completed_at GLOB '????-??-??T??:??:??.???Z')),
  outcome TEXT CHECK (outcome IS NULL OR outcome IN ('done', 'stopped', 'expired', 'cancelled')),
  reason TEXT CHECK (reason IS NULL OR (length(reason) BETWEEN 1 AND 64 AND NOT reason GLOB '*[^a-z0-9_]*')),
  CHECK (not_before < not_after),
  CHECK ((outcome IS NULL) = (completed_at IS NULL)),
  CHECK ((reason IS NOT NULL) = (outcome IS 'stopped'))
);
CREATE UNIQUE INDEX node_handovers_open_idx ON node_handovers(region_id) WHERE completed_at IS NULL;
CREATE UNIQUE INDEX node_handovers_node_idx ON node_handovers(node_id, COALESCE(previous, ''));
ALTER TABLE database_replicas ADD COLUMN handover TEXT REFERENCES node_handovers(operation) ON DELETE SET NULL;

-- A handover that is over stays over, and none changes its node or its window.
CREATE TRIGGER node_handovers_final BEFORE UPDATE ON node_handovers
WHEN OLD.completed_at IS NOT NULL OR NEW.operation <> OLD.operation OR NEW.node_id <> OLD.node_id OR NEW.region_id <> OLD.region_id OR NEW.previous IS NOT OLD.previous
  OR NEW.not_before <> OLD.not_before OR NEW.not_after <> OLD.not_after OR NEW.created_at <> OLD.created_at
BEGIN SELECT RAISE(ABORT, 'node_handover_final'); END;

-- The API asks for all of this first. Whatever it asks, no failover ever starts without an
-- administrator, and no switchover without the consent that covers it.
CREATE TRIGGER database_replicas_automatic BEFORE UPDATE ON database_replicas
WHEN NEW.turn_cause IS NOT NULL AND (
  (NEW.turn IS NOT OLD.turn AND (NEW.status <> 'switching' OR NEW.turn_kind IS NOT 'switchover' OR OLD.automation_halted IS NOT NULL
    OR (NEW.turn_cause = 'handover' AND (OLD.automatic_maintenance <> 1 OR NOT EXISTS (
      SELECT 1 FROM node_handovers h WHERE h.operation = NEW.handover AND h.node_id = OLD.primary_node_id AND h.completed_at IS NULL)))
    OR (NEW.turn_cause = 'pressure' AND (OLD.automatic_pressure <> 1 OR NEW.handover IS NOT NULL))))
  OR (NEW.turn IS OLD.turn AND NEW.turn_cause IS NOT OLD.turn_cause)
  OR NEW.status = 'fencing')
BEGIN SELECT RAISE(ABORT, 'database_replica_automatic'); END;

CREATE TRIGGER database_replicas_automation_revision BEFORE UPDATE ON database_replicas
WHEN (NEW.automation_revision <> OLD.automation_revision AND NEW.automation_revision <> OLD.automation_revision + 1)
  OR (NEW.automation_revision = OLD.automation_revision AND (NEW.automatic_maintenance <> OLD.automatic_maintenance
    OR NEW.automatic_pressure <> OLD.automatic_pressure OR NEW.automation_halted IS NOT OLD.automation_halted))
BEGIN SELECT RAISE(ABORT, 'database_replica_automation_revision'); END;
