// SPDX-License-Identifier: Apache-2.0
//! Replication over two agents with real PostgreSQL servers that share one archive: what D1 would
//! decide is written into their pages by hand.
use super::{
    Db, Phase,
    real_gateway::{Front, MASTER, NODE, REGION},
    testing::{Rig, eventually, new_entry_json},
};
use crate::{
    link::{Order, Transport, test_server::tls_front},
    machine::Machine,
    node_link::contract_valid,
    postgres::{self, Session},
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    time::Duration,
};

const REPLICA: &str = "op_rrrrrrrrrrrrrrrrrrrr";
const EXPIRES: &str = "2099-01-01T00:00:00.000Z";

struct Pair {
    a: Rig,
    b: Rig,
    id: String,
    /// The entry of the primary, which each step changes and applies.
    primary: Value,
    _looks: Looks,
    /// The grant on the standby's page.
    grant: String,
}
struct Looks([tokio::task::JoinHandle<()>; 2]);
impl Drop for Looks {
    fn drop(&mut self) {
        for look in &self.0 {
            look.abort();
        }
    }
}

fn looks(rig: &Rig) -> tokio::task::JoinHandle<()> {
    let core = rig.core.clone();
    tokio::spawn(async move {
        loop {
            core.replication_pass().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
}
fn primary_part(epoch: u64, synchronous: bool) -> Value {
    json!({"role": "primary", "operation": REPLICA, "epoch": epoch, "synchronous": synchronous})
}
/// The entry of a standby of `of`, in storage generation `storage`.
fn standby_of(of: &Value, storage: u64, epoch: u64, backup_id: &Value) -> Value {
    let id = of["id"].as_str().unwrap();
    let mut db = of.clone();
    db.as_object_mut().unwrap().remove("origin");
    db["generation"] = json!(of["generation"].as_u64().unwrap() + 1);
    db["storage_generation"] = json!(storage);
    db["archive"]["path"] = json!(format!("s3://pgcf-eu/eu-dev/{id}/g{storage}-{REPLICA}"));
    db["replication"] = json!({
        "role": "standby", "operation": REPLICA, "epoch": epoch,
        "source": {"database_id": id, "path": of["archive"]["path"], "backup_id": backup_id,
            "credential": {"id": "crd_rrrrrrrrrrrrrrrrrrrr", "expires_at": EXPIRES}},
        "stream": {"url": "https://edge.example.com/replication", "grant": "r1.a.b"},
    });
    db
}
async fn apply(rig: &Rig, db: &Value, orders: Vec<Order>) {
    rig.core.apply(&Rig::page(vec![db.clone()], orders)).await;
}
fn part(rig: &Rig, id: &str) -> Value {
    let observation = rig.core.pending_observation(id).unwrap_or_default();
    if !observation.is_null() {
        let report = json!({"observed_at": EXPIRES, "databases": [observation], "orders": []});
        assert!(
            contract_valid("NodeObservationReport", &report),
            "{observation}"
        );
    }
    observation["replication"].clone()
}
/// A client's session: its commits wait for the standby as every tenant's do.
async fn client(rig: &Rig, id: &str) -> Session {
    let session = postgres::connect(&rig.machine.layout().socket_directory(id), "postgres", id)
        .await
        .unwrap();
    session.batch("SET synchronous_commit = on").await.unwrap();
    session
}
async fn count(rig: &Rig, id: &str) -> i64 {
    client(rig, id)
        .await
        .query("SELECT count(*) FROM writes", &[])
        .await
        .unwrap()[0]
        .get(0)
}

/// The node's current release, whose gateway only runs once it is started.
fn release(rig: &Rig, id: &str) {
    let bin = rig.machine.layout().bin();
    std::fs::create_dir_all(bin.join(id)).unwrap();
    std::fs::write(bin.join(id).join(crate::update::GATEWAY), id).unwrap();
    let _ = std::fs::remove_file(bin.join("current"));
    std::os::unix::fs::symlink(bin.join(id), bin.join("current")).unwrap();
}

impl Pair {
    /// Two nodes that reach the same archive, and a database on the first.
    async fn new(label: &str) -> Option<Self> {
        let a = Rig::new(&format!("{label}-a")).await?;
        let b = Rig::new(&format!("{label}-b")).await?;
        for rig in [&a, &b] {
            release(rig, "r1");
            rig.machine.gateway_started();
        }
        let objects = a.fixture.store_directory().join("objects");
        std::fs::create_dir_all(&objects).unwrap();
        std::os::unix::fs::symlink(&objects, b.fixture.store_directory().join("objects")).unwrap();
        let mut primary = new_entry_json();
        primary["sleep_after_seconds"] = Value::Null;
        a.deliver(primary["archive"]["path"].as_str().unwrap(), "read_write");
        let (entry, _) = a.create_from(&primary).await;
        primary.as_object_mut().unwrap().remove("origin");
        client(&a, &entry.id)
            .await
            .batch("CREATE TABLE writes (id int PRIMARY KEY); INSERT INTO writes VALUES (0)")
            .await
            .unwrap();
        let looks = Looks([looks(&a), looks(&b)]);
        Some(Self {
            a,
            b,
            id: entry.id,
            primary,
            _looks: looks,
            grant: "r1.a.b".into(),
        })
    }
    fn socket(rig: &Rig, id: &str) -> std::path::PathBuf {
        rig.machine
            .layout()
            .socket_directory(id)
            .join(".s.PGSQL.5432")
    }
    /// Makes `to` the synchronous standby of `from`, whose entry is `self.primary`, and gives the
    /// standby's entry.
    async fn replicate(&mut self, back: bool, storage: u64, epoch: u64) -> Value {
        let id = self.id.clone();
        let mut primary = self.primary.clone();
        primary["replication"] = primary_part(epoch, false);
        let (from, to) = self.nodes(back);
        apply(from, &primary, vec![]).await;
        let db = from.core.db(&id);
        eventually(60, "the primary to be able to stream", || {
            part(from, &id)["restart_pending"] == false && db.phase() == Phase::Ready
        })
        .await;
        let backup = db.state().unwrap().backup.unwrap().backup_id;
        let mut standby = standby_of(&self.primary, storage, epoch, &json!(backup));
        standby["replication"]["stream"]["grant"] = json!(self.grant);
        let source = self.primary["archive"]["path"].as_str().unwrap();
        to.deliver(source, "read_only");
        to.deliver(standby["archive"]["path"].as_str().unwrap(), "read_write");
        to.sink.reach(Some(Self::socket(from, &id)));
        apply(to, &standby, vec![]).await;
        let follower = to.core.db(&id);
        eventually(90, "the standby to stream and to have its backup", || {
            assert_ne!(
                follower.phase(),
                Phase::Error,
                "{:?}",
                follower.view().error
            );
            part(to, &id)["streaming"] == true
                && follower.state().is_some_and(|s| s.backup.is_some())
        })
        .await;
        primary["replication"] = primary_part(epoch + 1, true);
        apply(from, &primary, vec![]).await;
        eventually(60, "the primary to be synchronous", || {
            part(from, &id)["synchronous"] == true
        })
        .await;
        self.primary = primary;
        standby
    }
    fn nodes(&self, back: bool) -> (&Rig, &Rig) {
        if back {
            (&self.b, &self.a)
        } else {
            (&self.a, &self.b)
        }
    }
}

/// The next entry of a standby that is told to promote.
fn promoted(standby: &Value, epoch: u64, end: Option<Value>) -> Value {
    let mut db = standby.clone();
    db["generation"] = json!(db["generation"].as_u64().unwrap() + 1);
    db["replication"]["epoch"] = json!(epoch);
    db["replication"]["promote"] = json!({"operation": "op_pppppppppppppppppppp"});
    if let Some(end) = end {
        db["replication"]["promote"]["end"] = end;
    }
    db
}
fn serving(mut db: Value) -> Value {
    db.as_object_mut().unwrap().remove("replication");
    db
}
async fn ready(db: &Arc<Db>, what: &str) {
    eventually(90, what, || {
        assert_ne!(db.phase(), Phase::Error, "{:?}", db.view().error);
        db.phase() == Phase::Ready
    })
    .await;
}

/// The whole life: a standby is built, every acknowledged write is on it, a primary that is cut
/// off acknowledges nothing, the fenced primary's standby serves all of them, the old node
/// rejoins from the promoted generation's own archive, and a planned switchover brings it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acknowledged_writes_survive_a_failover_a_rejoin_and_a_switchover_back() {
    let Some(mut pair) = Pair::new("ha").await else {
        return;
    };
    let id = pair.id.clone();
    let standby = pair.replicate(false, 2, 1).await;
    let (on_a, on_b) = (pair.a.core.db(&id), pair.b.core.db(&id));
    assert_eq!(on_b.phase(), Phase::Standby);

    // A client writes one row after another and notes what was acknowledged.
    let acknowledged = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let session = client(&pair.a, &id).await;
        let (acknowledged, stop) = (acknowledged.clone(), stop.clone());
        tokio::spawn(async move {
            for id in 1.. {
                if stop.load(Ordering::SeqCst)
                    || session
                        .batch(&format!("INSERT INTO writes VALUES ({id})"))
                        .await
                        .is_err()
                {
                    return;
                }
                acknowledged.lock().unwrap().push(id);
            }
        })
    };
    let written = || acknowledged.lock().unwrap().len();
    eventually(30, "some writes", || written() > 200).await;

    // The nodes lose each other: the primary stops acknowledging, and says why.
    pair.b.sink.reach(None);
    eventually(30, "the primary to miss its standby", || {
        part(&pair.a, &id)["stream"] == "absent"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let held = written();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        written(),
        held,
        "a write was acknowledged without its standby"
    );

    // The page alone never makes a second writer: without the order the standby stays one.
    assert_eq!(on_b.phase(), Phase::Standby);

    // D1 fences the old primary, has its answer, and then orders the promotion.
    let fence = format!("op_{}", "f".repeat(20));
    pair.a
        .core
        .apply(&Rig::page(
            vec![],
            vec![Order::Superseded {
                operation: fence.clone(),
                database: id.clone(),
                storage_generation: 1,
                remove_volume: false,
            }],
        ))
        .await;
    eventually(30, "the old primary to be fenced", || {
        pair.a.core.pending_order(&fence).is_some()
    })
    .await;
    assert_eq!(pair.a.core.pending_order(&fence).unwrap()["status"], "done");
    assert_eq!(on_a.phase(), Phase::Retired);
    assert!(!pair.a.machine.unit(&id).await.unwrap().active.awake());
    stop.store(true, Ordering::SeqCst);
    let _ = writer.await;
    let order = promoted(&standby, 3, None);
    apply(&pair.b, &order, vec![]).await;
    ready(&on_b, "the promotion").await;
    let session = client(&pair.b, &id).await;
    let rows = session
        .query("SELECT id FROM writes ORDER BY id", &[])
        .await
        .unwrap();
    let rows: Vec<i32> = rows.iter().map(|row| row.get(0)).collect();
    let lost: Vec<i32> = acknowledged
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|id| rows.binary_search(id).is_err())
        .collect();
    assert!(lost.is_empty(), "lost acknowledged writes: {lost:?}");
    session
        .batch("INSERT INTO writes VALUES (1000000)")
        .await
        .unwrap();
    let observation = pair.b.observed(&id, "ready").await;
    assert_eq!(observation["storage_generation"], 2);
    assert!(observation.get("replication").is_none());

    // The old primary never comes back, whatever its page says.
    let stale = pair.primary.clone();
    apply(&pair.a, &stale, vec![]).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(on_a.phase(), Phase::Retired);

    // The old node rejoins as the standby of the new primary, built from the archive of the
    // promoted generation.
    pair.primary = serving(order);
    let rows = count(&pair.b, &id).await;
    let standby = pair.replicate(true, 3, 4).await;
    client(&pair.b, &id)
        .await
        .batch("INSERT INTO writes VALUES (1000001)")
        .await
        .unwrap();

    // A planned switchover: the primary proves its sleep, and the standby takes over at its end. That
    // covers the commit of a session that waits for nobody.
    client(&pair.b, &id)
        .await
        .batch("SET synchronous_commit = off; INSERT INTO writes VALUES (1000002)")
        .await
        .unwrap();
    let turn = format!("op_{}", "v".repeat(20));
    let mut primary = pair.primary.clone();
    primary["replication"]["turn"] = json!(turn);
    apply(
        &pair.b,
        &primary,
        vec![Order::Move {
            operation: turn.clone(),
            database: id.clone(),
            storage_generation: 2,
        }],
    )
    .await;
    eventually(60, "the primary to sleep", || {
        pair.b.core.pending_order(&turn).is_some()
    })
    .await;
    assert_eq!(
        pair.b.core.pending_order(&turn).unwrap()["status"],
        "done",
        "{:?}",
        pair.b.core.pending_order(&turn)
    );
    let end = on_b.state().unwrap().record.expect("a proven sleep");
    // The proof names the order that holds it, so that it counts for no other.
    let slept = part(&pair.b, &id);
    assert_eq!(
        (&slept["held_by"], &slept["epoch"]),
        (&json!(turn), &json!(5))
    );
    // It holds its wakes while the switchover is open.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(on_b.phase(), Phase::Asleep);
    apply(
        &pair.a,
        &promoted(&standby, 6, Some(serde_json::to_value(end).unwrap())),
        vec![],
    )
    .await;
    ready(&on_a, "the switchover").await;
    assert_eq!(count(&pair.a, &id).await, rows + 2);
}

/// A standby that does not hold the proven end of its primary refuses for good, and a primary
/// whose standby is withdrawn goes on alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_standby_refuses_an_end_it_does_not_hold_and_a_withdrawn_one_frees_the_primary() {
    let Some(mut pair) = Pair::new("ha-refuse").await else {
        return;
    };
    let id = pair.id.clone();
    let standby = pair.replicate(false, 2, 1).await;
    let on_b = pair.b.core.db(&id);
    let identity = part(&pair.b, &id);
    let end = json!({
        "system_identifier": "7431215993172011234", "timeline": 1,
        "checkpoint_lsn": identity["received_lsn"],
        "last_archived_segment": "000000010000000000000001",
        "proven_at": "2026-10-17T22:53:45.664Z",
    });
    let order = promoted(&standby, 3, Some(end));
    apply(&pair.b, &order, vec![]).await;
    eventually(30, "the refusal", || {
        part(&pair.b, &id)["refusal"] == "identity_mismatch"
    })
    .await;
    assert_eq!(part(&pair.b, &id)["epoch"], 3);
    // The refusal is on disk: a restarted agent that still reads the order does not promote.
    assert!(
        on_b.state()
            .unwrap()
            .replication
            .is_some_and(|held| held.refused.as_deref() == Some("identity_mismatch"))
    );
    assert_eq!(on_b.phase(), Phase::Standby);

    // A lower epoch changes nothing: the primary stays synchronous and blocks.
    pair.b.sink.reach(None);
    let session = client(&pair.a, &id).await;
    let mut stale = pair.primary.clone();
    stale["replication"] = primary_part(1, false);
    apply(&pair.a, &stale, vec![]).await;
    let blocked = tokio::time::timeout(
        Duration::from_secs(2),
        session.batch("INSERT INTO writes VALUES (1)"),
    )
    .await;
    assert!(blocked.is_err(), "acknowledged without a standby");
    drop(session);
    // So does a page that says nothing of the replica.
    apply(&pair.a, &serving(pair.primary.clone()), vec![]).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        pair.a
            .core
            .db(&id)
            .state()
            .unwrap()
            .replication
            .is_some_and(|held| held.synchronous)
    );
    // D1 withdraws the standby: the writes go on.
    let mut withdrawn = pair.primary.clone();
    withdrawn["replication"] = primary_part(3, false);
    apply(&pair.a, &withdrawn, vec![]).await;
    eventually(30, "the primary to go on alone", || {
        part(&pair.a, &id)["epoch"] == 3 && part(&pair.a, &id)["synchronous"] == false
    })
    .await;
    client(&pair.a, &id)
        .await
        .batch("INSERT INTO writes VALUES (2)")
        .await
        .unwrap();
}

