//! valw's colours: palettes for the paint shader and the overlays, from
//! Noctalia's theme, from an image, or a built-in default.

use std::path::{Path, PathBuf};

use ab_glyph::FontRef;
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use image::RgbaImage;

pub mod gl;

/// Three colours, dark to light, as 0–1 sRGB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    pub base: [f32; 3],
    pub body: [f32; 3],
    pub highlight: [f32; 3],
}

impl Palette {
    pub const DEFAULT: Palette = Palette {
        base: [0.106, 0.122, 0.165],
        body: [0.180, 0.227, 0.322],
        highlight: [0.561, 0.651, 0.788],
    };

    pub fn lerp(&self, other: &Palette, t: f32) -> Palette {
        let t = t.clamp(0.0, 1.0);
        let mix = |a: [f32; 3], b: [f32; 3]| [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t);
        Palette {
            base: mix(self.base, other.base),
            body: mix(self.body, other.body),
            highlight: mix(self.highlight, other.highlight),
        }
    }
}

pub fn hex(s: &str) -> Option<[f32; 3]> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 || !s.is_ascii() {
        return None;
    }
    let v = |i: usize| {
        u8::from_str_radix(&s[i..i + 2], 16)
            .ok()
            .map(|v| v as f32 / 255.0)
    };
    Some([v(0)?, v(2)?, v(4)?])
}

/// What an animated surface does on a configure or a frame callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Draw (and ask for the next frame).
    Draw,
    /// Only ask for the next frame (an empty commit).
    Wait,
    /// Nothing: a frame is already on its way.
    Idle,
}

/// Frame-callback pacing for an animated surface: exactly one chain of
/// callbacks, however often the surface is configured, drawing on every
/// `every`-th callback.
#[derive(Debug, Clone)]
pub struct Pacer {
    every: u32,
    count: u32,
    running: bool,
}

impl Pacer {
    pub fn new(every: u32) -> Pacer {
        Pacer {
            every: every.max(1),
            count: 0,
            running: false,
        }
    }

    /// A configure: draw now, unless the chain already runs.
    pub fn configure(&mut self) -> Step {
        if self.running {
            Step::Idle
        } else {
            self.running = true;
            self.count = 0;
            Step::Draw
        }
    }

    /// A frame callback arrived.
    pub fn frame(&mut self) -> Step {
        self.count += 1;
        if self.count >= self.every {
            self.count = 0;
            Step::Draw
        } else {
            Step::Wait
        }
    }
}

/// A Noctalia community palette file at `mode`.
pub fn from_noctalia_file(text: &str, mode: &str) -> Option<Palette> {
    let json: serde_json::Value = serde_json::from_str(text).ok()?;
    let m = json.get(mode)?;
    Some(Palette {
        base: pick(m, &["surface", "mSurface"])?,
        body: pick(m, &["secondary", "mSecondary"])?,
        highlight: pick(m, &["primary", "mPrimary"])?,
    })
}

/// Colours for state: recording, replay, and label text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Accents {
    pub rec: [f32; 3],
    pub replay: [f32; 3],
    pub text: [f32; 3],
}

impl Accents {
    pub const DEFAULT: Accents = Accents {
        rec: [0.812, 0.463, 0.439],
        replay: [0.549, 0.639, 0.541],
        text: [0.941, 0.929, 0.902],
    };
}

/// The first of `keys` (dotted paths) that holds a colour in `m`.
fn pick(m: &serde_json::Value, keys: &[&str]) -> Option<[f32; 3]> {
    keys.iter().find_map(|k| {
        let v = k.split('.').try_fold(m, |v, part| v.get(part))?;
        hex(v.as_str()?)
    })
}

/// Accents from a Noctalia palette file at `mode`; any missing one keeps
/// its default.
pub fn accents_from_noctalia_file(text: &str, mode: &str) -> Accents {
    let d = Accents::DEFAULT;
    let Some(m) = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|j| j.get(mode).cloned())
    else {
        return d;
    };
    Accents {
        rec: pick(&m, &["error", "mError"]).unwrap_or(d.rec),
        replay: pick(&m, &["terminal.normal.green"]).unwrap_or(d.replay),
        text: pick(&m, &["on_surface", "mOnSurface"]).unwrap_or(d.text),
    }
}

