//! Players on the session bus (MPRIS), read and driven with plain calls.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use zbus::blocking::{Connection, connection::Builder};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

use super::{Bus, Command, Player};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
/// Mirrors whatever other player was used last, so it would show up twice.
const MIRROR: &str = "org.mpris.MediaPlayer2.playerctld";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
/// A player that hangs must not hang the card for long.
const TIMEOUT: Duration = Duration::from_secs(1);

pub fn is_player(name: &str) -> bool {
    name.starts_with(PREFIX) && name != MIRROR
}

/// A string, an object path, or the first string of a list.
fn string(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        Value::Array(a) => a.iter().next().and_then(string),
        Value::Value(v) => string(v),
        _ => None,
    }
}

/// Players disagree on the integer type of times.
fn int(v: &Value) -> Option<i64> {
    match v {
        Value::I64(n) => Some(*n),
        Value::U64(n) => i64::try_from(*n).ok(),
        Value::I32(n) => Some((*n).into()),
        Value::U32(n) => Some((*n).into()),
        Value::F64(n) => Some(*n as i64),
        Value::Value(v) => int(v),
        _ => None,
    }
}

/// A player from its `org.mpris.MediaPlayer2.Player` properties.
pub fn parse(name: &str, props: &HashMap<String, OwnedValue>) -> Player {
    let get = |key: &str| props.get(key).map(|v| &**v);
    // A missing flag counts as yes: the call just does nothing then.
    let can = |key: &str| !matches!(get(key), Some(Value::Bool(false)));
    let meta: HashMap<String, OwnedValue> = props
        .get("Metadata")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default();
    let text = |key: &str| meta.get(key).and_then(|v| string(v)).unwrap_or_default();
    let control = can("CanControl");
    Player {
        name: name.to_string(),
        playing: get("PlaybackStatus")
            .and_then(string)
            .is_some_and(|s| s == "Playing"),
        title: text("xesam:title"),
        artist: text("xesam:artist"),
        art_url: text("mpris:artUrl"),
        track_id: meta
            .get("mpris:trackid")
            .and_then(|v| string(v))
            .filter(|t| !t.is_empty()),
        position_us: get("Position").and_then(int).unwrap_or(0).max(0),
        length_us: meta
            .get("mpris:length")
            .and_then(|v| int(v))
            .filter(|l| *l > 0),
        can_toggle: control && (can("CanPause") || can("CanPlay")),
        can_next: control && can("CanGoNext"),
        can_prev: control && can("CanGoPrevious"),
        can_seek: control && can("CanSeek"),
    }
}

/// The real session bus, connected when first needed and again after it
/// was lost.
#[derive(Default)]
pub struct SessionBus {
    conn: Option<Connection>,
}

impl SessionBus {
    fn conn(&mut self) -> Result<Connection> {
        if self.conn.is_none() {
            let conn = Builder::session()
                .and_then(|b| b.method_timeout(TIMEOUT).build())
                .context("could not reach the session bus")?;
            self.conn = Some(conn);
        }
        Ok(self.conn.clone().expect("just set"))
    }

    fn names(&mut self) -> Result<Vec<String>> {
        let reply = self.conn()?.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )?;
        let mut names: Vec<String> = reply.body().deserialize()?;
        names.retain(|n| is_player(n));
        names.sort();
        Ok(names)
    }

    fn player(&mut self, name: &str) -> Result<Player> {
        let reply = self.conn()?.call_method(
            Some(name),
            PATH,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &(PLAYER,),
        )?;
        let body = reply.body();
        let props: HashMap<String, OwnedValue> = body.deserialize()?;
        Ok(parse(name, &props))
    }

    fn call(&mut self, p: &Player, command: Command) -> Result<()> {
        let conn = self.conn()?;
        let name = Some(p.name.as_str());
        let plain = |method: &str| conn.call_method(name, PATH, Some(PLAYER), method, &());
        match command {
            Command::Toggle => plain("PlayPause")?,
            Command::Next => plain("Next")?,
            Command::Previous => plain("Previous")?,
            Command::Seek(secs) => {
                let to = i64::try_from(secs).unwrap_or(0).saturating_mul(1_000_000);
                let track = p
                    .track_id
                    .as_deref()
                    .and_then(|t| ObjectPath::try_from(t).ok());
                match track {
                    Some(track) => {
                        conn.call_method(name, PATH, Some(PLAYER), "SetPosition", &(track, to))?
                    }
                    // Without a proper track id only relative seeks work.
                    None => {
                        conn.call_method(name, PATH, Some(PLAYER), "Seek", &(to - p.position_us,))?
                    }
                }
            }
        };
        Ok(())
    }
}

