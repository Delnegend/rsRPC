//! Discord-compatible RPC server with IPC, WebSocket, and game detection support.

use detection::DetectableActivity;
use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard, mpsc},
};

/// RPC commands and rich presence payloads.
pub mod cmd;
pub mod custom_games;
/// Activity definitions and executable matching rules.
pub mod detection;
pub mod middleware;
/// Transport listeners, event forwarding, and process detection.
mod server;
/// Query parameters used by Discord WebSocket clients.
pub mod url_params;
pub use tracing;

pub use custom_games::{builtin_custom_games, custom_game, custom_game_with_args};
pub use middleware::{
    ActivityMiddleware, MiddlewarePipeline, ModWatermarkFilter, ThreadNameFilter,
};
#[doc(hidden)]
pub use server::gsi::{GsiMap, GsiPayload, GsiServer, GsiTeam, gsi_payload_to_activity};
pub use server::ipc_utils::{MAX_FRAME, PacketType, encode, encode_into};
#[doc(hidden)]
pub use server::process::ProcessServer;
pub use server::{
    client_connector::ClientConnector, ipc::IpcConnector, ipc_utils::IpcFacilitator,
    websocket::WebsocketConnector,
};
#[doc(hidden)]
pub use url_params::{UrlParams, get_url_params};

/// Selects the listeners and activity sources started by [`RPCServer`].
#[derive(Clone, Debug)]
// Independent connector switches are part of the public configuration API.
#[allow(clippy::struct_excessive_bools)]
pub struct RPCConfig {
    /// Watch running processes for detectable games.
    pub enable_process_scanner: bool,
    /// Listen for local Discord IPC clients.
    pub enable_ipc_connector: bool,
    /// Listen for Discord WebSocket clients.
    pub enable_websocket_connector: bool,
    /// Enable secondary events such as game invites.
    pub enable_secondary_events: bool,
    /// Accept Game State Integration updates.
    pub enable_gsi: bool,
    /// TCP port for Game State Integration updates.
    pub gsi_port: u16,
    /// TCP port for the WebSocket listeners.
    pub port: u16,
}

impl Default for RPCConfig {
    fn default() -> Self {
        Self {
            enable_process_scanner: true,
            enable_ipc_connector: true,
            enable_websocket_connector: true,
            enable_secondary_events: true,
            enable_gsi: true,
            gsi_port: 3000,
            port: 1337,
        }
    }
}

/// Errors returned by [`RPCServer`] construction, startup, and runtime
/// mutation.
///
/// Ordering contract: build the server with [`RPCServer::from_json_str`] or
/// [`RPCServer::from_file`], then call [`RPCServer::start`].
/// Mutators that need a running server fail with [`RpcError::NotStarted`]
/// before [`RPCServer::start`].
///
/// ```
/// # fn main() -> Result<(), rsrpc_core::RpcError> {
/// use rsrpc_core::{RPCConfig, RPCServer, RpcError};
///
/// // Mutators before start() report NotStarted.
/// let mut server = RPCServer::from_json_str("[]", RPCConfig::default())?;
/// assert!(matches!(
///   server.scan_for_processes(),
///   Err(RpcError::NotStarted)
/// ));
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
#[non_exhaustive]
pub enum RpcError {
    /// Reading a file failed, or the client connector could not bind its
    /// port.
    Io(std::io::Error),
    /// The detectable list was not valid JSON.
    Json(serde_json::Error),
    /// The server has not been started yet.
    NotStarted,
    /// The server has already been started.
    AlreadyStarted,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "RPC I/O error: {err}"),
            Self::Json(err) => write!(f, "RPC JSON error: {err}"),
            Self::NotStarted => write!(f, "RPC server has not been started"),
            Self::AlreadyStarted => write!(f, "RPC server has already been started"),
        }
    }
}

impl std::error::Error for RpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::NotStarted | Self::AlreadyStarted => None,
        }
    }
}

impl From<std::io::Error> for RpcError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for RpcError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

/// Shared handles to the activity sources and transports.
#[derive(Clone)]
struct Connectors {
    /// Detects running games.
    process_server: Arc<Mutex<ProcessServer>>,
    /// Routes presence to subscribed clients.
    client_connector: Arc<Mutex<ClientConnector>>,
    /// Receives messages over the local IPC transport.
    ipc_connector: Arc<Mutex<IpcConnector>>,
    /// Receives presence updates over WebSocket.
    ws_connector: Arc<Mutex<WebsocketConnector>>,
}

/// Configures and runs the Discord-compatible RPC service.
pub struct RPCServer {
    /// Activity definitions held until the server starts.
    detectable: Option<Vec<DetectableActivity>>,
    /// Component handles available after startup.
    connectors: Option<Connectors>,
    /// Listener and scanner settings.
    config: RPCConfig,
}

impl RPCServer {
    /// Create a new `RPCServer` from a JSON detectable-games list.
    ///
    /// # Errors
    ///
    /// Returns [`RpcError::Json`] when `detectable` is not valid JSON.
    ///
    /// ```
    /// # fn main() -> Result<(), rsrpc_core::RpcError> {
    /// use rsrpc_core::{RPCConfig, RPCServer};
    ///
    /// let server = RPCServer::from_json_str("[]", RPCConfig::default())?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_json_str(detectable: impl AsRef<str>, config: RPCConfig) -> Result<Self, RpcError> {
        let detectable: Vec<DetectableActivity> = serde_json::from_str(detectable.as_ref())?;