/// Noctalia's current accents, or the defaults.
pub fn accents() -> Accents {
    noctalia_file()
        .map(|(text, mode)| accents_from_noctalia_file(&text, &mode))
        .unwrap_or(Accents::DEFAULT)
}

/// `[shell] font_family` from Noctalia's settings.
fn font_family(text: &str) -> Option<String> {
    let doc: toml::Table = text.parse().ok()?;
    let family = doc.get("shell")?.get("font_family")?.as_str()?.trim();
    (!family.is_empty()).then(|| family.to_string())
}

/// A font file, kept for the life of the process.
fn load_font(path: &Path) -> Option<FontRef<'static>> {
    let bytes = std::fs::read(path).ok()?;
    let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
    FontRef::try_from_slice(bytes).ok()
}

/// The file from fc-match's `%{family}\n%{file}` output, only if `family`
/// is among the matched families (fontconfig otherwise returns its
/// closest font).
fn matched_file(out: &str, family: &str) -> Option<PathBuf> {
    let (families, file) = out.split_once('\n')?;
    let file = file.trim();
    let has = families
        .split(',')
        .any(|f| f.trim().eq_ignore_ascii_case(family.trim()));
    (has && !file.is_empty()).then(|| PathBuf::from(file))
}

/// `cmd`'s stdout if it succeeds within `limit`; killed otherwise.
fn output_within(mut cmd: Command, limit: Duration) -> Option<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    Some(out)
}

/// The file fontconfig has for `family`, or None if it doesn't have it
/// (or takes longer than half a second).
fn fc_match(family: &str) -> Option<PathBuf> {
    let mut cmd = Command::new("fc-match");
    cmd.args(["-f", "%{family}\n%{file}", family]);
    matched_file(&output_within(cmd, Duration::from_millis(500))?, family)
}

static FONT: LazyLock<FontRef<'static>> = LazyLock::new(|| {
    let found = std::fs::read_to_string(state_dir().join("noctalia/settings.toml"))
        .ok()
        .and_then(|t| font_family(&t))
        .and_then(|f| fc_match(&f))
        .and_then(|p| load_font(&p));
    found.unwrap_or_else(|| {
        tracing::debug!("using the bundled font");
        crate::editor::text::FONT.clone()
    })
});

/// Noctalia's shell font, else the bundled DejaVu Sans Bold.
pub fn font() -> &'static FontRef<'static> {
    &FONT
}

/// The dominant colours of `img`, dark to light. Icons skip transparent and
/// near-grey pixels so the brand colour wins.
pub fn from_image(img: &RgbaImage, icon: bool) -> Palette {
    let step = ((img.width() * img.height()) as usize / 4096).max(1);
    let mut buckets = std::collections::HashMap::<(u8, u8, u8), (u32, [u64; 3])>::new();
    for p in img.pixels().step_by(step) {
        let [r, g, b, a] = p.0;
        if icon {
            let (max, min) = (r.max(g).max(b), r.min(g).min(b));
            if a < 128 || max - min < 24 {
                continue;
            }
        }
        let e = buckets.entry((r >> 5, g >> 5, b >> 5)).or_default();
        e.0 += 1;
        for (s, v) in e.1.iter_mut().zip([r, g, b]) {
            *s += v as u64;
        }
    }
    let mut groups: Vec<_> = buckets.into_values().collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.0));
    let mut pick: Vec<[f32; 3]> = Vec::new();
    for (n, sum) in groups {
        let c = sum.map(|s| s as f32 / n as f32 / 255.0);
        if pick
            .iter()
            .all(|p| (0..3).map(|i| (p[i] - c[i]).abs()).sum::<f32>() > 0.3)
        {
            pick.push(c);
        }
        if pick.len() == 3 {
            break;
        }
    }
    match pick.len() {
        0 => return Palette::DEFAULT,
        1 => {
            let c = pick[0];
            pick = vec![c.map(|v| v * 0.45), c, c.map(|v| v + (1.0 - v) * 0.5)];
        }
        2 => {
            let c = pick[1];
            pick.push(c.map(|v| v + (1.0 - v) * 0.5));
        }
        _ => {}
    }
    pick.sort_by(|a, b| (a[0] + a[1] + a[2]).total_cmp(&(b[0] + b[1] + b[2])));
    Palette {
        base: pick[0],
        body: pick[1],
        highlight: pick[2],
    }
}

