use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_with::skip_serializing_none;
use std::borrow::Cow;
use std::collections::HashMap;

/// Cutoff used by [`ActivityCmd::fix`] to decide whether a timestamp is
/// already in milliseconds: values above "now + 100 years (in seconds)" are
/// treated as milliseconds, anything smaller as seconds.
const TIMESTAMP_ALREADY_MS_CUTOFF_OFFSET_SECS: i64 = 100 * 365 * 24 * 3600;

/// Flag value set by [`ActivityCmd::fix`] when `instance` is true but no
/// explicit `flags` value is present.
const INSTANCE_FLAG_DEFAULT: u32 = 1;

/// Presence and source identifiers sent to subscribed clients.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ActivityPayload {
    /// Current presence, or `None` to clear it.
    pub activity: Option<Activity>,
    /// Process that owns the presence, if known.
    pub pid: Option<u64>,
    /// Connection that supplied the presence, if known.
    #[serde(rename = "socketId")]
    pub socket_id: Option<String>,
}

/// Wire message for an RPC command, response, or event.
#[skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub struct ActivityCmd {
    /// Discord application associated with the message.
    pub application_id: Option<String>,
    /// Command name used to route the message.
    pub cmd: String,
    /// Arguments supplied with the command.
    pub args: Option<ActivityCmdArgs>,
    /// Additional response or event data.
    pub data: Option<HashMap<String, String>>,
    /// Event name for dispatch or subscription messages.
    pub evt: Option<String>,
    /// Request identifier echoed in the response.
    pub nonce: Value,
}

impl ActivityCmd {
    /// Create a command with no payload and an empty name and nonce.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            application_id: None,
            cmd: String::new(),
            args: None,
            data: None,
            evt: None,
            nonce: Value::String(String::new()),
        }
    }

    /// Normalize activity timestamps, buttons, and flags for downstream clients.
    pub fn fix(&mut self) {
        self.fix_timestamps();
        self.fix_buttons();
        self.fix_flags();
    }

    /// The command nonce as plain text.
    ///
    /// String nonces are returned unquoted (`Value::String("abc")` yields
    /// `abc`); every other JSON value falls back to its JSON rendering.
    #[must_use]
    pub fn nonce_str(&self) -> Cow<'_, str> {
        match &self.nonce {
            Value::String(inner) => Cow::Borrowed(inner.as_str()),
            other => Cow::Owned(other.to_string()),
        }
    }

    /// Convert second-based activity timestamps to milliseconds.
    fn fix_timestamps(&mut self) {
        if let Some(timestamps) = self
            .activity_mut()
            .and_then(|activity| activity.timestamps.as_mut())
        {
            let now = std::time::SystemTime::now();
            let seconds = match now.duration_since(std::time::UNIX_EPOCH) {
                Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
                Err(error) => {
                    let duration = error.duration();
                    i64::try_from(duration.as_secs())
                        .unwrap_or(i64::MAX)
                        .saturating_neg()
                        .saturating_sub(i64::from(duration.subsec_nanos() != 0))
                }
            };
            let cur = seconds.saturating_add(TIMESTAMP_ALREADY_MS_CUTOFF_OFFSET_SECS);

            if let Some(start) = timestamps.start.as_mut() {
                if start.as_millis() > cur {
                    *start = TimeoutValue::new(start.as_millis());
                } else {
                    *start = TimeoutValue::new(start.as_millis().saturating_mul(1000));
                }
            }

            if let Some(end) = timestamps.end.as_mut() {
                if end.as_millis() > cur {
                    *end = TimeoutValue::new(end.as_millis());
                } else {
                    *end = TimeoutValue::new(end.as_millis().saturating_mul(1000));
                }
            }
        }
    }

    /// Split button objects into labels and their metadata URLs.
    fn fix_buttons(&mut self) {
        if let Some(activity) = self.activity_mut()
            && let Some(buttons) = activity.buttons.as_mut()
        {
            let mut button_urls: Vec<String> = vec![];
            let mut button_labels: Vec<Value> = vec![];

            for b in buttons {
                if let Some(label) = b.get("label") {
                    button_labels.push(label.clone());
                }
                if let Some(url) = b.get("url") {
                    let text = url.as_str().map_or_else(String::new, str::to_string);
                    button_urls.push(text);
                }
            }

            activity.metadata.get_or_insert_default().button_urls = Some(button_urls);

            activity.buttons = Some(button_labels);
        }
    }

    /// Supply the instance flag when the sender omitted flags.
    fn fix_flags(&mut self) {
        if let Some(activity) = self.activity_mut()
            && matches!(activity.instance, Some(true))
            && activity.flags.is_none()
        {
            activity.flags = Some(INSTANCE_FLAG_DEFAULT);
        }
    }

    /// Borrow the activity nested in the command arguments, when present.
    fn activity_mut(&mut self) -> Option<&mut Activity> {
        self.args.as_mut().and_then(|args| args.activity.as_mut())
    }
}

