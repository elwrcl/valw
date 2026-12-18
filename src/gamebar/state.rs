//! What the gamebar remembers between runs, kept out of the config so a
//! read-only (home-manager) config still works.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CardPos {
    pub x: f32,
    pub y: f32,
    pub shown: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GamebarState {
    pub replay: bool,
    pub replay_seconds: u32,
    pub mic: bool,
    pub game_audio: bool,
    /// Key: `"<output>/<card id>"`.
    pub cards: BTreeMap<String, CardPos>,
}

/// The file, every key optional.
#[derive(Deserialize)]
struct File {
    replay: Option<bool>,
    replay_seconds: Option<u32>,
    mic: Option<bool>,
    game_audio: Option<bool>,
    cards: Option<BTreeMap<String, CardPos>>,
}

pub const REPLAY_SECONDS: [u32; 5] = [10, 30, 60, 120, 300];

/// `$XDG_STATE_HOME/valw/gamebar.toml`, falling back to `~/.local/state`.
pub fn default_path() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::home().join(".local/state"))
        .join("valw/gamebar.toml")
}

pub fn defaults() -> GamebarState {
    GamebarState {
        replay: false,
        replay_seconds: 30,
        mic: false,
        game_audio: true,
        cards: BTreeMap::new(),
    }
}

/// The remembered state, or the defaults if there is none or it is broken.
pub fn load(path: &Path) -> GamebarState {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return defaults(),
        Err(e) => {
            tracing::warn!("could not read {}: {e}", path.display());
            return defaults();
        }
    };
    match parse(&text) {
        Ok(state) => state,
        Err(e) => {
            tracing::warn!("ignoring {}: {e:#}", path.display());
            defaults()
        }
    }
}

fn parse(text: &str) -> Result<GamebarState> {
    let file: File = toml::from_str(text)?;
    let fallback = defaults();
    let replay_seconds = file.replay_seconds.unwrap_or(fallback.replay_seconds);
    if !REPLAY_SECONDS.contains(&replay_seconds) {
        bail!("replay_seconds must be 10, 30, 60, 120 or 300, not {replay_seconds}");
    }
    Ok(GamebarState {
        replay: file.replay.unwrap_or(fallback.replay),
        replay_seconds,
        mic: file.mic.unwrap_or(fallback.mic),
        game_audio: file.game_audio.unwrap_or(fallback.game_audio),
        cards: file.cards.unwrap_or(fallback.cards),
    })
}

pub fn save(path: &Path, state: &GamebarState) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    let text = toml::to_string(state).context("could not encode the gamebar state")?;
    crate::output::write_atomic(path, text.as_bytes())
}

/// `state` with every `KEY=VALUE` applied in order; the first bad pair is
/// an error naming it.
pub fn apply_sets(mut state: GamebarState, sets: &[String]) -> Result<GamebarState> {
    for pair in sets {
        let Some((key, value)) = pair.split_once('=') else {
            bail!("expected KEY=VALUE, not {pair:?}");
        };
        let flag = || match value {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(anyhow::anyhow!(
                "{key} must be true or false, not {value:?}"
            )),
        };
        match key {
            "replay" => state.replay = flag()?,
            "replay_seconds" => {
                state.replay_seconds = value
                    .parse()
                    .ok()
                    .filter(|s| REPLAY_SECONDS.contains(s))
                    .with_context(|| {
                        format!("replay_seconds must be 10, 30, 60, 120 or 300, not {value:?}")
                    })?;
            }
            "mic" => state.mic = flag()?,
            "game_audio" => state.game_audio = flag()?,
            _ => bail!("unknown gamebar key {key:?} (replay, replay_seconds, mic or game_audio)"),
        }
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_defaults_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(&dir.path().join("none.toml")), defaults());
    }

    #[test]
    fn state_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep/gamebar.toml");
        let mut state = defaults();
        state.mic = true;
        state.cards.insert(
            "HDMI-A-1/capture".into(),
            CardPos {
                x: 40.0,
                y: 60.0,
                shown: true,
            },
        );
        save(&path, &state).unwrap();
        assert_eq!(load(&path), state);
    }

    #[test]
    fn set_valid() {
        let sets = ["replay=true", "replay_seconds=60", "mic=true"].map(String::from);
        let s = apply_sets(defaults(), &sets).unwrap();
        assert!(s.replay && s.mic);
        assert_eq!(s.replay_seconds, 60);
    }

    #[test]
    fn set_rejects_bad_seconds() {
        let err = apply_sets(defaults(), &["replay_seconds=45".to_string()]).unwrap_err();
        assert!(
            format!("{err:#}").contains("10, 30, 60, 120 or 300"),
            "{err:#}"
        );
    }

    #[test]
    fn set_rejects_unknown_key() {
        let err = apply_sets(defaults(), &["foo=1".to_string()]).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown gamebar key \"foo\""),
            "{err:#}"
        );
    }

    #[test]
    fn broken_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gamebar.toml");
        std::fs::write(&path, "replay_seconds = 7\n").unwrap();
        assert_eq!(load(&path), defaults());
    }
}