/// An order to promote that came late, that was repeated after a restart, or that was taken back
/// while the standby worked on it, never makes a second writer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_order_to_promote_that_was_overtaken_promotes_nothing() {
    let Some(mut pair) = Pair::new("ha-overtaken").await else {
        return;
    };
    let id = pair.id.clone();
    let standby = pair.replicate(false, 2, 1).await;
    let recovering = |rig: &Rig| {
        let socket = rig.machine.layout().socket_directory(&id);
        async move {
            let session = postgres::agent(&socket).await.unwrap();
            let rows = session.query("SELECT pg_is_in_recovery()", &[]).await;
            rows.unwrap()[0].get::<_, bool>(0)
        }
    };
    // D1 raises the generation only when the promotion is done, so every page here has the same.
    let order = |epoch: u64, end: Option<Value>| {
        let mut db = promoted(&standby, epoch, end);
        db["generation"] = standby["generation"].clone();
        db
    };
    let at = |epoch: u64| {
        let mut db = standby.clone();
        db["replication"]["epoch"] = json!(epoch);
        db
    };
    // An end no WAL reaches: the standby replays and waits for it, with the order in its hands.
    let identity = part(&pair.b, &id);
    let far = json!({
        "system_identifier": identity["system_identifier"], "timeline": 1,
        "checkpoint_lsn": "7F/0",
        "last_archived_segment": "000000010000007F00000000",
        "proven_at": "2026-10-17T22:53:45.664Z",
    });
    apply(&pair.b, &order(3, Some(far)), vec![]).await;
    let on_b = pair.b.core.db(&id);
    eventually(30, "the standby to have the order", || {
        on_b.state().unwrap().replication.unwrap().epoch == 3
    })
    .await;
    // It holds the database's flow for as long as it waits.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(on_b.lock.try_lock().is_err(), "the standby does not wait");
    // Taken back meanwhile: it is not refused either, because nobody asks any more.
    apply(&pair.b, &at(4), vec![]).await;
    eventually(30, "the next epoch", || part(&pair.b, &id)["epoch"] == 4).await;
    let held = on_b.state().unwrap().replication.unwrap();
    assert_eq!((held.epoch, held.refused), (4, None));

    // The same order without an end promotes at once if it is obeyed. It is late.
    let late = order(3, None);
    apply(&pair.b, &late, vec![]).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(on_b.phase(), Phase::Standby);
    assert!(recovering(&pair.b).await);
    // One of another replica of the database is no order for this one.
    let mut other = order(9, None);
    other["replication"]["operation"] = json!(format!("op_{}", "z".repeat(20)));
    apply(&pair.b, &other, vec![]).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(on_b.phase(), Phase::Standby);
    assert!(recovering(&pair.b).await);

    // The agent restarts and reads the late order first.
    let socket = Pair::socket(&pair.a, &id);
    let Pair { a, b, _looks, .. } = pair;
    drop((_looks, on_b));
    let b = b.restart().await;
    b.sink.reach(Some(socket));
    b.deliver(
        standby["replication"]["source"]["path"].as_str().unwrap(),
        "read_only",
    );
    b.deliver(standby["archive"]["path"].as_str().unwrap(), "read_write");
    let _looks = Looks([looks(&a), looks(&b)]);
    apply(&b, &late, vec![]).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(recovering(&b).await);
    assert_ne!(b.core.db(&id).phase(), Phase::Ready);
    // The newest order is obeyed.
    apply(&b, &order(5, None), vec![]).await;
    ready(&b.core.db(&id), "the promotion of the newest order").await;
    assert_eq!(count(&b, &id).await, 1);
}

