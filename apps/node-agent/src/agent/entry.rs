// SPDX-License-Identifier: Apache-2.0
//! The parts of the desired page the agent acts on (`NodeDesiredDatabase`, `NodePolicy`), read
//! from a page that passed its schema and the rules of the node (`node_link::desired_page_valid`).
use crate::{
    admission,
    archive::{job::Limits as JobLimits, restore::End},
    managed_extensions::ManagedExtension,
    node_link::constant,
    roles::{self, Wanted},
    state::Resources,
    storage,
};
use pgcf_native_protocol::wake;
use serde_json::Value;

/// `desired_state`: `running` wakes on connect and sleeps when idle; `suspended` stays asleep
/// until resume; `deleted` goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desired {
    Running,
    Suspended,
    Deleted,
}

/// The archive a restore or a move reads: another database's, or this database's earlier storage
/// generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub database_id: String,
    pub path: String,
    pub backup_id: String,
    pub target_time: Option<String>,
    /// The credential that reads it (`ArchiveCredential` by this identifier).
    pub credential_id: String,
}

/// How the node builds the storage generation (`DatabaseOrigin`). It is absent once the
/// generation was ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    Create,
    Restore(Source),
    /// This database's previous storage generation, to the end of its WAL: `end` is the record
    /// that proved the source's sleep.
    Move(Source, End),
    /// Lossless clean-shutdown PGDATA; never archive recovery (which resets UNLOGGED data).
    Rehydrate(super::cold::ColdSnapshotSource),
    /// A PITR into this database's connection identity. The original generation and its full
    /// proven-sleep record are retained locally until promotion and explicit cleanup.
    Replace(Source, u64, crate::state::ProvenSleepRecord),
    /// Forward rollback, explicit even if the initial journal never reached disk.
    ReplaceRollback(Source, u64, crate::state::ProvenSleepRecord, u64),
}

