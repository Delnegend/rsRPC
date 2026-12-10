use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use serde::Serialize;
use serde_with::skip_serializing_none;
use simple_websockets::{Event, EventHub, Message, Responder};

use crate::cmd::{Activity, ActivityCmd, ActivityPayload};
use crate::detection::NULL_ACTIVITY_ID;
use crate::middleware::MiddlewarePipeline;
use tracing::{debug, error, info, warn};

use super::process::ProcessDetectedEvent;

/// Build a presence-clearing message for the given process and connection.
fn empty_activity(pid: u64, socket_id: &str) -> String {
    format!(
        r#"
    {{
      "activity": null,
      "pid": {pid},
      "socketId": "{socket_id}"
    }}
  "#
    )
}

/// Broadcasts activity from local sources to subscribed WebSocket clients.
#[derive(Clone)]
pub struct ClientConnector {
    /// Port that accepts subscriber connections.
    pub port: u16,
    /// Event hub, taken when the subscriber loop starts.
    server: Arc<Mutex<Option<EventHub>>>,
    /// Responders for connected subscribers, keyed by connection ID.
    pub clients: Arc<Mutex<HashMap<u64, Responder>>>,
    /// Initial message sent when a subscriber connects.
    data_on_connect: String,

    /// Process that last supplied the active presence.
    pub last_pid: Option<u64>,
    /// Connection identifier associated with the active presence.
    pub active_socket: Option<String>,
    /// Most recent presence payload, replayed to new subscribers.
    pub last_payload: Arc<Mutex<Option<String>>>,
    /// Filters and enriches activity before broadcast.
    pub middleware: MiddlewarePipeline,

    /// IPC receiver, taken when its forwarding thread starts.
    pub ipc_event_rec: Arc<Mutex<Option<std::sync::mpsc::Receiver<ActivityCmd>>>>,
    /// Process scanner receiver, taken when its forwarding thread starts.
    pub proc_event_rec: Arc<Mutex<Option<std::sync::mpsc::Receiver<ProcessDetectedEvent>>>>,
    /// WebSocket receiver, taken when its forwarding thread starts.
    pub ws_event_rec: Arc<Mutex<Option<std::sync::mpsc::Receiver<ActivityCmd>>>>,
}

/// Serialized presence for a game detected by the process scanner.
#[skip_serializing_none]
#[derive(Serialize)]
struct ProcessActivity {
    /// Discord application identifier for the game.
    pub application_id: String,
    /// Game name displayed in presence.
    pub name: String,
    /// Start time for the displayed activity timer.
    pub timestamps: ProcessTimestamps,
    /// Numeric Discord activity type.
    pub r#type: u32,
    /// Extra metadata sent with the activity.
    pub metadata: HashMap<String, String>,
    /// Discord activity flag bits.
    pub flags: u32,
    /// Primary presence text, when detection provides it.
    pub details: Option<String>,
    /// Secondary presence text, when detection provides it.
    pub state: Option<String>,
}

/// Timestamp fields sent for detected games.
#[derive(Serialize)]
struct ProcessTimestamps {
    /// Detected start time serialized as a string.
    pub start: String,
}

/// Broadcast payload pairing a detected activity with its source.
#[derive(Serialize)]
struct ProcessPayload {
    /// Presence built from the detected game.
    pub activity: ProcessActivity,
    /// Identifier of the detected process.
    pub pid: u64,
    /// Source identifier serialized as `socketId`.
    #[serde(rename = "socketId")]
    pub socket_id: String,
}