/// A primary that went on alone is not synchronous again before its standby holds what it
/// acknowledged meanwhile, though the standby streams and once held everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_armed_again_waits_for_the_writes_it_acknowledged_alone() {
    let Some(mut pair) = Pair::new("ha-rearm").await else {
        return;
    };
    let id = pair.id.clone();
    pair.replicate(false, 2, 1).await;
    let at = |epoch: u64, synchronous: bool| {
        let mut db = pair.primary.clone();
        db["replication"] = primary_part(epoch, synchronous);
        db
    };
    // The standby's receiver stands still: its stream stays open and flushes nothing more.
    let receiver: i32 = client(&pair.b, &id)
        .await
        .query("SELECT pid FROM pg_stat_wal_receiver", &[])
        .await
        .unwrap()[0]
        .get(0);
    let signal = |name: &str| {
        assert!(
            std::process::Command::new("kill")
                .args([name, &receiver.to_string()])
                .status()
                .unwrap()
                .success()
        );
    };
    signal("-STOP");
    apply(&pair.a, &at(3, false), vec![]).await;
    eventually(30, "the primary to go on alone", || {
        part(&pair.a, &id)["epoch"] == 3
    })
    .await;
    client(&pair.a, &id)
        .await
        .batch("INSERT INTO writes VALUES (1)")
        .await
        .unwrap();
    apply(&pair.a, &at(4, true), vec![]).await;
    eventually(30, "the primary to be told", || {
        part(&pair.a, &id)["epoch"] == 4
    })
    .await;
    for _ in 0..30 {
        let said = part(&pair.a, &id);
        assert_eq!(said["stream"], "streaming");
        assert_eq!(said["synchronous"], false, "the standby lacks a write");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    signal("-CONT");
    eventually(30, "the primary to be synchronous", || {
        part(&pair.a, &id)["synchronous"] == true
    })
    .await;
    assert_eq!(count(&pair.b, &id).await, 2);
}

