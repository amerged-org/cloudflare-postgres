-- SPDX-License-Identifier: Apache-2.0
-- The release of one node, which takes precedence over its region's. A row without a release is a
-- node that follows its region again; it keeps the revision its next assignment is compared with.
CREATE TABLE fleet_node_releases (
  node_id TEXT PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE,
  release_id TEXT REFERENCES fleet_releases(id),
  revision INTEGER NOT NULL CHECK(revision>0),
  updated_at TEXT NOT NULL
) STRICT;