/// The node's part in the replication of the database (`DatabaseReplication`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replication {
    pub operation: String,
    pub epoch: u64,
    pub role: Role,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Role {
    /// The database serves here; `synchronous`: every commit waits for the standby.
    Primary {
        synchronous: bool,
        /// The switchover or the failover of the database that is open in D1.
        turn: Option<String>,
    },
    Standby(Box<Standby>),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Standby {
    /// The primary's archive, and the base backup the standby is built from.
    pub source: Source,
    pub url: String,
    pub grant: String,
    /// The primary is proven stopped: promote, with the WAL through `end` if there is a record.
    pub promote: Option<Option<crate::state::ProvenSleepRecord>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: String,
    pub generation: u64,
    pub operation: String,
    pub desired: Desired,
    pub route_revision: u64,
    pub storage_generation: u64,
    pub memory_mib: u64,
    pub cpu_millicores: u32,
    pub storage_mib: u64,
    pub max_connections: u32,
    pub archive_timeout_seconds: u32,
    /// The effective idle time; `None` is always warm.
    pub sleep_after_seconds: Option<u64>,
    pub roles: Vec<Wanted>,
    pub(crate) managed_extensions: Vec<ManagedExtension>,
    pub archive_path: String,
    pub credential_id: String,
    pub origin: Option<Origin>,
    /// Cloudflare still owns a staged/activating cold target; ordinary idle sleep is held.
    pub cold_snapshot_pending: bool,
    pub replication: Option<Replication>,
}

fn string(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(String::from)
}
fn number(value: &Value, key: &str) -> Option<u64> {
    value.get(key)?.as_u64()
}

fn source(value: &Value) -> Option<Source> {
    Some(Source {
        database_id: string(value, "database_id")?,
        path: string(value, "path")?,
        backup_id: string(value, "backup_id")?,
        target_time: value
            .get("target_time")
            .and_then(Value::as_str)
            .map(String::from),
        credential_id: string(&value["credential"], "id")?,
    })
}

fn replication(value: &Value) -> Option<Replication> {
    Some(Replication {
        operation: string(value, "operation")?,
        epoch: number(value, "epoch")?,
        role: match value["role"].as_str()? {
            "primary" => Role::Primary {
                synchronous: value["synchronous"].as_bool()?,
                turn: match value.get("turn") {
                    None => None,
                    Some(turn) => Some(turn.as_str()?.to_string()),
                },
            },
            "standby" => Role::Standby(Box::new(Standby {
                source: source(&value["source"])?,
                url: string(&value["stream"], "url")?,
                grant: string(&value["stream"], "grant")?,
                promote: match value.get("promote") {
                    None => None,
                    Some(promote) => Some(match promote.get("end") {
                        None => None,
                        Some(end) => Some(serde_json::from_value(end.clone()).ok()?),
                    }),
                },
            })),
            _ => return None,
        },
    })
}

impl Entry {
    /// `None` for an entry that is not what the contract states.
    pub fn parse(db: &Value) -> Option<Self> {
        // Desired pages may add fields in a later release. Persisted resource state is strict,
        // so pass only the fields this build understands while retaining both storage fields
        // when supplied: the shared parser must still refuse ambiguous units and nulls.
        let resources = db["resources"].as_object()?;
        let resources: Resources = serde_json::from_value(Value::Object(
            resources
                .iter()
                .filter(|(key, _)| {
                    matches!(
                        key.as_str(),
                        "memory_mib" | "cpu_millicores" | "storage_gib" | "storage_mib"
                    )
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ))
        .ok()?;
        let origin = match db.get("origin") {
            None => None,
            Some(origin) => Some(match origin["kind"].as_str()? {
                "create" => Origin::Create,
                "restore" => Origin::Restore(source(&origin["source"])?),
                "replace" => Origin::Replace(
                    source(&origin["source"])?,
                    number(&origin["previous"], "storage_generation")?,
                    serde_json::from_value(origin["previous"]["end"].clone()).ok()?,
                ),
                "replace_rollback" => Origin::ReplaceRollback(
                    source(&origin["source"])?,
                    number(&origin["previous"], "storage_generation")?,
                    serde_json::from_value(origin["previous"]["end"].clone()).ok()?,
                    number(origin, "replacement_generation")?,
                ),
                "rehydrate" => {
                    Origin::Rehydrate(super::ColdSnapshotSource::received(&origin["source"]).ok()?)
                }
                "move" => {
                    let end = &origin["source"]["end"];
                    Origin::Move(
                        source(&origin["source"])?,
                        End {
                            system_identifier: string(end, "system_identifier")?,
                            timeline: u32::try_from(number(end, "timeline")?).ok()?,
                            last_segment: string(end, "last_archived_segment")?,
                        },
                    )
                }
                _ => return None,
            }),
        };
        Some(Self {
            id: string(db, "id")?,
            generation: number(db, "generation")?,
            operation: string(db, "operation")?,
            desired: match db["desired_state"].as_str()? {
                "running" => Desired::Running,
                "suspended" => Desired::Suspended,
                "deleted" => Desired::Deleted,
                _ => return None,
            },
            route_revision: number(db, "route_revision")?,
            storage_generation: number(db, "storage_generation")?,
            memory_mib: resources.memory_mib,
            cpu_millicores: resources.cpu_millicores,
            storage_mib: resources.storage_mib,
            max_connections: u32::try_from(number(&db["settings"], "max_connections")?).ok()?,
            archive_timeout_seconds: u32::try_from(number(
                &db["settings"],
                "archive_timeout_seconds",
            )?)
            .ok()?,
            sleep_after_seconds: match &db["sleep_after_seconds"] {
                Value::Null => None,
                seconds => Some(seconds.as_u64()?),
            },
            roles: roles::parse(db["roles"].as_array()?)?,
            managed_extensions: ManagedExtension::parse(db.get("managed_extensions"))?,
            archive_path: string(&db["archive"], "path")?,
            credential_id: string(&db["archive"]["credential"], "id")?,
            origin,
            cold_snapshot_pending: db
                .get("cold_snapshot_pending")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            replication: match db.get("replication") {
                None => None,
                Some(value) => Some(replication(value)?),
            },
        })
    }
    /// The standby's part, when this node holds the standby of the database.
    pub fn standby(&self) -> Option<&Standby> {
        match &self.replication {
            Some(Replication {
                role: Role::Standby(standby),
                ..
            }) => Some(standby),
            _ => None,
        }
    }
    /// The nominal size of the volume.
    pub fn volume_bytes(&self) -> u64 {
        self.storage_mib
            .checked_mul(1 << 20)
            .expect("validated nominal storage fits in bytes")
    }
    pub(crate) fn replaces_storage(&self) -> bool {
        matches!(
            self.origin,
            Some(Origin::Replace(..) | Origin::ReplaceRollback(..))
        )
    }
    /// `role_revision_hash` of the roles the database holds (plan 5.3): what a wake ticket carries.
    pub fn role_hash(&self) -> String {
        wake::role_revision_hash(self.roles.iter().filter_map(|role| match role {
            Wanted::Present(role) => Some((role.name.as_str(), role.revision)),
            Wanted::Absent { .. } => None,
        }))
    }
    /// The revision of every present role.
    pub fn role_revisions(&self) -> std::collections::BTreeMap<String, u64> {
        self.roles
            .iter()
            .filter_map(|role| match role {
                Wanted::Present(role) => Some((role.name.clone(), role.revision)),
                Wanted::Absent { .. } => None,
            })
            .collect()
    }
}

/// The rules Cloudflare sets for the decisions of the node (`NodePolicy`).
#[derive(Clone, Debug)]
pub struct Policy {
    pub admission: admission::Policy,
    pub storage: storage::Policy,
    pub backup: JobLimits,
    /// The write limits of a 256 MiB database: bytes per second and operations per second.
    pub write_bytes_per_second: u64,
    pub write_iops: u64,
    pub events: EventLimits,
}
impl Policy {
    /// `None` for a policy that is not what the contract states.
    pub fn parse(policy: &Value) -> Option<Self> {
        Some(Self {
            admission: serde_json::from_value(policy.clone()).ok()?,
            storage: storage::Policy::from_json(&policy["storage"])?,
            backup: JobLimits::from_policy(&policy["backup"])?,
            write_bytes_per_second: number(&policy["io"], "write_bytes_per_second")?,
            write_iops: number(&policy["io"], "write_iops")?,
            events: EventLimits {
                max_payload_bytes: event_limit(policy, "max_payload_bytes"),
                max_outbox_rows: event_limit(policy, "max_outbox_rows"),
                emits_per_second: u32::try_from(event_limit(policy, "emits_per_second")).ok()?,
            },
        })
    }
}

/// The limits of a database's data event outbox (`DATA_EVENT_LIMITS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventLimits {
    pub max_payload_bytes: u64,
    pub max_outbox_rows: u64,
    pub emits_per_second: u32,
}

/// A limit of the policy's `events` group: its contract default when the group or the value is
/// absent or not a number, otherwise the value kept within the contract's bounds.
fn event_limit(policy: &Value, field: &str) -> u64 {
    let limit = &constant("DATA_EVENT_LIMITS")[field];
    let bound = |key: &str| limit[key].as_u64().expect("generated bound");
    number(&policy["events"], field).map_or(bound("default"), |value| {
        value.clamp(bound("min"), bound("max"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::test_server::{database, vector};
    use serde_json::json;

    #[test]
    fn desired_entry_preserves_only_distinct_managed_extension_names() {
        let db = database("dbbbbbbbbbbbbbbbbbbb");
        let older = Entry::parse(&db).expect("older pages omit the extension list");
        let mut requested = db.clone();
        requested["managed_extensions"] = json!(["postgis", "pg_jsonschema"]);
        assert!(
            Entry::parse(&requested).expect("the two package names are supported") != older,
            "the desired entry must retain the extension selection"
        );
        requested["managed_extensions"] = json!(["postgis", "postgis"]);
        assert!(Entry::parse(&requested).is_none());
        requested["managed_extensions"] = json!(["pgvector"]);
        assert!(Entry::parse(&requested).is_none());
    }

    #[test]
    fn an_in_place_restore_reads_the_previous_proof_and_keeps_the_database_identity() {
        let mut db = database("dbbbbbbbbbbbbbbbbbbb");
        db["storage_generation"] = json!(2);
        db["origin"] = json!({"kind":"replace", "source": {
            "database_id":"dbbbbbbbbbbbbbbbbbbb",
            "path":"s3://pgcf-eu/eu-dev/dbbbbbbbbbbbbbbbbbbb/g1-op_aaaaaaaaaaaaaaaaaaaa",
            "backup_id":"20261017T225342", "target_time":"2026-10-17T22:53:45.664Z",
            "credential":{"id":"crd_rrrrrrrrrrrrrrrrrrrr"}
        }, "previous": {"storage_generation":1, "end": {
            "system_identifier":"7431215993172011234", "timeline":1,
            "checkpoint_lsn":"0/1A2B3C48", "last_archived_segment":"000000010000000000000003",
            "proven_at":"2026-10-18T10:11:12.345Z"
        }}});
        let entry = Entry::parse(&db).expect("an in-place restore is a known origin");
        assert_eq!(entry.id, "dbbbbbbbbbbbbbbbbbbb");
        assert_eq!(entry.storage_generation, 2);
        assert_eq!(entry.roles.len(), 3);
    }

    #[test]
    fn the_example_entry_of_the_contract_is_read() {
        let entry = Entry::parse(&database("dbbbbbbbbbbbbbbbbbbb")).unwrap();
        assert_eq!(entry.generation, 4);
        assert_eq!(entry.operation, "op_cccccccccccccccccccc");
        assert_eq!(entry.desired, Desired::Running);
        assert_eq!(
            (entry.memory_mib, entry.cpu_millicores, entry.storage_mib),
            (256, 250, 1024)
        );
        assert_eq!(entry.volume_bytes(), 1 << 30);
        assert_eq!(
            (entry.max_connections, entry.archive_timeout_seconds),
            (25, 60)
        );
        assert_eq!(entry.sleep_after_seconds, Some(300));
        assert_eq!(entry.storage_generation, 1);
        assert_eq!(entry.credential_id, "crd_kkkkkkkkkkkkkkkkkkkk");
        assert_eq!(entry.origin, None);
        assert_eq!(entry.roles.len(), 3);
        assert_eq!(
            entry.role_revisions(),
            [("app".to_string(), 1), ("reader".to_string(), 2)].into()
        );
        // The hash a wake ticket carries is the one of the roles that are present.
        assert_eq!(
            entry.role_hash(),
            wake::role_revision_hash([("app", 1), ("reader", 2)])
        );
    }

    #[test]
    fn a_mib_entry_uses_the_exact_nominal_volume_and_keeps_the_filesystem_end_gap() {
        let mut db = database("dbbbbbbbbbbbbbbbbbbb");
        db["resources"] = json!({"memory_mib":256,"cpu_millicores":250,"storage_mib":500});
        let entry = Entry::parse(&db).unwrap();
        assert_eq!(entry.storage_mib, 500);
        assert_eq!(entry.volume_bytes(), 524_288_000);
        assert_eq!(entry.volume_bytes() - storage::FS_END_GAP_BYTES, 496 << 20);
        db["resources"]["future_resource"] = json!({"value":1});
        assert_eq!(Entry::parse(&db), Some(entry));
        db["resources"]["storage_gib"] = json!(1);
        assert_eq!(
            Entry::parse(&db),
            None,
            "neither storage field takes precedence"
        );
    }

    #[test]
    fn the_origins_of_a_build_and_an_always_warm_database_are_read() {
        let mut db = database("dbbbbbbbbbbbbbbbbbbb");
        db["sleep_after_seconds"] = Value::Null;
        db["origin"] = json!({"kind":"create"});
        let entry = Entry::parse(&db).unwrap();
        assert_eq!(
            (entry.sleep_after_seconds, entry.origin),
            (None, Some(Origin::Create))
        );
        db["origin"] = json!({"kind":"restore","source":{
            "database_id":"eeeeeeeeeeeeeeeeeeee",
            "path":"s3://pgcf-eu/eu-dev/eeeeeeeeeeeeeeeeeeee/g1-op_aaaaaaaaaaaaaaaaaaaa",
            "backup_id":"20261017T225342","target_time":"2026-10-17T22:53:45.664Z",
            "credential":{"id":"crd_rrrrrrrrrrrrrrrrrrrr","expires_at":"2026-10-24T12:00:00.000Z"}}});
        let Some(Origin::Restore(restore)) = Entry::parse(&db).unwrap().origin else {
            panic!("a restore");
        };
        assert_eq!(restore.database_id, "eeeeeeeeeeeeeeeeeeee");
        assert_eq!(
            restore.target_time.as_deref(),
            Some("2026-10-17T22:53:45.664Z")
        );
        assert_eq!(restore.credential_id, "crd_rrrrrrrrrrrrrrrrrrrr");
        db["origin"] = json!({"kind":"move","source":{
            "database_id":"dbbbbbbbbbbbbbbbbbbb",
            "path":"s3://pgcf-eu/eu-dev/dbbbbbbbbbbbbbbbbbbb/g1-op_aaaaaaaaaaaaaaaaaaaa",
            "backup_id":"20261017T225342",
            "credential":{"id":"crd_rrrrrrrrrrrrrrrrrrrr","expires_at":"2026-10-24T12:00:00.000Z"},
            "end":{"system_identifier":"7431215993172011234","timeline":1,"checkpoint_lsn":"0/3000028",
                   "last_archived_segment":"000000010000000000000002","proven_at":"2026-10-17T22:53:45.664Z"}}});
        db["storage_generation"] = json!(2);
        db["archive"]["path"] =
            json!("s3://pgcf-eu/eu-dev/dbbbbbbbbbbbbbbbbbbb/g2-op_cccccccccccccccccccc");
        let Some(Origin::Move(source, end)) = Entry::parse(&db).unwrap().origin else {
            panic!("a move");
        };
        assert_eq!(source.target_time, None);
        assert_eq!(end.last_segment, "000000010000000000000002");
        assert_eq!(
            (end.timeline, end.system_identifier.as_str()),
            (1, "7431215993172011234")
        );
    }

    #[test]
    fn an_entry_that_breaks_the_contract_is_none() {
        for (key, value) in [
            ("desired_state", json!("paused")),
            ("generation", json!(-1)),
            (
                "roles",
                json!([{"name":"A b","owner":true,"password":"x","revision":1}]),
            ),
            ("origin", json!({"kind":"clone"})),
        ] {
            let mut db = database("dbbbbbbbbbbbbbbbbbbb");
            db[key] = value;
            assert_eq!(Entry::parse(&db), None, "{key}");
        }
        let mut db = database("dbbbbbbbbbbbbbbbbbbb");
        db["resources"]
            .as_object_mut()
            .unwrap()
            .remove("storage_gib");
        assert_eq!(Entry::parse(&db), None);
    }

    #[test]
    fn the_policy_of_the_page_gives_the_rules_of_the_node() {
        let page = vector("NodeDesiredPage", "full-page");
        let policy = Policy::parse(&page["policy"]).unwrap();
        assert_eq!(policy.admission.admission.start_concurrency, 4);
        assert_eq!(policy.admission.admission.cpu_boost_ms, 5000);
        assert!(policy.admission.early_sleep.enabled);
        assert_eq!(policy.storage.reserve_bytes, 6 << 30);
        assert_eq!(policy.backup.wal_jobs, 2);
        assert_eq!(
            (policy.write_bytes_per_second, policy.write_iops),
            (16_000_000, 1000)
        );
        assert!(Policy::parse(&json!({"admission": {}})).is_none());
    }

    #[test]
    fn the_data_event_limits_of_the_policy_are_the_contracts_defaults_when_absent() {
        let page = vector("NodeDesiredPage", "full-page");
        let limit = |field: &str, key: &str| constant("DATA_EVENT_LIMITS")[field][key].as_u64();
        let defaults = EventLimits {
            max_payload_bytes: limit("max_payload_bytes", "default").unwrap(),
            max_outbox_rows: limit("max_outbox_rows", "default").unwrap(),
            emits_per_second: limit("emits_per_second", "default").unwrap() as u32,
        };
        // A policy of an earlier release has no group, and a group may name one value alone.
        let mut policy = page["policy"].clone();
        policy.as_object_mut().unwrap().remove("events");
        assert_eq!(Policy::parse(&policy).unwrap().events, defaults);
        policy["events"] = json!({"emits_per_second": 50});
        assert_eq!(
            Policy::parse(&policy).unwrap().events,
            EventLimits {
                emits_per_second: 50,
                ..defaults
            }
        );
    }

    #[test]
    fn the_data_event_limits_of_the_policy_are_read_and_kept_within_their_bounds() {
        let mut policy = vector("NodeDesiredPage", "full-page")["policy"].clone();
        policy["events"] = json!({
            "max_payload_bytes": 32_768,
            "max_outbox_rows": 5_000_000,
            "emits_per_second": 0,
        });
        assert_eq!(
            Policy::parse(&policy).unwrap().events,
            EventLimits {
                max_payload_bytes: 32_768,
                max_outbox_rows: 1_000_000,
                emits_per_second: 1,
            }
        );
        // A value that is not a number is the default, as an absent one is.
        policy["events"] = json!({"max_payload_bytes": "16384", "max_outbox_rows": -1});
        let read = Policy::parse(&policy).unwrap().events;
        assert_eq!(
            (read.max_payload_bytes, read.max_outbox_rows),
            (16_384, 10_000)
        );
    }
}