/// The grant the API signs for the standby on another node.
fn signed_grant(database: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use hmac::{Hmac, KeyInit, Mac};
    let now = super::now_ms() / 1000;
    let claims = json!({
        "v": 1, "db": database, "rg": REGION, "kid": "test", "iat": now, "exp": now + 600,
        "node": NODE, "gw": "https://gateway.example/pg", "standby": "nod_bbbbbbbbbbbbbbbbbbbb",
        "op": REPLICA, "sg": 1,
    });
    let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
    let key = pgcf_native_protocol::route::derive_node_key(&MASTER, NODE).unwrap();
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&key).unwrap();
    mac.update(pgcf_native_protocol::wire("replicationGrantSignatureDomain").as_bytes());
    mac.update(payload.as_bytes());
    format!(
        "{}.{payload}.{}",
        pgcf_native_protocol::wire("replicationGrantPrefix"),
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    )
}

/// The whole way of the stream: PostgreSQL's receiver, the agent's socket and dialer, TLS, the
/// real gateway of the primary's node and its agent's table. A gateway that restarts holds the
/// commits until the standby is back, and nothing acknowledged is missing after a failover.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_standby_streams_through_the_real_gateway_and_over_its_restart() {
    let Some(mut pair) = Pair::new("ha-gateway").await else {
        return;
    };
    let id = pair.id.clone();
    pair.grant = signed_grant(&id);
    let front = Front::start(&pair.a).await;
    let target = Arc::new(AtomicU16::new(front.port));
    let (port, roots, edge) = tls_front(target.clone()).await;
    let dial = Transport::new(roots).unwrap().replication_dial();
    *pair.b.sink.dial.lock().unwrap() = Some(Arc::new(move |_page, grant, local| {
        dial(
            format!("https://localhost:{port}/replication"),
            grant,
            local,
        )
    }));
    let standby = pair.replicate(false, 2, 1).await;
    let session = client(&pair.a, &id).await;
    session
        .batch("INSERT INTO writes SELECT generate_series(1, 20000)")
        .await
        .unwrap();

    drop(front);
    let held = tokio::time::timeout(
        Duration::from_secs(3),
        session.batch("INSERT INTO writes VALUES (20001)"),
    );
    assert!(held.await.is_err(), "acknowledged without the standby");
    let front = Front::start(&pair.a).await;
    target.store(front.port, Ordering::SeqCst);
    // The statement that waited is not repeated; the next one finds the standby.
    client(&pair.a, &id)
        .await
        .batch("INSERT INTO writes VALUES (20002)")
        .await
        .unwrap();

    let fence = format!("op_{}", "f".repeat(20));
    let order = Order::Superseded {
        operation: fence.clone(),
        database: id.clone(),
        storage_generation: 1,
        remove_volume: false,
    };
    pair.a.core.apply(&Rig::page(vec![], vec![order])).await;
    eventually(30, "the old primary to be fenced", || {
        pair.a.core.pending_order(&fence).is_some()
    })
    .await;
    apply(&pair.b, &promoted(&standby, 3, None), vec![]).await;
    ready(&pair.b.core.db(&id), "the promotion").await;
    assert_eq!(count(&pair.b, &id).await, 20_003);
    edge.abort();
}