/// `noctalia msg <args>`'s output, or None (not installed, failing, or
/// slower than a second).
fn noctalia(args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("noctalia");
    cmd.arg("msg").args(args);
    output_within(cmd, Duration::from_secs(1)).map(|out| out.trim().to_string())
}

/// Noctalia's current palette, or the default.
pub fn current() -> Palette {
    noctalia_palette().unwrap_or_else(|| {
        tracing::debug!("using the default palette");
        Palette::DEFAULT
    })
}

fn noctalia_palette() -> Option<Palette> {
    let (text, mode) = noctalia_file()?;
    from_noctalia_file(&text, &mode)
}

/// The community palette file Noctalia uses and its mode.
fn noctalia_file() -> Option<(String, String)> {
    // Noctalia keeps the live choice in its state settings (theme-mode-set
    // writes there); its config holds the initial one. Reading the files is
    // instant, unlike `noctalia msg`, and this runs before every overlay.
    let state = state_dir().join("noctalia/settings.toml");
    let config = crate::config::home().join(".config/noctalia/config.toml");
    let (source, name, mode) = [state, config]
        .iter()
        .find_map(|p| theme_choice(&std::fs::read_to_string(p).ok()?))?;
    if source != "community" {
        return None;
    }
    let file = state_dir()
        .join("noctalia/community-palettes")
        .join(format!("{}.json", name.replace(' ', "%20")));
    Some((std::fs::read_to_string(file).ok()?, mode))
}

fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::home().join(".local/state"))
}

/// `(source, community palette, mode)` from a Noctalia settings file.
fn theme_choice(text: &str) -> Option<(String, String, String)> {
    let doc: toml::Table = text.parse().ok()?;
    let theme = doc.get("theme")?.as_table()?;
    let get = |k: &str| theme.get(k)?.as_str().map(str::to_string);
    Some((
        get("source")?,
        get("community_palette").unwrap_or_default(),
        get("mode").unwrap_or_else(|| "dark".into()),
    ))
}

/// The wallpaper Noctalia shows on `connector`.
pub fn wallpaper(connector: &str) -> Option<PathBuf> {
    noctalia(&["wallpaper-get", connector])
        .map(PathBuf::from)
        .filter(|p| p.exists())
}

/// The folder Noctalia takes wallpapers from, else `~/Pictures`.
pub fn wallpaper_dir() -> PathBuf {
    let home = crate::config::home();
    noctalia(&["config-get", "wallpaper.directory"])
        .and_then(|out| toml_string(&out))
        .filter(|dir| !dir.is_empty())
        .map(|dir| match dir.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => PathBuf::from(dir),
        })
        .unwrap_or_else(|| home.join("Pictures"))
}

/// `config-get` prints a TOML value.
fn toml_string(value: &str) -> Option<String> {
    let doc: toml::Table = format!("v = {value}").parse().ok()?;
    Some(doc.get("v")?.as_str()?.to_string())
}

