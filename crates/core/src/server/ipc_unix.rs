use interprocess::local_socket::traits::{Listener as _, Stream as _};
use interprocess::local_socket::{GenericFilePath, Listener, ListenerOptions, Stream, ToFsName};
use std::env;
use std::io::ErrorKind;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use crate::cmd::ActivityCmd;
use tracing::{debug, error, info, warn};

use super::ipc_utils::{IpcFacilitator, handle_stream};

/// First set env dir wins; falls back to `/tmp`.
fn env_dir(key: &str) -> String {
    env::var(key).unwrap_or_default()
}

/// Resolve the base socket path before its numeric suffix is appended.
pub(crate) fn get_socket_path() -> String {
    let directory = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .iter()
        .map(|key| env_dir(key))
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| "/tmp".to_string());
    let separator = if directory.ends_with('/') { "" } else { "/" };
    format!("{directory}{separator}discord-ipc")
}

/// Bound listener and the filesystem entry it owns.
struct BoundListener {
    /// Listener that accepts local client connections.
    socket: Listener,
    /// Socket path removed when the listener is dropped.
    path: String,
}

impl Drop for BoundListener {
    fn drop(&mut self) {
        debug!("Cleaning up socket: {}", self.path);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Unix domain socket listener and per-client Discord IPC state.
#[derive(Clone)]
pub struct IpcConnector {
    /// Shared listener, absent when no socket could be bound.
    socket: Option<Arc<Mutex<BoundListener>>>,
    /// Whether this client completed the handshake.
    did_handshake: bool,
    /// Discord application identifier from the handshake.
    pub client_id: String,
    /// Process associated with the client's activity.
    pub pid: u64,
    /// Nonce most recently recorded for the connection.
    pub nonce: String,

    /// Channel that forwards activity commands to the broadcaster.
    event_sender: mpsc::Sender<ActivityCmd>,
}

impl IpcFacilitator for IpcConnector {
    fn handshake(&self) -> bool {
        self.did_handshake
    }

    fn set_handshake(&mut self, handshake: bool) {
        self.did_handshake = handshake;
    }

    fn client_id(&self) -> &str {
        &self.client_id
    }

    fn set_client_id(&mut self, client_id: String) {
        self.client_id = client_id;
    }

    fn pid(&self) -> u64 {
        self.pid
    }

    fn set_pid(&mut self, pid: u64) {
        self.pid = pid;
    }

    fn nonce(&self) -> &str {
        &self.nonce
    }

    fn set_nonce(&mut self, nonce: String) {
        self.nonce = nonce;
    }

    /**
     * Create a new thread that will recieve messages from the socket
     */
    fn start(&mut self) {
        let Some(socket_arc) = self.socket.as_ref().map(Arc::clone) else {
            warn!("IPC connector is disabled (no socket bound), nothing to start");
            return;
        };
        let event_sender = self.event_sender.clone();

        thread::spawn(move || {
            loop {
                // Scope the guard to the accept() call only: a blocking accept
                // holds the mutex while no connection is arriving, and any handler
                // thread that needs the listener must not stall behind it.
                let stream = {
                    let socket_guard = match socket_arc.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => {
                            warn!("Listener lock poisoned, recovering");
                            poisoned.into_inner()
                        }
                    };
                    socket_guard.socket.accept()
                };

                match stream {
                    Ok(mut stream) => {
                        info!("Incoming stream...");

                        // Fresh per-connection state: handshake/client/pid/nonce always
                        // start empty. Nothing leaks from a previous connection, and no
                        // snapshot of the parent's state is shared.
                        let mut conn = Self {
                            socket: Some(Arc::clone(&socket_arc)),
                            did_handshake: false,
                            client_id: String::new(),
                            pid: 0,
                            nonce: String::new(),
                            event_sender: event_sender.clone(),
                        };
                        thread::spawn(move || handle_stream(&mut conn, &mut stream));
                    }
                    Err(err) => {
                        error!("Accept error: {}", err);
                        break;
                    }
                }
            }
        });
    }

    fn event_sender(&mut self) -> &mut mpsc::Sender<ActivityCmd> {
        &mut self.event_sender
    }
}

impl IpcConnector {
    /**
     * Create a socket and return a new `IpcConnector`.
     *
     * When no socket can be bound (every candidate slot is taken), the
     * connector is created disabled: `start` logs and does nothing (no
     * listener, no thread) instead of taking the host process down with it.
     */
    pub fn new(event_sender: mpsc::Sender<ActivityCmd>) -> Self {
        let socket = match Self::create_socket(None) {
            Ok((socket, path)) => Some(Arc::new(Mutex::new(BoundListener { socket, path }))),
            Err(err) => {
                error!("Could not create IPC socket, connector disabled: {}", err);
                None
            }
        };

        Self {
            socket,
            did_handshake: false,
            client_id: String::new(),
            pid: 0,
            nonce: String::new(),
            event_sender,
        }
    }

    /**
     * ACTUALLY create a socket, and return the handle.
     *
     * Returns an `io::Error` (NOT a domain error type) so this backend stays
     * independent of other slices' error enums; callers map it as needed.
     */
    fn create_socket(tries: Option<u8>) -> std::io::Result<(Listener, String)> {
        let socket_path = get_socket_path();
        let tries = tries.unwrap_or_default();
        let socket_path = format!("{socket_path}-{tries}");

        info!("Creating socket: {}", socket_path);

        // `to_fs_name` failures (bad path chars) surface as `io::Error` with a
        // descriptive message instead of aborting.
        let name = socket_path
            .clone()
            .to_fs_name::<GenericFilePath>()
            .map_err(|err| {
                std::io::Error::new(err.kind(), format!("invalid socket path: {err}"))
            })?;
        let listener_options = ListenerOptions::new().name(name.clone());

        let socket = match listener_options.create_sync() {
            Ok(socket) => socket,
            Err(err) => {
                if err.kind() == ErrorKind::AddrInUse {
                    info!(
                        "Socket {} already in use, checking if stale...",
                        socket_path
                    );
                    if Stream::connect(name).is_ok() {
                        warn!("Socket {} is in use by another process", socket_path);
                    } else {
                        info!("Socket {} is stale, removing and retrying...", socket_path);
                        let _ = std::fs::remove_file(&socket_path);
                        let name = socket_path
                            .clone()
                            .to_fs_name::<GenericFilePath>()
                            .map_err(|err| {
                                std::io::Error::new(
                                    err.kind(),
                                    format!("invalid socket path: {err}"),
                                )
                            })?;
                        let listener_options = ListenerOptions::new().name(name);
                        if let Ok(socket) = listener_options.create_sync() {
                            info!("Created IPC socket after cleaning stale: {}", socket_path);
                            return Ok((socket, socket_path));
                        }
                    }
                }

                warn!("Failed to create IPC socket: {}", err);

                if tries < 9 {
                    return Self::create_socket(Some(tries.saturating_add(1)));
                }
                return Err(err);
            }
        };

        info!("Created IPC socket: {}", socket_path);

        Ok((socket, socket_path))
    }
}