/// A gateway serves on over a release, and one from before replication would end its channel over a
/// table that names a part: every database of the node would lose its writer. So the first part
/// waits for the release's own gateway, and says so. A gateway that a later release leaves running
/// knows replication and changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_takes_no_part_while_the_gateway_of_an_earlier_release_runs() {
    let Some(pair) = Pair::new("ha-old-gateway").await else {
        return;
    };
    let (rig, id) = (&pair.a, &pair.id);
    release(rig, "r2");
    let mut primary = pair.primary.clone();
    primary["replication"] = primary_part(1, false);
    apply(rig, &primary, vec![]).await;
    let told = || rig.core.gateway.get(id).unwrap().replication.is_some();
    eventually(30, "the primary to say what it waits for", || {
        part(rig, id)["gateway_pending"] == true
    })
    .await;
    assert!(!told());
    assert!(rig.core.db(id).state().unwrap().replication.is_none());
    assert_eq!(rig.core.db(id).phase(), Phase::Ready);

    rig.machine.gateway_started();
    eventually(90, "the part once the gateway is replaced", || {
        part(rig, id)["gateway_pending"] == false && told()
    })
    .await;
    release(rig, "r3");
    primary["replication"] = primary_part(2, false);
    apply(rig, &primary, vec![]).await;
    eventually(30, "the next epoch beside the gateway of r2", || {
        part(rig, id)["epoch"] == 2 && part(rig, id)["gateway_pending"] == false && told()
    })
    .await;
}

