use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

/// Activity definition and the presence fields populated when it is detected.
#[skip_serializing_none]
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub struct DetectableActivity {
    /// Discord application identifier for the activity.
    pub id: String,
    /// Activity name shown in presence.
    pub name: String,
    /// Executable rules used to recognize this activity.
    #[serde(default)]
    pub executables: Option<Vec<Executable>>,
    /// Whether the activity definition requests a game hook.
    #[serde(default)]
    pub hook: bool,
    /// Process identifier populated after detection.
    pub pid: Option<u64>,
    /// Start time associated with the detected activity.
    pub timestamp: Option<String>,
    /// Primary presence text, including game-specific details when available.
    pub details: Option<String>,
    /// Secondary presence text.
    pub state: Option<String>,
}

/// Activity id used by synthetic "no activity" markers: the process scanner
/// forwards one when nothing is detected, and connectors treat it as "clear
/// the current presence".
pub const NULL_ACTIVITY_ID: &str = "null";

/// Build the synthetic "no activity" [`DetectableActivity`].
#[must_use]
pub fn null_activity() -> DetectableActivity {
    DetectableActivity {
        id: NULL_ACTIVITY_ID.to_string(),
        name: String::new(),
        executables: None,
        hook: false,
        pid: None,
        timestamp: None,
        details: None,
        state: None,
    }
}

/// Rule for matching a process to a detectable activity.
#[skip_serializing_none]
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub struct Executable {
    /// Whether the executable is a launcher rather than the game itself.
    #[serde(default)]
    pub is_launcher: bool,
    /// Executable name or path pattern.
    pub name: String,
    /// Operating system identifier for the rule.
    pub os: String,
    /// Optional command-line pattern required by the rule.
    pub arguments: Option<String>,
}
