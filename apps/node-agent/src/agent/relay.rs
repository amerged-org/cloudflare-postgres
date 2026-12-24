// SPDX-License-Identifier: Apache-2.0
//! How a standby reaches its primary. PostgreSQL runs in a sandbox without a network, so its WAL
//! receiver connects to a Unix socket in the database's own socket directory. The agent serves
//! that socket, takes only the database's own processes, and carries the bytes to the Edge with
//! the grant of the page (`Dial`). The agent reads none of them: the primary's gateway decides
//! what a stream may do.
use crate::{Error, archive::recovery::STREAM_PORT};
use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    task::{AbortHandle, JoinSet},
};

/// Carries one stream of the standby to the URL with the grant, until either side ends it.
pub type Dial = Arc<
    dyn Fn(String, String, UnixStream) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>
        + Send
        + Sync,
>;
/// One WAL receiver, and room for the one that follows before the last has ended.
const MAX_STREAMS: usize = 4;

/// The socket of one standby. Dropping it ends every stream: a standby that is about to be
/// promoted receives nothing more.
pub(crate) struct Relay {
    task: AbortHandle,
    path: PathBuf,
}
impl Relay {
    /// Serves the socket. `allowed` says whether a process (uid, pid) is the database's own;
    /// `target` gives the URL and the grant of the page as it is when a stream begins.
    pub(crate) fn serve(
        socket_directory: &Path,
        allowed: impl Fn(u32, u32) -> bool + Send + 'static,
        target: impl Fn() -> Option<(String, String)> + Send + 'static,
        dial: Dial,
    ) -> io::Result<Self> {
        let path = socket_directory.join(format!(".s.PGSQL.{STREAM_PORT}"));
        let listener = bind(&path)?;
        let task = tokio::spawn(async move {
            let mut streams = JoinSet::new();
            loop {
                while streams.try_join_next().is_some() {}
                let Ok((stream, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let own = stream.peer_cred().is_ok_and(|peer| {
                    peer.pid()
                        .and_then(|pid| u32::try_from(pid).ok())
                        .is_some_and(|pid| allowed(peer.uid(), pid))
                });
                let Some((url, grant)) = target().filter(|_| own && streams.len() < MAX_STREAMS)
                else {
                    continue;
                };
                let carried = dial(url, grant, stream);
                streams.spawn(async move {
                    if let Err(error) = carried.await {
                        crate::timing::emit_event(serde_json::json!({
                            "event": "replication_stream_failed",
                            "class": crate::diagnostics::error_code(&error),
                        }));
                    }
                });
            }
        })
        .abort_handle();
        Ok(Self { task, path })
    }
}
impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The directory is `0750` for the database's user and the gateway's group; the peer decides.
fn bind(path: &Path) -> io::Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    Ok(listener)
}