/// Each release restarts the agent. Both parts are taken up as they run, neither is served, slept
/// or promoted for it, and a PostgreSQL that dies is started again in the part it had.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_parts_survive_a_restart_of_the_agent_and_of_postgres() {
    let Some(mut pair) = Pair::new("ha-restart").await else {
        return;
    };
    let id = pair.id.clone();
    let standby = pair.replicate(false, 2, 1).await;
    let primary = pair.primary.clone();
    // `None` while there is no whole file: a recovery removes the one a crash left.
    let postmaster = |rig: &Rig| {
        let file = walk(&rig.machine.layout().volume(&id))?;
        let text = std::fs::read_to_string(file).ok()?;
        text.lines().next().map(String::from)
    };
    let before = (postmaster(&pair.a), postmaster(&pair.b));
    assert!(before.0.is_some() && before.1.is_some());
    let socket = Pair::socket(&pair.a, &id);
    let Pair { a, b, _looks, .. } = pair;
    drop(_looks);
    let (a, b) = (a.restart().await, b.restart().await);
    b.sink.reach(Some(socket));
    let source = primary["archive"]["path"].as_str().unwrap();
    a.deliver(source, "read_write");
    b.deliver(source, "read_only");
    b.deliver(standby["archive"]["path"].as_str().unwrap(), "read_write");
    let _looks = Looks([looks(&a), looks(&b)]);
    // The page the standby had first, with the epoch the primary has: nothing new for either.
    apply(&a, &primary, vec![]).await;
    apply(&b, &standby, vec![]).await;
    let synchronous = || {
        part(&a, &id)["synchronous"] == true
            && part(&b, &id)["streaming"] == true
            && b.core.db(&id).phase() == Phase::Standby
    };
    eventually(60, "both parts after the agents' restart", synchronous).await;
    assert_eq!(before, (postmaster(&a), postmaster(&b)), "a unit restarted");
    client(&a, &id)
        .await
        .batch("INSERT INTO writes VALUES (1)")
        .await
        .unwrap();

    for (rig, other) in [(&b, "the standby"), (&a, "the primary")] {
        let pid = postmaster(rig);
        rig.machine.crash(&id);
        rig.core.watch_pass().await;
        eventually(90, &format!("both parts after {other} died"), || {
            postmaster(rig).is_some_and(|now| Some(now) != pid) && synchronous()
        })
        .await;
    }
    client(&a, &id)
        .await
        .batch("INSERT INTO writes VALUES (2)")
        .await
        .unwrap();
    assert_eq!(count(&b, &id).await, 3);
}
/// The `postmaster.pid` below `directory`.
fn walk(directory: &std::path::Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .find_map(|entry| {
            let path = entry.path();
            if entry.file_name() == "postmaster.pid" {
                Some(path)
            } else if entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry.file_name() != "base"
            {
                walk(&path)
            } else {
                None
            }
        })
}

