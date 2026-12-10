use interprocess::local_socket::traits::Listener as _;
use interprocess::local_socket::{Listener, ListenerOptions, ToFsName};
use interprocess::os::windows::local_socket::{ListenerOptionsExt, NamedPipe};
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use crate::cmd::ActivityCmd;
use tracing::{error, info, warn};

use super::ipc_utils::{IpcFacilitator, handle_stream};

/// Named pipe listener and per-client Discord IPC state.
#[derive(Clone)]
pub struct IpcConnector {
    /// Shared listener, absent when no pipe could be bound.
    socket: Option<Arc<Mutex<Listener>>>,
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
        let socket_arc = match self.socket.as_ref() {
            Some(arc) => Arc::clone(arc),
            None => {
                warn!("IPC connector is disabled (no pipe bound), nothing to start");
                return;
            }
        };
        let event_sender = self.event_sender.clone();

        std::thread::spawn(move || {
            loop {
                // Never hold the guard across the accept loop: lock only long
                // enough to accept one connection, mirroring the unix backend.
                // (`accept` borrows nothing, so the guard MUST be scoped to the
                // call by hand; the borrow checker cannot enforce it here.)
                let stream = {
                    let socket_guard = match socket_arc.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => {
                            warn!("Listener lock poisoned, recovering");
                            poisoned.into_inner()
                        }
                    };
                    socket_guard.accept()
                };

                match stream {
                    Ok(mut stream) => {
                        info!("Incoming stream...");

                        // Fresh per-connection state (see unix backend).
                        let mut conn = IpcConnector {
                            socket: Some(Arc::clone(&socket_arc)),
                            did_handshake: false,
                            client_id: String::new(),
                            pid: 0,
                            nonce: String::new(),
                            event_sender: event_sender.clone(),
                        };
                        std::thread::spawn(move || handle_stream(&mut conn, &mut stream));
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
     * Create a socket and return a new IpcConnector.
     *
     * When no pipe can be bound, the connector is created disabled: `start`
     * logs and does nothing instead of taking the host process down with it
     * (see unix backend).
     */
    pub fn new(event_sender: mpsc::Sender<ActivityCmd>) -> Self {
        let socket = match Self::create_socket(None) {
            Ok(socket) => Some(Arc::new(Mutex::new(socket))),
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

    /// See the unix backend: `io::Error`, never aborts.
    fn create_socket(tries: Option<u8>) -> std::io::Result<Listener> {
        let pipe_path = r"\\.\pipe\discord-ipc";

        let tries = match tries {
            Some(tries) => tries,
            None => 0,
        };
        let pipe_path = format!("{pipe_path}-{tries}");

        let name = pipe_path
            .clone()
            .to_fs_name::<NamedPipe>()
            .map_err(|err| std::io::Error::new(err.kind(), format!("invalid pipe name: {err}")))?;
        let listener = ListenerOptions::new()
            .name(name)
            .security_descriptor(SecurityDescriptor::default());

        let socket = match listener.create_sync() {
            Ok(socket) => socket,
            Err(err) => {
                warn!("Failed to create IPC socket: {}", err);

                if tries < 9 {
                    return Self::create_socket(Some(tries + 1));
                }
                return Err(err);
            }
        };

        info!("Created IPC socket: {}", pipe_path);

        Ok(socket)
    }
}
