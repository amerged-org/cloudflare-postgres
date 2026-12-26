// SPDX-License-Identifier: Apache-2.0
//! The stream of a standby to its primary: one WebSocket to the Edge with the grant of the page,
//! and the bytes of PostgreSQL's replication protocol in binary messages both ways. The Edge and
//! the primary's gateway verify the grant.
use crate::Error;
use futures_util::{SinkExt, StreamExt};
use reqwest::{Url, header::HeaderValue};
use rustls_pki_types::ServerName;
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

/// How long the Edge and the primary's gateway may take to accept the stream.
const OPEN_BOUND: Duration = Duration::from_secs(15);
/// The longest message either side sends, and how much is read of the socket at once.
const MESSAGE_BYTES: usize = 1 << 20;
const CHUNK_BYTES: usize = 64 << 10;

/// Carries `local` to `url` until either side ends. PostgreSQL's own timeouts on both ends find a
/// connection that died without an end (`settings::REPLICATION_TIMEOUT_SECONDS`).
pub(super) async fn carry(
    tls: Arc<rustls::ClientConfig>,
    url: String,
    grant: String,
    mut local: UnixStream,
) -> Result<(), Error> {
    let url = Url::parse(&url)?;
    let host = url.host_str().ok_or("stream host missing")?.to_string();
    let port = url.port_or_known_default().ok_or("stream port missing")?;
    let mut grant = HeaderValue::from_str(&grant)?;
    grant.set_sensitive(true);
    let mut wss = url;
    wss.set_scheme("wss")
        .map_err(|()| "stream scheme invalid")?;
    let mut request = wss.as_str().into_client_request()?;
    request
        .headers_mut()
        .insert(pgcf_native_protocol::wire("replicationGrantHeader"), grant);
    let mut socket = timeout(OPEN_BOUND, async {
        let tcp = super::socket::connect(&host, port).await?;
        tcp.set_nodelay(true)?;
        let stream = TlsConnector::from(tls)
            .connect(ServerName::try_from(host)?, tcp)
            .await?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MESSAGE_BYTES))
            .max_frame_size(Some(MESSAGE_BYTES));
        let (socket, _) = client_async_with_config(request, stream, Some(config)).await?;
        Ok::<_, Error>(socket)
    })
    .await??;
    let (mut reader, mut writer) = local.split();
    let mut chunk = vec![0; CHUNK_BYTES];
    loop {
        tokio::select! {
            read = reader.read(&mut chunk) => match read? {
                0 => {
                    let _ = socket.close(None).await;
                    return Ok(());
                }
                read => socket.send(Message::binary(chunk[..read].to_vec())).await?,
            },
            message = socket.next() => match message {
                Some(Ok(Message::Binary(bytes))) => writer.write_all(&bytes).await?,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                None | Some(Ok(Message::Close(_))) => return Ok(()),
                Some(Ok(_)) => return Err("stream message is not binary".into()),
                Some(Err(error)) => return Err(error.into()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::request::Transport;

    #[tokio::test]
    async fn the_stream_goes_out_over_ipv4_and_never_reaches_an_edge_over_ipv6() {
        // `localhost` is both families; only its IPv6 address listens.
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let url = url.replace("[::1]", "localhost");
        let tls = Transport::new(rustls::RootCertStore::empty()).unwrap().tls;
        let (local, _postgres) = UnixStream::pair().unwrap();
        tokio::select! {
            _ = listener.accept() => panic!("the stream reached the IPv6 address"),
            ended = carry(tls, url, "grant".into(), local) => assert!(ended.is_err()),
        }
    }
}