/// Has Noctalia show `path` on `output`, or on all of them. Blocks.
pub fn set_wallpaper(output: Option<&str>, path: &Path) -> Result<(), String> {
    let out = Command::new("noctalia")
        .args(["msg", "wallpaper-set"])
        .args(output)
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run noctalia: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said = match said.trim() {
        "" => String::from_utf8_lossy(&out.stdout),
        _ => said,
    };
    let line = said.lines().find(|l| !l.trim().is_empty());
    let line = line.unwrap_or("noctalia failed").trim();
    Err(line.strip_prefix("error: ").unwrap_or(line).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    const FILE: &str = r##"{"dark":{"mPrimary":"#cabaaa","mSecondary":"#73685F","mSurface":"#1e1d1b"},
                           "light":{"mPrimary":"#262524","mSecondary":"#736B5E","mSurface":"#D4C1A8"}}"##;

    fn close(a: [f32; 3], b: [f32; 3]) -> bool {
        (0..3).all(|i| (a[i] - b[i]).abs() < 0.01)
    }

    // A trimmed copy of Noctalia's current community palette shape.
    const NEW_FILE: &str = r##"{"version":2,"dark":{"primary":"#cabaaa","secondary":"#73685F",
        "error":"#cf7670","surface":"#1e1d1b","on_surface":"#f0ede6",
        "terminal":{"normal":{"red":"#cf7670","green":"#8ca38a"}}}}"##;

    #[test]
    fn palette_new_keys() {
        let p = from_noctalia_file(NEW_FILE, "dark").unwrap();
        assert!(close(p.base, hex("#1e1d1b").unwrap()));
        assert!(close(p.body, hex("#73685F").unwrap()));
        assert!(close(p.highlight, hex("#cabaaa").unwrap()));
        // The old m-prefixed style still parses.
        let old = from_noctalia_file(FILE, "dark").unwrap();
        assert!(close(old.body, hex("#73685F").unwrap()));
    }

    #[test]
    fn accents_from_palette() {
        let custom = r##"{"dark":{"error":"#ff0000","on_surface":"#ffffff",
            "terminal":{"normal":{"green":"#00ff00"}}}}"##;
        let a = accents_from_noctalia_file(custom, "dark");
        assert!(close(a.rec, [1.0, 0.0, 0.0]));
        assert!(close(a.replay, [0.0, 1.0, 0.0]));
        assert!(close(a.text, [1.0, 1.0, 1.0]));
        let old = r##"{"dark":{"mError":"#0000ff","mOnSurface":"#000000"}}"##;
        let a = accents_from_noctalia_file(old, "dark");
        assert!(close(a.rec, [0.0, 0.0, 1.0]));
        assert!(close(a.text, [0.0, 0.0, 0.0]));
        assert!(
            close(a.replay, Accents::DEFAULT.replay),
            "missing key: default"
        );
    }

    #[test]
    fn accents_default() {
        let d = Accents::DEFAULT;
        assert!(close(d.rec, hex("#cf7670").unwrap()));
        assert!(close(d.replay, hex("#8ca38a").unwrap()));
        assert!(close(d.text, hex("#f0ede6").unwrap()));
        assert_eq!(accents_from_noctalia_file("not json", "dark"), d);
        assert_eq!(accents_from_noctalia_file(NEW_FILE, "sepia"), d);
    }

    #[test]
    fn font_family_from_settings() {
        let text = "[bar]\nx = 1\n\n[shell]\nfont_family = \"Share Tech Mono\"\n";
        assert_eq!(font_family(text).as_deref(), Some("Share Tech Mono"));
        assert_eq!(font_family("[shell]\n"), None);
        assert_eq!(font_family("[shell]\nfont_family = \"  \"\n"), None);
        assert_eq!(font_family("not toml ["), None);
    }

    #[test]
    fn fc_match_only_the_asked_family() {
        let found = "Share Tech Mono\n/f/ShareTechMono-Regular.ttf";
        assert_eq!(
            matched_file(found, "share tech mono"),
            Some(PathBuf::from("/f/ShareTechMono-Regular.ttf"))
        );
        let several = "JetBrainsMono Nerd Font,JetBrainsMono NF\n/f/JBM.ttf";
        assert_eq!(
            matched_file(several, "JetBrainsMono NF"),
            Some(PathBuf::from("/f/JBM.ttf"))
        );
        // fontconfig's closest match for a missing family isn't used.
        assert_eq!(matched_file(several, "Share Tech Mono"), None);
        assert_eq!(matched_file("Share Tech Mono\n", "Share Tech Mono"), None);
        assert_eq!(matched_file("", "Share Tech Mono"), None);
    }

    #[test]
    fn slow_commands_time_out() {
        let mut slow = Command::new("sleep");
        slow.arg("5");
        let start = Instant::now();
        assert_eq!(output_within(slow, Duration::from_millis(100)), None);
        assert!(start.elapsed() < Duration::from_secs(2));
        let mut quick = Command::new("echo");
        quick.arg("hi");
        assert_eq!(
            output_within(quick, Duration::from_secs(2)).as_deref(),
            Some("hi\n")
        );
    }

    #[test]
    fn font_file_falls_back() {
        assert!(load_font(Path::new("/nonexistent/font.ttf")).is_none());
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.ttf");
        std::fs::write(&junk, b"not a font").unwrap();
        assert!(load_font(&junk).is_none());
        // Whatever the machine has, font() gives a usable font.
        use ab_glyph::Font;
        assert_ne!(font().glyph_id('A').0, 0);
    }

    #[test]
    fn toml_string_reads_config_get() {
        assert_eq!(toml_string("'/a b'").as_deref(), Some("/a b"));
        assert_eq!(toml_string("\"/ü\"").as_deref(), Some("/ü"));
        assert_eq!(toml_string("3"), None);
        assert_eq!(toml_string("error: no such key"), None);
    }

    #[test]
    fn hex_parses() {
        assert!(close(hex("#ff8000").unwrap(), [1.0, 0.502, 0.0]));
        assert!(close(hex("D4C1A8").unwrap(), [0.831, 0.757, 0.659]));
        assert_eq!(hex("#12"), None);
    }

    #[test]
    fn noctalia_palette_per_mode() {
        let light = from_noctalia_file(FILE, "light").unwrap();
        assert!(close(light.base, hex("#D4C1A8").unwrap()));
        assert!(close(light.body, hex("#736B5E").unwrap()));
        assert!(close(light.highlight, hex("#262524").unwrap()));
        let dark = from_noctalia_file(FILE, "dark").unwrap();
        assert!(close(dark.base, hex("#1e1d1b").unwrap()));
        assert_eq!(from_noctalia_file(FILE, "sepia"), None);
        assert_eq!(from_noctalia_file("{}", "light"), None);
        assert_eq!(from_noctalia_file("not json", "light"), None);
    }

    #[test]
    fn image_palette_is_dark_to_light() {
        let img = RgbaImage::from_fn(30, 30, |x, _| match x / 10 {
            0 => Rgba([250, 240, 20, 255]),
            1 => Rgba([20, 30, 160, 255]),
            _ => Rgba([200, 30, 30, 255]),
        });
        let p = from_image(&img, false);
        let lum = |c: [f32; 3]| c[0] + c[1] + c[2];
        assert!(
            lum(p.base) < lum(p.body) && lum(p.body) < lum(p.highlight),
            "{p:?}"
        );
    }

    #[test]
    fn icon_palettes_ignore_transparent_and_grey() {
        let img = RgbaImage::from_fn(30, 30, |x, y| {
            if x < 15 {
                Rgba([0, 0, 0, 0])
            } else if y < 10 {
                Rgba([128, 128, 128, 255])
            } else {
                Rgba([30, 160, 220, 255])
            }
        });
        let p = from_image(&img, true);
        for c in [p.base, p.body, p.highlight] {
            assert!(c[2] > c[0], "blue family, not grey or black: {p:?}");
        }
    }

    #[test]
    fn theme_choice_from_settings() {
        let text = "[bar]\nx = 1\n\n[theme]\ncommunity_palette = \"Kemuri Susu\"\nmode = \"dark\"\nsource = \"community\"\n\n[wallpaper]\n";
        assert_eq!(
            theme_choice(text),
            Some(("community".into(), "Kemuri Susu".into(), "dark".into()))
        );
        assert_eq!(
            theme_choice("[theme]\nmode = \"dark\"\n"),
            None,
            "no source"
        );
        assert_eq!(theme_choice("not toml ["), None);
    }

    #[test]
    fn hex_rejects_non_ascii_without_panicking() {
        assert_eq!(hex("aé€"), None);
        assert_eq!(hex("#ééé"), None);
    }

    #[test]
    fn one_frame_chain_per_surface() {
        let mut p = Pacer::new(2);
        assert_eq!(
            p.configure(),
            Step::Draw,
            "first configure starts the chain"
        );
        assert_eq!(
            p.configure(),
            Step::Idle,
            "a reconfigure doesn't start a second one"
        );
        assert_eq!(p.frame(), Step::Wait);
        assert_eq!(p.frame(), Step::Draw);
        assert_eq!(p.frame(), Step::Wait);
        let mut every = Pacer::new(1);
        every.configure();
        assert_eq!(every.frame(), Step::Draw);
        assert_eq!(every.frame(), Step::Draw);
    }

    #[test]
    fn lerp_eases() {
        let a = Palette::DEFAULT;
        let b = Palette {
            base: [1.0; 3],
            body: [1.0; 3],
            highlight: [1.0; 3],
        };
        assert_eq!(a.lerp(&b, 0.0), a);
        assert_eq!(a.lerp(&b, 1.0), b);
    }
}
