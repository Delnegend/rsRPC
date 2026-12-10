use std::{
    io::{BufReader, Read, Write},
    sync::{LazyLock, mpsc},
};

use interprocess::local_socket::Stream;
use serde_json::Value;

use crate::{
    cmd::{ActivityCmd, ActivityCmdArgs},
    server::utils,
};
use tracing::{debug, error, info, warn};

/// Hard cap on a single IPC frame body.
///
/// Anything larger is rejected before allocation (length check happens on the
/// 4-byte header), so a malicious peer cannot announce a gigabyte payload.
pub const MAX_FRAME: u32 = 1024 * 1024;

/// Pre-encoded handshake reply. Built once at startup; every handshake
/// writes these exact bytes. Tests assert the wire bytes contain `"READY"`.
static READY_FRAME: LazyLock<Vec<u8>> =
    LazyLock::new(|| encode(PacketType::Frame, utils::CONNECTION_RESPONSE));

/// Connection state and activity routing shared by both IPC transports.
pub trait IpcFacilitator {
    /// Report whether the client has completed its handshake.
    fn handshake(&self) -> bool;
    /// Record whether the client has completed its handshake.
    fn set_handshake(&mut self, handshake: bool);

    /// Return the application identifier sent in the handshake.
    fn client_id(&self) -> &str;
    /// Store the application identifier sent in the handshake.
    fn set_client_id(&mut self, client_id: String);

    /// Return the process identifier associated with this connection.
    fn pid(&self) -> u64;
    /// Associate a process identifier with this connection.
    fn set_pid(&mut self, pid: u64);

    /// Return the nonce most recently recorded for this connection.
    fn nonce(&self) -> &str;
    /// Record a nonce for use in subsequent messages.
    fn set_nonce(&mut self, nonce: String);

    /// Start accepting connections on the platform's local transport.
    fn start(&mut self);

    /// Borrow the channel that forwards decoded activity commands.
    fn event_sender(&mut self) -> &mut mpsc::Sender<ActivityCmd>;
}

/// Opcodes recognized by the Discord IPC transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PacketType {
    /// Opens a session and identifies the client application.
    Handshake,
    /// Carries an RPC command, response, or event.
    Frame,
    /// Closes the session.
    Close,
    /// Requests a keepalive reply.
    Ping,
    /// Replies to a keepalive request.
    Pong,
}

impl PacketType {
    /// Maps a wire opcode to its packet type.
    ///
    /// # Errors
    ///
    /// Returns `None` for unknown opcodes; callers MUST log and skip the
    /// frame rather than mis-parsing it as another type.
    #[must_use]
    pub const fn from_u32(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Handshake),
            1 => Some(Self::Frame),
            2 => Some(Self::Close),
            3 => Some(Self::Ping),
            4 => Some(Self::Pong),
            _ => None,
        }
    }
}

/// Client identification sent when opening an IPC session.
#[derive(serde::Deserialize, serde::Serialize)]
struct Handshake {
    /// IPC protocol version requested by the client.
    pub(crate) v: u32,
    /// Discord application identifier.
    pub(crate) client_id: String,
}

/// Encode a text payload with its IPC opcode and byte length.
#[must_use]
pub fn encode(r_type: PacketType, data: &str) -> Vec<u8> {
    let opcode = match r_type {
        PacketType::Handshake => 0,
        PacketType::Frame => 1,
        PacketType::Close => 2,
        PacketType::Ping => 3,
        PacketType::Pong => 4,
    };
    let mut buffer = Vec::with_capacity(data.len().saturating_add(8));
    encode_into(&mut buffer, opcode, data.as_bytes());
    buffer
}

/// Appends an already-encoded frame (`opcode`, `body`) to `out` without
/// re-serializing `body`. Used for the pre-encoded READY reply and the
/// message echo path, where the payload bytes are already on hand.
pub fn encode_into(out: &mut Vec<u8>, opcode: u32, body: &[u8]) {
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend(body.len().to_le_bytes().into_iter().chain([0; 4]).take(4));
    out.extend_from_slice(body);
}

/// Queue a command to clear the activity owned by the process.
#[allow(clippy::result_large_err)]
fn send_empty(
    event_sender: &mpsc::Sender<ActivityCmd>,
    pid: u64,
) -> Result<(), mpsc::SendError<ActivityCmd>> {
    info!("Sending empty activity");

    let activity = ActivityCmd {
        args: Some(ActivityCmdArgs {
            activity: None,
            code: None,
            pid: Some(pid),
        }),
        ..ActivityCmd::empty()
    };
    event_sender.send(activity)
}

/// Clear a process's activity, logging if the receiver is unavailable.
fn send_empty_log<T: IpcFacilitator>(ipc: &mut T, pid: u64) {
    if let Err(err) = send_empty(ipc.event_sender(), pid) {
        error!("Error sending empty activity: {}", err);
    }
}

/// Reads one frame header (opcode + length). Returns `None` when the peer
/// went away; the caller MUST `send_empty` and break.
fn read_header(reader: &mut BufReader<&mut Stream>) -> Option<(u32, u32)> {
    let mut header = [0u8; 8];
    match reader.read_exact(&mut header) {
        Ok(()) => (),
        Err(err) => {
            debug!("Error reading frame header, socket likely closed: {}", err);
            return None;
        }
    }
    let opcode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    Some((opcode, len))
}

