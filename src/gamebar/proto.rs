//! The line-based JSON protocol between `valw gamebar` clients and the
//! daemon.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::engine::Status;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "lowercase")]
pub enum Request {
    /// Open or close the panel.
    Toggle,
    /// Start or stop a manual recording.
    Record,
    /// Save the replay; `None` = the replay length setting.
    Save {
        #[serde(default)]
        seconds: Option<u32>,
    },
    /// Turn the replay on or off; `None` = flip it.
    Replay {
        #[serde(default)]
        on: Option<bool>,
    },
    /// `KEY=VALUE` settings, all applied or none.
    Set {
        pairs: Vec<String>,
    },
    State,
    /// Gamma boost on the focused output.
    Gamma {
        action: GammaAction,
    },
    /// Keep the connection: a `StatusJson` line now and on every change.
    Watch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GammaAction {
    On,
    Off,
    Toggle,
    /// Tenths: 14 = 1.4.
    Level(u8),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GammaJson {
    pub on: bool,
    pub level: f64,
    /// The output the boost is on.
    pub output: Option<String>,
    /// Another client (night light) holds the gamma.
    pub busy: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    pub error: Option<String>,
    pub status: Option<StatusJson>,
}

/// What clients see of the daemon. `--watch` gets a new line whenever any
/// field changes, so while recording `recording_secs` produces one a second.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusJson {
    /// The replay buffer is running.
    pub replay: bool,
    pub recording: bool,
    /// Whole seconds since the recording started.
    pub recording_secs: Option<u64>,
    pub replay_seconds: u32,
    pub mic: bool,
    pub game_audio: bool,
    /// The panel is open.
    pub panel: bool,
    pub last_clip: Option<PathBuf>,
    pub error: Option<String>,
    /// The output being captured.
    pub output: Option<String>,
    /// The theme's state colours as `#rrggbb`, for the Noctalia bridge.
    pub accents: AccentsJson,
    pub gamma: GammaJson,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccentsJson {
    pub rec: String,
    pub replay: String,
}

fn hex(c: [f32; 3]) -> String {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", b(c[0]), b(c[1]), b(c[2]))
}

/// Read once per process (the daemon's start); a theme change shows after
/// a daemon restart.
fn accents_json() -> AccentsJson {
    static ACCENTS: std::sync::OnceLock<AccentsJson> = std::sync::OnceLock::new();
    ACCENTS
        .get_or_init(|| {
            let a = crate::theme::accents();
            AccentsJson {
                rec: hex(a.rec),
                replay: hex(a.replay),
            }
        })
        .clone()
}

impl StatusJson {
    pub fn new(status: &Status, panel: bool, now: Instant) -> StatusJson {
        StatusJson {
            replay: status.replay,
            recording: status.recording.is_some(),
            recording_secs: status
                .recording
                .map(|since| now.saturating_duration_since(since).as_secs()),
            replay_seconds: status.settings.replay_seconds,
            mic: status.settings.mic,
            game_audio: status.settings.game_audio,
            panel,
            last_clip: status.last_clip.clone(),
            error: status.error.clone(),
            output: status.output.clone(),
            accents: accents_json(),
            // Off here; the daemon fills in its gamma state.
            gamma: GammaJson {
                on: false,
                level: f64::from(status.settings.gamma_level) / 10.0,
                output: None,
                busy: false,
            },
        }
    }
}

/// One message as a JSON line.
pub fn encode<T: Serialize>(message: &T) -> String {
    let mut line = serde_json::to_string(message).expect("messages always serialize");
    line.push('\n');
    line
}

pub fn parse_request(line: &str) -> Result<Request, String> {
    serde_json::from_str(line.trim()).map_err(|e| format!("bad request: {e}"))
}

/// The directory holding the lock and the `valw/` socket dir.
pub fn runtime_dir() -> PathBuf {
    crate::lock::default_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir)
}

/// `$XDG_RUNTIME_DIR/valw/gamebar.sock`.
pub fn socket_path() -> PathBuf {
    socket_in(&runtime_dir())
}

pub fn socket_in(runtime: &Path) -> PathBuf {
    runtime.join("valw/gamebar.sock")
}

/// `$XDG_RUNTIME_DIR/valw-gamebar.lock`: one daemon per session.
pub fn lock_in(runtime: &Path) -> PathBuf {
    runtime.join("valw-gamebar.lock")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::gamebar::state;

    #[test]
    fn proto_roundtrip() {
        let all = [
            Request::Toggle,
            Request::Record,
            Request::Save { seconds: None },
            Request::Save { seconds: Some(60) },
            Request::Replay { on: None },
            Request::Replay { on: Some(true) },
            Request::Replay { on: Some(false) },
            Request::Set {
                pairs: vec!["mic=true".into(), "replay_seconds=60".into()],
            },
            Request::State,
            Request::Watch,
            Request::Gamma {
                action: GammaAction::On,
            },
            Request::Gamma {
                action: GammaAction::Off,
            },
            Request::Gamma {
                action: GammaAction::Toggle,
            },
            Request::Gamma {
                action: GammaAction::Level(16),
            },
        ];
        for req in all {
            let line = encode(&req);
            assert!(line.ends_with('\n') && !line.trim_end().contains('\n'));
            assert_eq!(parse_request(&line), Ok(req));
        }
        assert_eq!(
            parse_request(r#"{"cmd":"gamma","action":"on"}"#),
            Ok(Request::Gamma {
                action: GammaAction::On
            })
        );
        assert_eq!(
            parse_request(r#"{"cmd":"gamma","action":{"level":14}}"#),
            Ok(Request::Gamma {
                action: GammaAction::Level(14)
            })
        );
        assert_eq!(
            parse_request(r#"{"cmd":"save"}"#),
            Ok(Request::Save { seconds: None })
        );
        assert_eq!(
            parse_request(r#"{"cmd":"replay"}"#),
            Ok(Request::Replay { on: None })
        );
        assert_eq!(parse_request(r#"{"cmd":"state"}"#), Ok(Request::State));
        assert!(parse_request(r#"{"cmd":"nope"}"#).is_err());
    }

    #[test]
    fn status_json_shape() {
        let start = Instant::now();
        let status = Status {
            replay: true,
            recording: Some(start),
            error: None,
            last_clip: Some("/c/x.mp4".into()),
            output: Some("HDMI-A-1".into()),
            settings: state::defaults(),
        };
        let json = StatusJson::new(&status, true, start + Duration::from_millis(134_900));
        let value = serde_json::to_value(&json).unwrap();
        let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        let mut want = vec![
            "replay",
            "recording",
            "recording_secs",
            "replay_seconds",
            "mic",
            "game_audio",
            "panel",
            "last_clip",
            "error",
            "output",
            "accents",
            "gamma",
        ];
        want.sort();
        assert_eq!(keys, want);
        let mut gamma: Vec<_> = value["gamma"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        gamma.sort();
        assert_eq!(gamma, ["busy", "level", "on", "output"]);
        // Off until the daemon says otherwise; the level is the setting.
        assert_eq!(value["gamma"]["on"], false);
        assert_eq!(value["gamma"]["level"], 1.4);
        assert_eq!(value["recording_secs"], 134);
        assert_eq!(value["recording"], true);
        assert_eq!(value["panel"], true);
        assert_eq!(value["replay_seconds"], 30);
        assert_eq!(value["last_clip"], "/c/x.mp4");
        assert!(value["error"].is_null());
        for key in ["rec", "replay"] {
            let c = value["accents"][key].as_str().unwrap();
            assert!(
                c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|d| d.is_ascii_hexdigit()),
                "{key}: {c}"
            );
        }
        assert_eq!(hex([0.812, 0.463, 0.439]), "#cf7670");

        let idle = Status {
            recording: None,
            ..status
        };
        let value = serde_json::to_value(StatusJson::new(&idle, false, start)).unwrap();
        assert!(value["recording_secs"].is_null());
        assert_eq!(value["recording"], false);
    }

    #[test]
    fn socket_and_lock_paths() {
        let run = Path::new("/run/user/1000");
        assert_eq!(
            socket_in(run),
            Path::new("/run/user/1000/valw/gamebar.sock")
        );
        assert_eq!(lock_in(run), Path::new("/run/user/1000/valw-gamebar.lock"));
    }
}