/// Between the proof of a switchover and its end only the hold of the old primary keeps two nodes
/// from serving the database. It stands over a restart of the agent and over a page that was read
/// before the order, and ends only with a page of a later decision that names no open turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_held_for_a_switchover_stays_down_until_a_later_decision_frees_it() {
    let Some(mut pair) = Pair::new("ha-held").await else {
        return;
    };
    let id = pair.id.clone();
    pair.replicate(false, 2, 1).await;
    let turn = format!("op_{}", "v".repeat(20));
    let order = || {
        vec![Order::Move {
            operation: turn.clone(),
            database: id.clone(),
            storage_generation: 1,
        }]
    };
    let before = pair.primary.clone();
    let at = |epoch: u64, open: bool| {
        let mut db = before.clone();
        db["replication"] = primary_part(epoch, true);
        if open {
            db["replication"]["turn"] = json!(turn);
        }
        db
    };
    apply(&pair.a, &at(2, true), order()).await;
    eventually(60, "the primary to sleep", || {
        pair.a.core.pending_order(&turn).is_some()
    })
    .await;
    assert_eq!(pair.a.core.pending_order(&turn).unwrap()["status"], "done");
    let down = |rig: &Rig, what: &str| {
        let (db, what) = (rig.core.db(&id), what.to_string());
        async move {
            for _ in 0..30 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(
                    matches!(db.phase(), Phase::Asleep),
                    "{:?} after {what}",
                    db.phase()
                );
            }
        }
    };
    // A page that was read before the turn began and is applied after it.
    apply(&pair.a, &before, vec![]).await;
    down(&pair.a, "an older page").await;

    let Pair { a, b, _looks, .. } = pair;
    drop(_looks);
    let a = a.restart().await;
    a.deliver(before["archive"]["path"].as_str().unwrap(), "read_write");
    let _looks = Looks([looks(&a), looks(&b)]);
    apply(&a, &before, vec![]).await;
    down(&a, "a restart and an older page").await;
    assert_eq!(part(&a, &id)["held_by"], json!(turn));
    // The standby is being promoted: the epoch is a later one, and the turn is open.
    apply(&a, &at(3, true), vec![]).await;
    down(&a, "the page of the promotion").await;
    // The order alone holds it too, for a page of an API that does not name the turn.
    apply(&a, &at(3, false), order()).await;
    down(&a, "the order").await;

    // D1 gave the switchover up: the primary serves again.
    apply(&a, &at(4, false), vec![]).await;
    ready(&a.core.db(&id), "the primary to serve again").await;
    assert_eq!(count(&a, &id).await, 1);
    assert!(
        a.core
            .db(&id)
            .state()
            .unwrap()
            .replication
            .is_some_and(|held| held.epoch >= 2)
    );
}

/// A held primary whose record no longer stands after a restart is not recovered beside a standby
/// that may be promoted from the proof it gave, and takes the proof not back. Freed, it is
/// recovered and serves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_primary_without_its_record_runs_nothing_until_it_is_freed() {
    let Some(mut pair) = Pair::new("ha-held-unproven").await else {
        return;
    };
    let id = pair.id.clone();
    pair.replicate(false, 2, 1).await;
    let turn = format!("op_{}", "v".repeat(20));
    let order = || {
        vec![Order::Move {
            operation: turn.clone(),
            database: id.clone(),
            storage_generation: 1,
        }]
    };
    let at = |epoch: u64, open: bool| {
        let mut db = pair.primary.clone();
        db["replication"] = primary_part(epoch, true);
        if open {
            db["replication"]["turn"] = json!(turn);
        }
        db
    };
    let (open, freed) = (at(2, true), at(3, false));
    apply(&pair.a, &open, order()).await;
    eventually(60, "the primary to sleep", || {
        pair.a.core.pending_order(&turn).is_some()
    })
    .await;
    let db = pair.a.core.db(&id);
    pair.a
        .core
        .save_state(&db, |state| state.record = None)
        .unwrap();
    let Pair { a, b, _looks, .. } = pair;
    drop((_looks, db));
    let a = a.restart().await;
    a.deliver(open["archive"]["path"].as_str().unwrap(), "read_write");
    let _looks = Looks([looks(&a), looks(&b)]);
    apply(&a, &open, order()).await;
    eventually(30, "the order to be answered again", || {
        a.core.pending_order(&turn).is_some()
    })
    .await;
    assert_eq!(a.core.pending_order(&turn).unwrap()["status"], "done");
    for _ in 0..30 {
        assert_eq!(a.core.db(&id).phase(), Phase::Unproven);
        assert!(!a.machine.unit(&id).await.unwrap().active.awake());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    apply(&a, &freed, vec![]).await;
    ready(&a.core.db(&id), "the recovered primary").await;
    assert_eq!(count(&a, &id).await, 1);
}