impl Bus for SessionBus {
    fn players(&mut self) -> Vec<Player> {
        let names = match self.names() {
            Ok(names) => names,
            Err(e) => {
                tracing::debug!("no media players: {e:#}");
                self.conn = None;
                return Vec::new();
            }
        };
        names
            .iter()
            .filter_map(|n| {
                self.player(n)
                    .inspect_err(|e| tracing::debug!("media player {n}: {e:#}"))
                    .ok()
            })
            .collect()
    }

    fn run(&mut self, player: &Player, command: Command) {
        if let Err(e) = self.call(player, command) {
            tracing::info!("media player {}: {e:#}", player.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Array;

    fn own(v: impl Into<Value<'static>>) -> OwnedValue {
        v.into().try_to_owned().unwrap()
    }

    fn props(meta: HashMap<String, Value<'static>>, status: &str) -> HashMap<String, OwnedValue> {
        HashMap::from([
            ("PlaybackStatus".into(), own(status.to_string())),
            ("Position".into(), own(72_000_000i64)),
            ("CanGoPrevious".into(), own(false)),
            ("Metadata".into(), own(meta)),
        ])
    }

    #[test]
    fn parse_full() {
        let meta = HashMap::from([
            (
                "xesam:title".to_string(),
                Value::from("Weight of the World"),
            ),
            (
                "xesam:artist".to_string(),
                Value::from(Array::from(vec!["Keiichi Okabe", "J'Nique"])),
            ),
            ("mpris:artUrl".to_string(), Value::from("file:///a.jpg")),
            ("mpris:length".to_string(), Value::from(220_000_000i64)),
            (
                "mpris:trackid".to_string(),
                Value::from(ObjectPath::try_from("/track/1").unwrap()),
            ),
        ]);
        let p = parse("org.mpris.MediaPlayer2.x", &props(meta, "Playing"));
        assert!(p.playing);
        assert_eq!(p.title, "Weight of the World");
        assert_eq!(p.artist, "Keiichi Okabe");
        assert_eq!(p.art_url, "file:///a.jpg");
        assert_eq!(p.track_id.as_deref(), Some("/track/1"));
        assert_eq!(
            (p.position_us, p.length_us),
            (72_000_000, Some(220_000_000))
        );
        assert!(p.can_toggle && p.can_next && p.can_seek);
        assert!(!p.can_prev, "said no");
    }

    #[test]
    fn parse_odd_types() {
        let meta = HashMap::from([
            ("xesam:title".to_string(), Value::from(7u32)),
            ("xesam:artist".to_string(), Value::from("One Name")),
            ("mpris:length".to_string(), Value::from(5_000_000u64)),
            ("mpris:trackid".to_string(), Value::from("spotify:track:1")),
        ]);
        let p = parse("org.mpris.MediaPlayer2.x", &props(meta, "Paused"));
        assert!(!p.playing);
        assert_eq!((p.title.as_str(), p.artist.as_str()), ("", "One Name"));
        assert_eq!(p.length_us, Some(5_000_000));
        assert_eq!(p.track_id.as_deref(), Some("spotify:track:1"));

        let empty = parse("org.mpris.MediaPlayer2.x", &HashMap::new());
        assert_eq!((empty.position_us, empty.length_us), (0, None));
        // A stream's length of 0 or -1 is no length.
        let meta = HashMap::from([("mpris:length".to_string(), Value::from(-1i64))]);
        assert_eq!(parse("x", &props(meta, "Playing")).length_us, None);
    }

    #[test]
    fn playerctld_is_skipped() {
        assert!(is_player("org.mpris.MediaPlayer2.spotify"));
        assert!(!is_player(MIRROR));
        assert!(!is_player("org.mpris.MediaPlayer"));
        assert!(!is_player("dev.noctalia.Mpris"));
    }
}