/// Clear presence and reset the connection after a close packet.
fn handle_close<T: IpcFacilitator>(ipc: &mut T) {
    info!("Received close");
    let activity_cmd = ActivityCmd {
        application_id: Some(ipc.client_id().to_string()),
        cmd: "SET_ACTIVITY".to_string(),
        data: None,
        evt: None,
        args: Some(ActivityCmdArgs {
            pid: Some(ipc.pid()),
            activity: None,
            code: None,
        }),
        nonce: Value::String(ipc.nonce().to_string()),
    };
    if let Err(err) = ipc.event_sender().send(activity_cmd) {
        error!("Error sending activity command: {}", err);
    }
    ipc.set_handshake(false);
    ipc.set_client_id(String::new());
    ipc.set_pid(0);
}

/// Read and dispatch IPC frames for one connection until it closes.
pub(super) fn handle_stream<T: IpcFacilitator>(ipc: &mut T, stream: &mut Stream) {
    // Write helper: pushes bytes through the buffered reader's inner stream.
    // (`BufReader` buffers only reads, so writing via `get_mut` never loses
    // bytes; this also keeps ONE mutable borrow of `stream` for the loop.)
    fn write_frame(reader: &mut BufReader<&mut Stream>, bytes: &[u8], what: &str) {
        if let Err(err) = reader.get_mut().write_all(bytes) {
            error!("Error sending {}: {}", what, err);
        }
    }

    // One buffered reader for the whole connection (hoisted out of the loop:
    // the old code rebuilt a BufReader per frame, discarding readahead).
    //
    // NOTE on stalls: `interprocess::local_socket::Stream` exposes no read
    // timeout (only `set_nonblocking`), so a peer that connects and then
    // sends nothing blocks this thread in `read_exact` by design. That is the
    // whole timeout story: each connection gets its own handler thread, and
    // when the peer closes the socket the blocked read returns `Err`, the
    // loop breaks, and the thread exits. A stalled peer therefore costs one
    // parked thread (never the listener) and leaves no residue behind.
    // Oversize frames are still rejected up front via the `MAX_FRAME` length
    // check below, and frame bodies are parsed from bytes (`from_slice`), so
    // no unbounded allocation or UTF-8 pre-validation cost exists either.
    let mut reader = BufReader::new(&mut *stream);
    // Body buffer reused across frames; capacity only grows to the largest
    // frame seen on this connection.
    let mut body: Vec<u8> = Vec::new();
    loop {
        let current_pid = ipc.pid();

        let Some((opcode, len)) = read_header(&mut reader) else {
            send_empty_log(ipc, current_pid);
            break;
        };

        if len > MAX_FRAME {
            warn!(
                "Frame length {} exceeds cap {}, closing connection",
                len, MAX_FRAME
            );
            send_empty_log(ipc, current_pid);
            break;
        }

        let Some(r_type) = PacketType::from_u32(opcode) else {
            warn!("Unknown opcode {}, skipping frame body", opcode);
            // Drain the body (bounded by the MAX_FRAME check above) so the next
            // read starts on a frame boundary, then wait for the next frame.
            body.resize(usize::try_from(len).unwrap_or(usize::MAX), 0);
            if reader.read_exact(&mut body).is_err() {
                send_empty_log(ipc, current_pid);
                break;
            }
            continue;
        };

        body.clear();
        body.resize(usize::try_from(len).unwrap_or(usize::MAX), 0);
        if let Err(err) = reader.read_exact(&mut body) {
            debug!("Error reading frame body: {}", err);
            send_empty_log(ipc, current_pid);
            break;
        }

        debug!("Received frame, opcode {}", opcode);

        match r_type {
            PacketType::Handshake => {
                debug!("Received handshake");
                let Ok(data) = serde_json::from_slice::<Handshake>(&body) else {
                    warn!("Error parsing handshake");
                    continue;
                };

                if data.v != 1 {
                    warn!("Invalid version: {}", data.v);
                    continue;
                }

                ipc.set_handshake(true);
                ipc.set_client_id(data.client_id);

                // Send CONNECTION_RESPONSE (pre-encoded once at startup)
                write_frame(&mut reader, &READY_FRAME, "connection response");
            }
            PacketType::Frame => {
                if !ipc.handshake() {
                    warn!("Did not handshake yet, ignoring frame");
                    continue;
                }

                let mut activity_cmd = match serde_json::from_slice::<ActivityCmd>(&body) {
                    Ok(cmd) => cmd,
                    Err(err) => {
                        error!("Error parsing activity command: {}", err);
                        continue;
                    }
                };

                let Some(args) = &activity_cmd.args else {
                    warn!("Invalid activity command, skipping");
                    send_empty_log(ipc, current_pid);
                    continue;
                };

                let app_id = ipc.client_id().to_string();
                activity_cmd.application_id = Some(app_id);

                ipc.set_pid(args.pid.unwrap_or_default());
                ipc.set_nonce(activity_cmd.nonce_str().into_owned());

                if let Err(err) = ipc.event_sender().send(activity_cmd) {
                    error!("Error sending activity command: {}", err);
                }

                // "IPC will echo back every command you send as a response.
                //  Use this as a lock-step feature to avoid flooding messages.
                //  Can be used to validate messages such as the Presence or Subscribes."
                // XXX: arRPC does some editing of the message, setting data.name: "", data.type: 0, evt: null etc... why?
                let mut resp = Vec::with_capacity(body.len().saturating_add(8));
                encode_into(&mut resp, 1, &body);

                write_frame(&mut reader, &resp, "connection response");
            }
            PacketType::Close => {
                handle_close(ipc);

                break;
            }
            PacketType::Ping => {
                debug!("Received ping");

                // Send a pong
                let mut resp = Vec::with_capacity(body.len().saturating_add(8));
                encode_into(&mut resp, 4, &body);

                write_frame(&mut reader, &resp, "pong");
            }
            PacketType::Pong => {
                debug!("Received pong");
            }
        }
    }
}