        Ok(Self {
            detectable: Some(detectable),

            // Default to empty servers
            connectors: None,
            config,
        })
    }

    /// Create a new `RPCServer` and read the detectable games list from file.
    ///
    /// # Errors
    ///
    /// Returns [`RpcError::Io`] when the file cannot be read and
    /// [`RpcError::Json`] when its contents are not valid JSON.
    ///
    /// ```no_run
    /// # fn main() -> Result<(), rsrpc_core::RpcError> {
    /// use rsrpc_core::{RPCConfig, RPCServer};
    ///
    /// let server = RPCServer::from_file("./detectable.json", RPCConfig::default())?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_file(file: impl AsRef<Path>, config: RPCConfig) -> Result<Self, RpcError> {
        let detectable = std::fs::read_to_string(file.as_ref())?;
        Self::from_json_str(detectable.as_str(), config)
    }

    /// Manually trigger a scan for processes. This should be run AFTER `start()`.
    ///
    /// # Errors
    ///
    /// Returns [`RpcError::NotStarted`] when called before [`RPCServer::start`].
    ///
    /// ```
    /// # fn main() -> Result<(), rsrpc_core::RpcError> {
    /// use rsrpc_core::{RPCConfig, RPCServer, RpcError};
    ///
    /// let mut server = RPCServer::from_json_str("[]", RPCConfig::default())?;
    /// assert!(matches!(
    ///   server.scan_for_processes(),
    ///   Err(RpcError::NotStarted)
    /// ));
    /// # Ok(())
    /// # }
    /// ```
    pub fn scan_for_processes(&mut self) -> Result<(), RpcError> {
        let connectors = self.connectors()?;
        let process_server = lock_or_poison(&connectors.process_server);

        if let Err(err) = process_server.scan_for_processes() {
            tracing::error!("Error while scanning processes: {}", err);
        }
        drop(process_server);

        Ok(())
    }

    /// Borrow the component handles or report that startup is required.
    fn connectors(&mut self) -> Result<&mut Connectors, RpcError> {
        if self.connectors.is_none() {
            tracing::error!("Connectors are not initialized, call start() first");
            return Err(RpcError::NotStarted);
        }

        self.connectors.as_mut().ok_or(RpcError::NotStarted)
    }

    /// Start the process detector, client connector, and related threads.
    ///
    /// A poisoned internal lock is recovered instead of aborting; the
    /// recovered state is used as-is.
    ///
    /// # Errors
    ///
    /// Returns [`RpcError::AlreadyStarted`] when the server is already
    /// running, and [`RpcError::Io`] when the client connector cannot bind
    /// its port (for example when another instance owns it).
    ///
    /// ```no_run
    /// # fn main() -> Result<(), rsrpc_core::RpcError> {
    /// use rsrpc_core::{RPCConfig, RPCServer};
    ///
    /// let mut server = RPCServer::from_json_str("[]", RPCConfig::default())?;
    /// server.start()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn start(&mut self) -> Result<(), RpcError> {
        if self.connectors.is_some() {
            tracing::warn!("Cannot start, server is already running");
            return Err(RpcError::AlreadyStarted);
        }

        let (proc_event_sender, proc_event_receiver) = mpsc::channel();
        let (ipc_event_sender, ipc_event_receiver) = mpsc::channel();
        let (ws_event_sender, ws_event_reciever) = mpsc::channel();
        let detectable = self.detectable.take().unwrap_or_default();

        let client_connector = match ClientConnector::new(
            self.config.port,
            server::utils::CONNECTION_RESPONSE.to_string(),
            ipc_event_receiver,
            proc_event_receiver,
            ws_event_reciever,
        ) {
            Ok(connector) => connector,
            Err(err) => {
                tracing::error!("Client connector failed: {}", err);
                return Err(RpcError::Io(err));
            }
        };
        let ws_connector = match WebsocketConnector::new(ws_event_sender.clone()) {
            Ok(connector) => connector,
            Err(err) => {
                tracing::warn!(
                    "Websocket facade unavailable, continuing without it: {}",
                    err
                );
                WebsocketConnector::disabled(ws_event_sender)
            }
        };
        let connectors = Connectors {
            process_server: Arc::new(Mutex::new(ProcessServer::new(
                detectable,
                proc_event_sender,
            ))),
            client_connector: Arc::new(Mutex::new(client_connector)),
            ipc_connector: Arc::new(Mutex::new(IpcConnector::new(ipc_event_sender.clone()))),
            ws_connector: Arc::new(Mutex::new(ws_connector)),
        };

        {
            let mut guard = lock_or_poison(&connectors.client_connector);
            tracing::info!("Starting client connector on port {}...", guard.port);
            guard.start();
        }

        let config = self.config.clone();

        if config.enable_ipc_connector {
            tracing::info!("Starting IPC connector...");
            lock_or_poison(&connectors.ipc_connector).start();
        }

        if config.enable_process_scanner {
            tracing::info!("Starting process server...");
            lock_or_poison(&connectors.process_server).start();
        }

        if config.enable_websocket_connector || config.enable_secondary_events {
            tracing::info!("Starting websocket connector...");
            lock_or_poison(&connectors.ws_connector).start(
                config.enable_websocket_connector,
                config.enable_secondary_events,
            );
        }

        if config.enable_gsi {
            tracing::info!("Starting GSI listener on port {}...", config.gsi_port);
            let gsi_server = server::gsi::GsiServer::new(config.gsi_port);
            if let Err(err) = gsi_server.start(ipc_event_sender) {
                tracing::error!("Failed to start GSI listener: {}", err);
            }
        }

        tracing::info!("Done! Watching for activity...");
        self.connectors = Some(connectors);
        Ok(())
    }
}

/// Lock a mutex, recovering the inner value when a previous holder failed
/// while holding it.
///
/// The poisoned state is logged and recovered via `into_inner`.
fn lock_or_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            tracing::warn!("Recovering from poisoned mutex");
            poisoned.into_inner()
        }
    }
}
