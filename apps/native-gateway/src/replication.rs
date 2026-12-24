// SPDX-License-Identifier: Apache-2.0
//! The stream of a standby on another node: the WAL receiver's replication connection to this
//! node's primary, in binary WebSocket messages. The grant names one replica operation and one
//! storage generation, and the agent's table must name the same, so a stream ends with the
//! operation that made it. It is no client session: it is not counted, wakes nothing, and a
//! quiesce leaves it, because the standby needs the record of the shutdown. It ends with the
//! PostgreSQL behind it, with its operation, or with this gateway.
use crate::{
    budget::{BudgetedStream, MAX_FRAME_BYTES, WireBudget},
    http::{self, HttpHead},
    local,
    transport::{Gateway, session_memory, upgrade, websocket_config},
};
use futures_util::{SinkExt, StreamExt};
use pgcf_native_protocol::{
    agent,
    replication::{self, Grant},
    wire,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{OwnedSemaphorePermit, watch},
    time::timeout,
};
use tokio_tungstenite::{accept_async_with_config, tungstenite::Message};
type Failure = Box<dyn std::error::Error + Send + Sync>;

/// How long the upgrade and the StartupMessage may take, each.
const OPEN_BOUND: Duration = Duration::from_secs(10);
/// How long the end of a stream may take to reach the standby.
const CLOSE_BOUND: Duration = Duration::from_millis(500);
/// PostgreSQL's protocol 3 in a StartupMessage; the minor version is PostgreSQL's to negotiate.
const PROTOCOL_MAJOR: u16 = 3;

/// The table still names the replica operation of the grant. An entry without a writer is a
/// database that stops: PostgreSQL ends the stream itself, after its last record.
fn granted(record: Option<&agent::Database>, grant: &Grant) -> bool {
    record.is_none_or(|record| record.writer.is_none() || names(record, grant))
}
fn names(record: &agent::Database, grant: &Grant) -> bool {
    record
        .replication
        .as_ref()
        .is_some_and(|held| held.operation == grant.op && held.storage_generation == grant.sg)
}

/// The first message is the StartupMessage of a physical replication connection of the standby's
/// role, and nothing else: no SQL, no other role, and the name PostgreSQL waits for.
fn standby_startup(message: &[u8]) -> bool {
    let Some((head, body)) = message.split_first_chunk::<8>() else {
        return false;
    };
    let length = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let major = u16::from_be_bytes([head[4], head[5]]);
    if usize::try_from(length) != Ok(message.len()) || major != PROTOCOL_MAJOR {
        return false;
    }
    let Some(body) = body.strip_suffix(b"\0\0") else {
        return false;
    };
    let fields: Vec<&[u8]> = body.split(|byte| *byte == 0).collect();
    let (pairs, rest) = fields.as_chunks::<2>();
    let only = |name: &str, value: &str| {
        let mut values = pairs.iter().filter(|pair| pair[0] == name.as_bytes());
        values
            .next()
            .is_some_and(|pair| pair[1] == value.as_bytes())
            && values.next().is_none()
    };
    rest.is_empty()
        && only("user", wire("replicationRole"))
        && only("replication", "true")
        && only("application_name", wire("replicationApplication"))
}

