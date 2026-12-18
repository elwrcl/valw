//! Game folder names, clip paths and the recent-clips list.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Local};

// The RECENT CLIPS card (Task 7) is the first user.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub struct Clip {
    pub game: String,
    pub path: PathBuf,
    pub modified: SystemTime,
}

const MAX_NAME: usize = 80;

fn sanitise(s: &str) -> String {
    let spaced: String = s
        .chars()
        .map(|c| if c == '/' || c.is_control() { ' ' } else { c })
        .collect();
    let joined = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim_start_matches('.').trim();
    trimmed
        .chars()
        .take(MAX_NAME)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Folder name for a game: window title, else app id, else `Desktop`.
pub fn game_name(title: Option<&str>, app_id: Option<&str>) -> String {
    [title, app_id]
        .into_iter()
        .flatten()
        .map(sanitise)
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "Desktop".into())
}

/// `root/game/<timestamp>.mp4`, with `-2`, `-3`, … added on a clash.
/// (`output::unique_path` uses ` (2)`, so this has its own loop.)
pub fn clip_path(root: &Path, game: &str, now: &DateTime<Local>) -> PathBuf {
    let dir = root.join(game);
    let stamp = now.format("%Y-%m-%d_%H-%M-%S").to_string();
    let first = dir.join(format!("{stamp}.mp4"));
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|n| dir.join(format!("{stamp}-{n}.mp4")))
        .find(|p| !p.exists())
        .expect("some suffix is free")
}

pub fn tmp_dir(root: &Path) -> PathBuf {
    root.join(".tmp")
}

/// Newest `n` clips: `*.mp4` one level below `root`, skipping `.tmp`.
// The RECENT CLIPS card (Task 7) is the first user.
#[allow(dead_code)]
pub fn recent(root: &Path, n: usize) -> Vec<Clip> {
    let mut clips = Vec::new();
    let Ok(games) = std::fs::read_dir(root) else {
        return clips;
    };
    for game in games.flatten() {
        let game_name = game.file_name().to_string_lossy().into_owned();
        if game_name == ".tmp" || !game.path().is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(game.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().is_none_or(|e| e != "mp4") {
                continue;
            }
            let Ok(modified) = file.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            clips.push(Clip {
                game: game_name.clone(),
                path,
                modified,
            });
        }
    }
    clips.sort_by_key(|c| std::cmp::Reverse(c.modified));
    clips.truncate(n);
    clips
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs;

    #[test]
    fn title_wins() {
        assert_eq!(
            game_name(Some("Left 4 Dead 2"), Some("hl2_linux")),
            "Left 4 Dead 2"
        );
    }

    #[test]
    fn app_id_when_title_blank() {
        assert_eq!(game_name(Some("   "), Some("hl2_linux")), "hl2_linux");
    }

    #[test]
    fn desktop_when_nothing() {
        assert_eq!(game_name(None, None), "Desktop");
    }

    #[test]
    fn slashes_and_newlines() {
        assert_eq!(game_name(Some("a/b\nc"), None), "a b c");
    }

    #[test]
    fn no_hidden_dir() {
        assert_eq!(game_name(Some(".hidden"), None), "hidden");
    }

    #[test]
    fn long_title_cut() {
        let long = "é".repeat(300);
        let name = game_name(Some(&long), None);
        assert_eq!(name.chars().count(), 80);
    }

    #[test]
    fn clash_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 18, 21, 4, 33).unwrap();
        fs::create_dir_all(dir.path().join("G")).unwrap();
        fs::write(dir.path().join("G/2026-12-18_21-04-33.mp4"), b"").unwrap();
        let p = clip_path(dir.path(), "G", &now);
        assert_eq!(p, dir.path().join("G/2026-12-18_21-04-33-2.mp4"));
        fs::write(&p, b"").unwrap();
        let p = clip_path(dir.path(), "G", &now);
        assert_eq!(p, dir.path().join("G/2026-12-18_21-04-33-3.mp4"));
    }

    #[test]
    fn recent_newest_first_skips_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let mk = |rel: &str, secs: u64| {
            let p = dir.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let f = fs::File::create(&p).unwrap();
            f.set_modified(t0 + std::time::Duration::from_secs(secs))
                .unwrap();
        };
        mk("A/old.mp4", 1);
        mk("B/new.mp4", 3);
        mk("A/mid.mp4", 2);
        mk(".tmp/x.mp4", 9);
        let clips = recent(dir.path(), 10);
        let names: Vec<_> = clips
            .iter()
            .map(|c| c.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["new.mp4", "mid.mp4", "old.mp4"]);
        assert_eq!(clips[0].game, "B");
        assert_eq!(recent(dir.path(), 2).len(), 2);
    }
}