/// Optional fields carried in a command's arguments.
#[skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct ActivityCmdArgs {
    /// Process on whose behalf the command was sent.
    pub pid: Option<u64>,
    /// Presence to publish, if supplied.
    pub activity: Option<Activity>,
    /// Code supplied with the command, such as an invite code.
    pub code: Option<String>,
}

/// Party information shown with an activity.
#[skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Party {
    /// Identifier shared by members of the same party.
    pub id: Option<String>,
    /// Current party size followed by its capacity.
    pub size: Option<Vec<u32>>,
}

/// Image assets displayed with an activity.
#[skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub struct Assets {
    /// Identifier or URL for the primary image.
    pub large_image: Option<String>,
    /// Hover text for the primary image.
    pub large_text: Option<String>,
    /// Identifier or URL for the secondary image.
    pub small_image: Option<String>,
    /// Hover text for the secondary image.
    pub small_text: Option<String>,
}

/// Tokens used to join an activity.
#[skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Secrets {
    /// Opaque token provided to clients that join the activity.
    pub join: Option<String>,
}

/// Emoji associated with an activity.
#[skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct Emoji {
    /// Emoji name or Unicode text.
    pub name: Option<String>,
    /// Discord identifier for a custom emoji.
    pub id: Option<String>,
    /// Whether the custom emoji is animated.
    pub animated: Option<bool>,
}

/// Additional data associated with the displayed activity.
#[skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub struct Metadata {
    /// Button destinations in the same order as the button labels.
    pub button_urls: Option<Vec<String>>,
    /// Artist identifiers associated with a listening activity.
    pub artist_ids: Option<Vec<String>>,
    /// Album identifier associated with a listening activity.
    pub album_id: Option<String>,
    /// URI for the playback context.
    pub context_uri: Option<String>,
}

/// Rich presence information exchanged with Discord-compatible clients.
#[skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub struct Activity {
    /// Identifier of the activity instance, if supplied.
    pub id: Option<String>,
    /// Name displayed for the activity.
    pub name: Option<String>,
    /// Button labels or the button objects accepted from sending clients.
    pub buttons: Option<Vec<Value>>,
    /// Discord numeric activity type, defaulting to playing (`0`).
    #[serde(default)]
    pub r#type: u32,
    /// URL associated with the activity, such as a stream URL.
    pub url: Option<String>,
    /// Creation time as supplied by the client.
    pub created_at: Option<u64>,
    /// Identifier for the client session.
    pub session_id: Option<String>,
    /// Platform on which the activity is running.
    pub platform: Option<String>,
    /// Platforms on which the activity is supported.
    pub supported_platforms: Option<Vec<String>>,
    /// Start and end times for the displayed timer.
    pub timestamps: Option<Timestamps>,
    /// Discord application identifier.
    pub application_id: Option<String>,
    /// Primary descriptive text about the activity.
    pub details: Option<String>,
    /// Secondary text, such as the current status or party state.
    pub state: Option<String>,
    /// Identifier used to synchronize the activity with another client.
    pub sync_id: Option<String>,
    /// Whether this presence refers to an instanced activity.
    pub instance: Option<bool>,
    /// Discord activity flag bits.
    pub flags: Option<u32>,
    /// Emoji displayed alongside the activity.
    pub emoji: Option<Emoji>,
    /// Party identifier and size.
    pub party: Option<Party>,
    /// Images and hover text displayed with the activity.
    pub assets: Option<Assets>,
    /// Tokens for joining the activity.
    pub secrets: Option<Secrets>,
    /// Extra activity data, including button destinations.
    pub metadata: Option<Metadata>,
}

/// Signed timestamp value, normalized to milliseconds by [`ActivityCmd::fix`].
#[skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct TimeoutValue(i64);

impl TimeoutValue {
    /// Wrap a millisecond timestamp.
    #[must_use]
    pub const fn new(millis: i64) -> Self {
        Self(millis)
    }

    /// Read the wrapped millisecond timestamp.
    #[must_use]
    pub const fn as_millis(&self) -> i64 {
        self.0
    }

    /// Read the wrapped millisecond timestamp.
    #[must_use]
    pub const fn get(&self) -> i64 {
        self.0
    }
}

/// Optional bounds of a rich presence timer.
#[skip_serializing_none]
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Timestamps {
    /// Activity start time for an elapsed timer.
    #[serde(default)]
    pub start: Option<TimeoutValue>,
    /// Activity end time for a countdown timer.
    #[serde(default)]
    pub end: Option<TimeoutValue>,
}