pub(crate) async fn serve(
    mut socket: TcpStream,
    head: HttpHead,
    gateway: Arc<Gateway>,
    mut stop: watch::Receiver<bool>,
    handshake_permit: OwnedSemaphorePermit,
) -> Result<(), Failure> {
    if !upgrade(&head) {
        return refuse(&mut socket, 400, "websocket_upgrade_required").await;
    }
    let Ok(grant) = replication::verify(
        head.one(wire("replicationGrantHeader")),
        &gateway.config.keyring.keys,
        &gateway.config.region,
        &gateway.config.node,
        http::now(),
    ) else {
        return refuse(&mut socket, 401, "replication_denied").await;
    };
    let writer = {
        let table = gateway.table.read().await;
        table
            .record(&grant.db)
            .filter(|record| table.synchronized() && !gateway.draining() && names(record, &grant))
            .and_then(|record| record.writer.clone())
    };
    let Some(writer) = writer else {
        return refuse(&mut socket, 503, "replication_unavailable").await;
    };
    let Some(base) = session_memory(&gateway, &grant.db) else {
        return refuse(&mut socket, 503, "memory_capacity").await;
    };
    let Ok(mut postgres) = local::dial(&writer).await else {
        return refuse(&mut socket, 503, "replication_unavailable").await;
    };
    let wire = WireBudget::new(gateway.memory.lease(&grant.db));
    let stream = BudgetedStream::new(socket, head.prefix, head.end, wire.clone(), base);
    let mut websocket = timeout(
        OPEN_BOUND,
        accept_async_with_config(stream, Some(websocket_config())),
    )
    .await??;
    match timeout(OPEN_BOUND, websocket.next()).await? {
        Some(Ok(Message::Binary(bytes))) if standby_startup(&bytes) => {
            let _held = wire.take_message()?;
            postgres.write_all(&bytes).await?;
        }
        _ => {
            let _ = timeout(CLOSE_BOUND, websocket.close(None)).await;
            return Ok(());
        }
    }
    wire.allow_relay();
    drop(handshake_permit);
    let (mut sender, mut receiver) = websocket.split();
    let (mut from_primary, mut to_primary) = postgres.split();
    let records = async {
        let mut read = vec![0; MAX_FRAME_BYTES];
        loop {
            match from_primary.read(&mut read).await {
                Ok(length) if length > 0 => {
                    let message = Message::Binary(read[..length].to_vec().into());
                    if sender.send(message).await.is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
        // PostgreSQL ended the stream: everything it sent has been passed on.
        let _ = timeout(CLOSE_BOUND, sender.close()).await;
    };
    let answers = async {
        while let Some(Ok(message)) = receiver.next().await {
            match message {
                Message::Binary(bytes) => {
                    let Ok(_held) = wire.take_message() else {
                        break;
                    };
                    if to_primary.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                Message::Ping(_) | Message::Pong(_) => {}
                _ => break,
            }
        }
    };
    let ended = async {
        loop {
            // Registered before the table is read, so that a change in between is seen.
            let changed = gateway.table.read().await.changed.clone();
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !granted(gateway.table.read().await.record(&grant.db), &grant) {
                return;
            }
            notified.await;
        }
    };
    tokio::select! {
        () = records => {},
        () = answers => {},
        () = ended => {},
        _ = stop.wait_for(|stopping| *stopping) => {},
    }
    Ok(())
}
async fn refuse(socket: &mut TcpStream, status: u16, error: &str) -> Result<(), Failure> {
    http::reply(socket, status, serde_json::json!({ "error": error })).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn startup(minor: u16, fields: &[&str]) -> Vec<u8> {
        let body = fields.iter().fold(Vec::new(), |mut body, field| {
            body.extend(field.as_bytes());
            body.push(0);
            body
        });
        let mut message = (body.len() as u32 + 9).to_be_bytes().to_vec();
        message.extend(3u16.to_be_bytes());
        message.extend(minor.to_be_bytes());
        message.extend(body);
        message.push(0);
        message
    }

    #[test]
    fn only_the_physical_replication_connection_of_the_standby_passes() {
        let standby = [
            "user",
            "pgcf_replica",
            "database",
            "replication",
            "replication",
            "true",
            "application_name",
            "pgcf_standby",
        ];
        assert!(standby_startup(&startup(0, &standby)));
        assert!(standby_startup(&startup(2, &standby)));
        for (at, value) in [(1, "postgres"), (5, "database"), (7, "other")] {
            let mut other = standby;
            other[at] = value;
            assert!(!standby_startup(&startup(0, &other)), "{value}");
        }
        let twice = [&standby[..], &["user", "postgres"]].concat();
        assert!(!standby_startup(&startup(0, &twice)));
        let mut trailing = startup(0, &standby);
        trailing.push(b'Q');
        assert!(!standby_startup(&trailing));
        assert!(!standby_startup(b"\0\0\0\x08"));
    }
}