impl ClientConnector {
    /// Create a client connector listening on `port`.
    ///
    /// # Errors
    /// Returns an `io::Error` with kind `AddrInUse` when the websocket
    /// server cannot be launched (e.g. the port is already taken).
    pub fn new(
        port: u16,
        data_on_connect: String,
        ipc_event_rec: std::sync::mpsc::Receiver<ActivityCmd>,
        proc_event_rec: std::sync::mpsc::Receiver<ProcessDetectedEvent>,
        ws_event_rec: std::sync::mpsc::Receiver<ActivityCmd>,
    ) -> std::io::Result<Self> {
        let server = simple_websockets::launch(port).map_err(|_| {
            error!("Failed to launch websocket server, port may already be in use");
            std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("client connector: port {port} already in use"),
            )
        })?;
        Ok(Self {
            server: Arc::new(Mutex::new(Some(server))),
            clients: Arc::new(Mutex::new(HashMap::new())),
            data_on_connect,
            port,

            last_pid: None,
            active_socket: None,
            last_payload: Arc::new(Mutex::new(None)),
            middleware: MiddlewarePipeline::new(),

            ipc_event_rec: Arc::new(Mutex::new(Some(ipc_event_rec))),
            proc_event_rec: Arc::new(Mutex::new(Some(proc_event_rec))),
            ws_event_rec: Arc::new(Mutex::new(Some(ws_event_rec))),
        })
    }

    /// Start the subscriber event loop once and report whether it started.
    fn start_server(&self) -> bool {
        let server = match self.server.lock() {
            Ok(mut guard) => {
                if let Some(server) = guard.take() {
                    server
                } else {
                    warn!("Server already started");
                    return false;
                }
            }
            Err(err) => {
                error!("Server lock poisoned: {}", err);
                return false;
            }
        };
        let clients_clone = self.clients.clone();
        let data_on_connect = self.data_on_connect.clone();
        let last_payload_clone = self.last_payload.clone();

        std::thread::spawn(move || {
            loop {
                match server.poll_event() {
                    Event::Connect(client_id, responder) => {
                        info!("Client {} connected", client_id);

                        if !responder.send(Message::Text(data_on_connect.clone())) {
                            error!("Failed to send connect data to client {}", client_id);
                        }

                        if let Ok(guard) = last_payload_clone.lock()
                            && let Some(payload) = guard.as_ref()
                        {
                            info!("Resending cached activity payload to client {}", client_id);
                            if !responder.send(Message::Text(payload.clone())) {
                                error!("Failed to send cached payload to client {}", client_id);
                            }
                        }

                        match clients_clone.lock() {
                            Ok(mut guard) => {
                                guard.insert(client_id, responder);
                            }
                            Err(err) => error!("Clients lock poisoned: {}", err),
                        }
                    }
                    Event::Disconnect(client_id) => match clients_clone.lock() {
                        Ok(mut guard) => {
                            guard.remove(&client_id);
                        }
                        Err(err) => error!("Clients lock poisoned: {}", err),
                    },
                    Event::Message(client_id, message) => {
                        debug!("Received message from client {}: {:?}", client_id, message);
                        let responder = match clients_clone.lock() {
                            Ok(guard) => guard.get(&client_id).cloned(),
                            Err(err) => {
                                error!("Clients lock poisoned: {}", err);
                                continue;
                            }
                        };
                        if let Some(responder) = responder {
                            if !responder.send(message) {
                                error!("Failed to echo message to client {}", client_id);
                            }
                        } else {
                            warn!("Message from unknown client {}, ignoring", client_id);
                        }
                    }
                }
            }
        });
        true
    }

    /// Start the subscriber loop and the activity forwarding threads.
    pub fn start(&mut self) {
        if !self.start_server() {
            return;
        }

        let (ipc_event_rec, proc_event_rec, ws_event_rec) =
            if let (Ok(mut ipc), Ok(mut proc), Ok(mut ws)) = (
                self.ipc_event_rec.lock(),
                self.proc_event_rec.lock(),
                self.ws_event_rec.lock(),
            ) {
                if let (Some(ipc), Some(proc), Some(ws)) = (ipc.take(), proc.take(), ws.take()) {
                    (ipc, proc, ws)
                } else {
                    warn!("Receivers already taken");
                    return;
                }
            } else {
                error!("Receiver lock poisoned");
                return;
            };

        self.start_ipc_receiver(ipc_event_rec);
        self.start_process_receiver(proc_event_rec);
        self.start_ws_receiver(ws_event_rec);
    }

    /// Forward activity commands received from the local IPC transport.
    fn start_ipc_receiver(&self, ipc_event_rec: std::sync::mpsc::Receiver<ActivityCmd>) {
        let mut ipc_clone = self.clone();
        std::thread::spawn(move || {
            while let Ok(mut ipc_activity) = ipc_event_rec.recv() {
                ipc_activity.fix();

                let Some(mut args) = ipc_activity.args else {
                    warn!("Invalid activity command, skipping");
                    continue;
                };

                if args.activity.is_none() {
                    let pid = args.pid.unwrap_or_default();
                    let payload = empty_activity(pid, &pid.to_string());

                    info!("Sending empty payload");

                    ipc_clone.send_empty_payload(payload);

                    continue;
                }

                let activity = args.activity.as_mut();

                if let Some(activity) = activity {
                    activity.application_id = ipc_activity.application_id;
                    ipc_clone.middleware.process(activity);
                    let payload = ActivityPayload {
                        activity: Some(activity.clone()),
                        pid: args.pid,
                        socket_id: Some(args.pid.unwrap_or(0).to_string()),
                    };

                    match serde_json::to_string(&payload) {
                        Ok(payload) => {
                            info!("Sending payload for IPC activity: {:?}", payload);
                            ipc_clone.send_activity_payload(payload);
                        }
                        Err(err) => {
                            error!("Error serializing IPC activity: {}", err);
                        }
                    }
                } else {
                    warn!("Invalid activity command, skipping");
                }
            }
        });
    }

    /// Turn process detection events into presence broadcasts.
    fn start_process_receiver(
        &self,
        proc_event_rec: std::sync::mpsc::Receiver<ProcessDetectedEvent>,
    ) {
        let mut proc_clone = self.clone();

        std::thread::spawn(move || {
            while let Ok(proc_event) = proc_event_rec.recv() {
                let proc_activity = proc_event.activity;

                if proc_activity.id == NULL_ACTIVITY_ID {
                    if let Some(active_socket) = proc_clone.active_socket.take() {
                        info!("Sending empty payload");
                        let payload =
                            empty_activity(proc_clone.last_pid.unwrap_or_default(), &active_socket);
                        proc_clone.send_empty_payload(payload);
                    }
                    continue;
                }

                if let Some(active_socket) = &proc_clone.active_socket
                    && active_socket != &proc_activity.id
                {
                    info!("Sending empty payload");
                    let payload =
                        empty_activity(proc_clone.last_pid.unwrap_or_default(), active_socket);
                    proc_clone.send_empty_payload(payload);
                }

                let mut act = Activity {
                    details: proc_activity.details.clone(),
                    state: proc_activity.state.clone(),
                    ..Default::default()
                };
                proc_clone.middleware.process(&mut act);

                let payload_struct = ProcessPayload {
                    activity: ProcessActivity {
                        application_id: proc_activity.id.clone(),
                        name: proc_activity.name.clone(),
                        timestamps: ProcessTimestamps {
                            start: proc_activity
                                .timestamp
                                .clone()
                                .unwrap_or_else(|| "0".to_string()),
                        },
                        r#type: 0,
                        metadata: HashMap::new(),
                        flags: 0,
                        details: act.details,
                        state: act.state,
                    },
                    pid: proc_activity.pid.unwrap_or_default(),
                    socket_id: proc_activity.id.clone(),
                };

                proc_clone.last_pid = proc_activity.pid;
                proc_clone.active_socket = Some(proc_activity.id.clone());

                info!("Sending payload for activity: {}", proc_activity.name);

                let payload_str = match serde_json::to_string(&payload_struct) {
                    Ok(payload) => payload,
                    Err(err) => {
                        error!("Error serializing process activity: {}", err);
                        continue;
                    }
                };

                // Deduplicate: only broadcast if the payload actually changed
                {
                    let mut last_payload = proc_clone
                        .last_payload
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if last_payload.as_deref() == Some(&payload_str) {
                        continue;
                    }
                    *last_payload = Some(payload_str.clone());
                }

                proc_clone.last_pid = proc_activity.pid;
                proc_clone.active_socket = Some(proc_activity.id.clone());

                info!("Sending payload for activity: {}", proc_activity.name);
                proc_clone.send_activity_payload(payload_str);
            }
        });
    }

    /// Forward activity commands received from WebSocket clients.
    fn start_ws_receiver(&self, ws_event_rec: std::sync::mpsc::Receiver<ActivityCmd>) {
        let mut ws_clone = self.clone();

        std::thread::spawn(move || {
            while let Ok(mut ws_event) = ws_event_rec.recv() {
                if ws_event.cmd != "SET_ACTIVITY" {
                    // Forward non-activity events directly.
                    let payload = serde_json::to_string(&ws_event).unwrap_or_default();
                    info!("Sending payload for WS event");
                    ws_clone.send_data(payload);

                    continue;
                }

                ws_event.fix();

                let Some(mut args) = ws_event.args else {
                    warn!("Invalid activity command, skipping");
                    continue;
                };

                if args.activity.is_none() {
                    let pid = args.pid.unwrap_or_default();
                    let payload = empty_activity(pid, &pid.to_string());

                    info!("Sending empty payload");

                    ws_clone.send_empty_payload(payload);

                    continue;
                }

                let activity = args.activity.as_mut();

                if let Some(activity) = activity {
                    activity.application_id = ws_event.application_id;
                    ws_clone.middleware.process(activity);
                    let payload = ActivityPayload {
                        activity: Some(activity.clone()),
                        pid: args.pid,
                        socket_id: Some(args.pid.unwrap_or(0).to_string()),
                    };

                    match serde_json::to_string(&payload) {
                        Ok(payload) => {
                            info!("Sending payload for WS activity: {:?}", payload);
                            ws_clone.send_activity_payload(payload);
                        }
                        Err(err) => {
                            error!("Error serializing WS activity: {}", err);
                        }
                    }
                } else {
                    warn!("Invalid activity command, skipping");
                }
            }
        });
    }
    /// Send an active activity payload to all connected clients and cache it
    /// for newly connecting clients.
    pub fn send_activity_payload(&mut self, payload: String) {
        if let Ok(mut guard) = self.last_payload.lock() {
            *guard = Some(payload.clone());
        }
        self.send_data(payload);
    }

    /// Send an empty activity payload to clear presence and clear the cached
    /// activity payload.
    pub fn send_empty_payload(&mut self, payload: String) {
        if let Ok(mut guard) = self.last_payload.lock() {
            *guard = None;
        }
        self.send_data(payload);
    }

    /// Fan-out `data` to every connected client. Responders are snapshotted
    /// under a short lock and messaged after the guard is dropped so a slow
    /// reader can never hold the clients lock; a lone client gets `data`
    /// moved instead of cloned.
    pub fn send_data(&mut self, data: String) {
        let responders: Vec<Responder> = match self.clients.lock() {
            Ok(guard) => guard.values().cloned().collect(),
            Err(err) => {
                error!("Clients lock poisoned: {}", err);
                return;
            }
        };
        // Guard is dropped here; all sends below run unlocked.
        let mut iter = responders.into_iter();
        match (iter.next(), iter.next()) {
            (None, _) => {}
            (Some(only), None) => {
                if !only.send(Message::Text(data)) {
                    error!("Failed to send data to client");
                }
            }
            (Some(first), Some(second)) => {
                if !first.send(Message::Text(data.clone())) {
                    error!("Failed to send data to client");
                }
                if !second.send(Message::Text(data.clone())) {
                    error!("Failed to send data to client");
                }
                for responder in iter {
                    if !responder.send(Message::Text(data.clone())) {
                        error!("Failed to send data to client");
                    }
                }
            }
        }
    }
}

impl Drop for ClientConnector {
    fn drop(&mut self) {
        if let Ok(mut server) = self.server.lock() {
            drop(server.take());
        }
    }
}
