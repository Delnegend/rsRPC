use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;

use serde::Deserialize;
use serde_json::Value;

use crate::cmd::{Activity, ActivityCmd, ActivityCmdArgs, Assets};

/// Payload received from Valve Game State Integration (GSI).
#[derive(Deserialize, Debug, Default)]
pub struct GsiPayload {
    /// Game that sent the update.
    pub provider: Option<GsiProvider>,
    /// Current map and match state.
    pub map: Option<GsiMap>,
    /// Current player state.
    pub player: Option<GsiPlayer>,
    /// Raw round state supplied by the game.
    pub round: Option<Value>,
}

/// Identifies the game sending the update.
#[derive(Deserialize, Debug, Default)]
pub struct GsiProvider {
    /// Name reported by the game.
    pub name: Option<String>,
    /// Steam application identifier.
    pub appid: Option<u64>,
}

/// Map and match information reported by the game.
#[derive(Deserialize, Debug, Default)]
pub struct GsiMap {
    /// Game mode, such as competitive.
    pub mode: Option<String>,
    /// Map identifier reported by the game.
    pub name: Option<String>,
    /// Current match phase.
    pub phase: Option<String>,
    /// Current round number.
    pub round: Option<u64>,
    /// Counter-Terrorist team state.
    pub team_ct: Option<GsiTeam>,
    /// Terrorist team state.
    pub team_t: Option<GsiTeam>,
}

/// Team information in a game state update.
#[derive(Deserialize, Debug, Default)]
pub struct GsiTeam {
    /// Team score reported by the game.
    pub score: Option<u64>,
}

/// Player information in a game state update.
#[derive(Deserialize, Debug, Default)]
pub struct GsiPlayer {
    /// Player's display name.
    pub name: Option<String>,
    /// Player activity, such as playing or using menus.
    pub activity: Option<String>,
    /// Player's statistics for the current match.
    pub match_stats: Option<GsiMatchStats>,
}

/// Player totals accumulated during the match.
#[derive(Deserialize, Debug, Default)]
pub struct GsiMatchStats {
    /// Number of kills.
    pub kills: Option<u64>,
    /// Number of deaths.
    pub deaths: Option<u64>,
    /// Number of assists.
    pub assists: Option<u64>,
    /// Individual player score.
    pub score: Option<u64>,
}

/// Convert a GSI payload to an enriched [`ActivityCmd`].
#[must_use]
pub fn gsi_payload_to_activity(payload: &GsiPayload) -> Option<ActivityCmd> {
    let app_id = payload
        .provider
        .as_ref()
        .and_then(|p| p.appid)
        .map_or_else(|| "730".to_string(), |id| id.to_string()); // Default to CS2 appid (730)

    let map_name = payload
        .map
        .as_ref()
        .and_then(|m| m.name.as_deref())
        .unwrap_or("In Menu");

    let mode = payload
        .map
        .as_ref()
        .and_then(|m| m.mode.as_deref())
        .unwrap_or("Competitive");

    let ct_score = payload
        .map
        .as_ref()
        .and_then(|m| m.team_ct.as_ref())
        .and_then(|t| t.score)
        .unwrap_or(0);

    let t_score = payload
        .map
        .as_ref()
        .and_then(|m| m.team_t.as_ref())
        .and_then(|t| t.score)
        .unwrap_or(0);

    let details = if map_name == "In Menu" {
        "In Main Menu".to_string()
    } else {
        format!("{mode} on {map_name}")
    };

    let state = if map_name == "In Menu" {
        "Lobby".to_string()
    } else {
        format!("CT {ct_score} - {t_score} T")
    };

    let large_image = if map_name == "In Menu" {
        Some("cs2_logo".to_string())
    } else {
        Some(map_name.to_lowercase().replace('/', "_"))
    };

    Some(ActivityCmd {
        application_id: Some(app_id.clone()),
        cmd: "SET_ACTIVITY".to_string(),
        data: None,
        evt: None,
        args: Some(ActivityCmdArgs {
            pid: None,
            activity: Some(Activity {
                id: Some(app_id.clone()),
                name: Some("Counter-Strike 2".to_string()),
                application_id: Some(app_id),
                details: Some(details),
                state: Some(state),
                assets: Some(Assets {
                    large_image,
                    large_text: Some(map_name.to_string()),
                    small_image: None,
                    small_text: None,
                }),
                r#type: 0,
                url: None,
                created_at: None,
                session_id: None,
                platform: None,
                supported_platforms: None,
                timestamps: None,
                sync_id: None,
                instance: None,
                flags: None,
                emoji: None,
                party: None,
                secrets: None,
                metadata: None,
                buttons: None,
            }),
            code: None,
        }),
        nonce: Value::String("gsi".to_string()),
    })
}

/// Lightweight HTTP server listening for Game State Integration POSTs.
pub struct GsiServer {
    /// Local port for incoming game state updates.
    port: u16,
    /// Shared flag that keeps the listener loop running.
    running: Arc<AtomicBool>,
}

impl GsiServer {
    #[must_use]
    /// Configure a game state receiver for the given local port.
    pub fn new(port: u16) -> Self {
        Self {
            port,
            running: Arc::new(AtomicBool::new(false)),
        }
    }

    #[must_use]
    /// Return the configured listener port.
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Start the GSI server and forward parsed activities to `event_sender`.
    ///
    /// # Errors
    /// Returns an error if the listening socket cannot be bound.
    pub fn start(&self, event_sender: Sender<ActivityCmd>) -> std::io::Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", self.port))?;
        let running = self.running.clone();
        running.store(true, Ordering::SeqCst);

        thread::spawn(move || {
            while running.load(Ordering::Relaxed) {
                if let Ok((stream, _)) = listener.accept() {
                    let sender = event_sender.clone();
                    thread::spawn(move || {
                        let _ = handle_gsi_stream(stream, &sender);
                    });
                }
            }
        });

        tracing::info!("Listening on 127.0.0.1:{}", self.port);
        Ok(())
    }

    /// Signal the listener loop to stop accepting updates.
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

/// Process one HTTP game state update and forward the resulting activity.
fn handle_gsi_stream(mut stream: TcpStream, sender: &Sender<ActivityCmd>) -> std::io::Result<()> {
    let mut reader = BufReader::new(&mut stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;

    if !request_line.starts_with("POST") {
        let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n");
        return Ok(());
    }

    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some(val) = line.strip_prefix("Content-Length: ") {
            content_length = val.trim().parse::<usize>().unwrap_or(0);
        } else if let Some(val) = line.strip_prefix("content-length: ") {
            content_length = val.trim().parse::<usize>().unwrap_or(0);
        }
    }

    if content_length > 0 && content_length <= 512 * 1024 {
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body)?;
        if let Ok(gsi_payload) = serde_json::from_slice::<GsiPayload>(&body)
            && let Some(cmd) = gsi_payload_to_activity(&gsi_payload)
        {
            let _ = sender.send(cmd);
        }
    }

    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    Ok(())
}