/// D1 gives a switchover up after ten minutes, and its order may reach the node only then: with a
/// page that was read before, or after a restart that forgot which orders were taken. It stops
/// nothing, holds nothing and answers nothing. An order that comes before the page of its turn
/// waits for that page, and no order takes the hold of another.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_counts_only_for_the_open_turn_of_its_replica_and_epoch() {
    let Some(mut pair) = Pair::new("ha-late-move").await else {
        return;
    };
    let id = pair.id.clone();
    pair.replicate(false, 2, 1).await;
    let [first, second] = ["v", "w"].map(|name| format!("op_{}", name.repeat(20)));
    let order = |operation: &str| {
        vec![Order::Move {
            operation: operation.to_string(),
            database: id.clone(),
            storage_generation: 1,
        }]
    };
    let before = pair.primary.clone();
    let at = |epoch: u64, turn: Option<&str>| {
        let mut db = before.clone();
        db["replication"] = primary_part(epoch, true);
        if let Some(turn) = turn {
            db["replication"]["turn"] = json!(turn);
        }
        db
    };
    let another = {
        let mut db = at(3, Some(&first));
        db["replication"]["operation"] = json!(format!("op_{}", "z".repeat(20)));
        db
    };
    let nothing = |rig: &Rig, what: &str| {
        let (core, id, first, what) = (
            rig.core.clone(),
            id.clone(),
            first.clone(),
            what.to_string(),
        );
        async move {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(core.db(&id).phase(), Phase::Ready, "{what}");
                assert!(core.pending_order(&first).is_none(), "{what}");
                let state = core.db(&id).state().unwrap();
                assert_eq!(state.replication.unwrap().held_by, None, "{what}");
            }
        }
    };

    // The order overtakes the page of its turn.
    apply(&pair.a, &before, order(&first)).await;
    nothing(&pair.a, "an order before its turn").await;
    // D1 gave the turn up, and the primary has taken the next epoch.
    apply(&pair.a, &at(3, None), vec![]).await;
    eventually(30, "the next epoch", || part(&pair.a, &id)["epoch"] == 3).await;
    let late = [
        (at(3, None), "a late order on the next epoch's page"),
        (at(2, Some(&first)), "a late page with its order"),
        (at(3, Some(&second)), "the order of another turn"),
        (another, "the turn of another replica"),
    ];
    for (page, what) in &late {
        apply(&pair.a, page, order(&first)).await;
        nothing(&pair.a, what).await;
    }
    let Pair { a, b, _looks, .. } = pair;
    drop(_looks);
    let a = a.restart().await;
    a.deliver(before["archive"]["path"].as_str().unwrap(), "read_write");
    let _looks = Looks([looks(&a), looks(&b)]);
    apply(&a, &at(3, None), vec![]).await;
    ready(&a.core.db(&id), "the primary after a restart").await;
    for (page, what) in &late {
        apply(&a, page, order(&first)).await;
        nothing(&a, &format!("{what}, after a restart")).await;
    }

    // The turn that is open is obeyed, also after a page that had its order and not the turn.
    apply(&a, &at(3, None), order(&second)).await;
    apply(&a, &at(3, Some(&second)), order(&second)).await;
    eventually(60, "the primary to sleep", || {
        a.core.pending_order(&second).is_some()
    })
    .await;
    assert_eq!(a.core.pending_order(&second).unwrap()["status"], "done");
    let db = a.core.db(&id);
    let held = || db.state().unwrap().replication.unwrap();
    assert_eq!((held().held_by, held().epoch), (Some(second.clone()), 3));
    let turn = Some((REPLICA.to_string(), 3));
    for (page, what) in &late {
        apply(&a, page, order(&first)).await;
        assert!(a.core.hold_primary(&db, &first, turn.as_ref()).is_err());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(held().held_by.as_ref(), Some(&second), "{what}");
        assert_eq!(db.phase(), Phase::Asleep, "{what}");
        assert!(a.core.pending_order(&first).is_none(), "{what}");
    }
    apply(&a, &at(4, None), vec![]).await;
    ready(&db, "the primary to serve again").await;
    // A sleep that a later page overtook holds nothing.
    assert!(a.core.hold_primary(&db, &second, turn.as_ref()).is_err());
    assert_eq!(held().held_by, None);
}
