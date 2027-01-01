//! Where the panel's strip, cards and controls go, in logical px of the
//! output, and what a click on them does.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::draw::Cx;
use crate::gamebar::clips::{self, Clip};
use crate::gamebar::media::{self, cover::Cover, mosaic::Mosaic};
use crate::gamebar::proto::{GammaAction, Request, StatusJson};
use crate::gamebar::state::{CardPos, REPLAY_SECONDS};
pub use crate::picker::layout::Rect;

/// A card's title row.
pub const HEADER: f32 = 22.0;
/// A control row.
pub const ROW: f32 = 26.0;
/// A clip row.
pub const CLIP_ROW: f32 = 22.0;
pub const PAD: f32 = 10.0;
/// The cell-grid strip along a card's bottom edge.
pub const GRID: f32 = 8.0;
pub const STRIP_Y: f32 = 16.0;
pub const STRIP_H: f32 = 26.0;
pub const STRIP_ITEM_W: f32 = 104.0;
/// The first card's default spot; the others line up on the right.
pub const MARGIN: f32 = 24.0;
pub const TOP: f32 = 64.0;
const CLIPS_SHOWN: usize = 5;

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Engine(Request),
    OpenPath(PathBuf),
    Media(media::Command),
}

/// One card of the panel.
pub trait Module {
    fn id(&self) -> &'static str;
    fn title(&self) -> &'static str;
    fn size(&self) -> (f32, f32);
    fn draw(&self, cx: &mut Cx, rect: Rect, status: &StatusJson);
    /// `at` is relative to the card's top-left.
    fn click(&mut self, at: (f32, f32), status: &StatusJson) -> Option<Action>;
    /// Default spot in the left column (else down the right).
    fn left(&self) -> bool {
        false
    }
    /// The MEDIA card, which gets its own updates and animates.
    fn media(&self) -> Option<&MediaCard> {
        None
    }
    fn media_mut(&mut self) -> Option<&mut MediaCard> {
        None
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub id: &'static str,
    pub rect: Rect,
    pub shown: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Board {
    pub strip: Vec<Rect>,
    pub cards: Vec<Card>,
    size: (f32, f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    Strip(usize),
    /// A card and the point relative to its top-left.
    Card(usize, (f32, f32)),
    Backdrop,
}

fn key(output: &str, id: &str) -> String {
    format!("{output}/{id}")
}

impl Board {
    /// The strip at the top centre and a card per module, where `saved`
    /// left them on `output` or at their default spot.
    pub fn new(
        output: &str,
        size: (f32, f32),
        saved: &BTreeMap<String, CardPos>,
        modules: &[&dyn Module],
    ) -> Board {
        let total = modules.len() as f32 * STRIP_ITEM_W;
        let left = ((size.0 - total) / 2.0).round();
        let strip = (0..modules.len())
            .map(|i| Rect {
                x: left + i as f32 * STRIP_ITEM_W,
                y: STRIP_Y,
                w: STRIP_ITEM_W,
                h: STRIP_H,
            })
            .collect();
        // Default spots: the first card and left-column cards down the
        // left, the rest down the right.
        let (mut left_y, mut right_y) = (TOP, TOP);
        let cards = modules
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let (w, h) = m.size();
                let (x, y) = if i == 0 || m.left() {
                    let y = left_y;
                    left_y += h + MARGIN;
                    (MARGIN, y)
                } else {
                    let y = right_y;
                    right_y += h + MARGIN;
                    (size.0 - w - MARGIN, y)
                };
                let (rect, shown) = match saved.get(&key(output, m.id())) {
                    Some(p) => (
                        Rect {
                            x: p.x,
                            y: p.y,
                            w,
                            h,
                        },
                        p.shown,
                    ),
                    None => (Rect { x, y, w, h }, true),
                };
                Card {
                    id: m.id(),
                    rect: clamp(rect, size),
                    shown,
                }
            })
            .collect();
        Board { strip, cards, size }
    }

    /// The output size it was laid out for, in logical px.
    pub fn size(&self) -> (f32, f32) {
        self.size
    }

    pub fn hit(&self, p: (f32, f32)) -> Hit {
        if let Some(i) = self.strip.iter().position(|r| r.contains(p)) {
            return Hit::Strip(i);
        }
        // Later cards are drawn on top.
        self.cards
            .iter()
            .enumerate()
            .rev()
            .find(|(_, c)| c.shown && c.rect.contains(p))
            .map_or(Hit::Backdrop, |(i, c)| {
                Hit::Card(i, (p.0 - c.rect.x, p.1 - c.rect.y))
            })
    }

    /// Shows or hides card `i` (a click on its strip entry).
    pub fn toggle(&mut self, i: usize) {
        if let Some(c) = self.cards.get_mut(i) {
            c.shown = !c.shown;
        }
    }

    /// Moves card `i` by `delta`, keeping it fully on screen.
    pub fn drag(&mut self, i: usize, delta: (f32, f32)) {
        let size = self.size;
        if let Some(c) = self.cards.get_mut(i) {
            let moved = Rect {
                x: c.rect.x + delta.0,
                y: c.rect.y + delta.1,
                ..c.rect
            };
            c.rect = clamp(moved, size);
        }
    }

    /// What to remember in `gamebar.toml`.
    pub fn positions(&self, output: &str) -> BTreeMap<String, CardPos> {
        self.cards
            .iter()
            .map(|c| {
                let pos = CardPos {
                    x: c.rect.x,
                    y: c.rect.y,
                    shown: c.shown,
                };
                (key(output, c.id), pos)
            })
            .collect()
    }
}

/// `r` moved fully inside `size` (to the top-left if it can't fit).
fn clamp(r: Rect, size: (f32, f32)) -> Rect {
    Rect {
        x: r.x.min(size.0 - r.w).max(0.0),
        y: r.y.min(size.1 - r.h).max(0.0),
        ..r
    }
}

/// The CAPTURE card's controls, relative to the card.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureParts {
    pub replay_row: Rect,
    pub replay_toggle: Rect,
    pub chip: Rect,
    pub save: Rect,
    pub rec: Rect,
    pub mic_row: Rect,
    pub mic_toggle: Rect,
    pub audio_row: Rect,
    pub audio_toggle: Rect,
    /// Under the audio toggles: says that changes restart the replay.
    pub hint_row: Rect,
    pub output_row: Rect,
    pub status_row: Rect,
}

/// The restart hint's row, shorter than a control row.
pub const HINT: f32 = 16.0;
pub const CAPTURE_SIZE: (f32, f32) = (272.0, HEADER + PAD + 6.0 * ROW + HINT + GRID);
pub const TOGGLE: (f32, f32) = (26.0, 10.0);
pub const CHIP_W: f32 = 44.0;

pub fn capture_parts() -> CaptureParts {
    let w = CAPTURE_SIZE.0;
    let row = |i: usize| Rect {
        x: 0.0,
        y: HEADER + PAD / 2.0 + i as f32 * ROW,
        w,
        h: ROW,
    };
    // A toggle at the right end of a row.
    let toggle = |r: Rect| Rect {
        x: w - PAD - TOGGLE.0,
        y: r.y + (ROW - TOGGLE.1) / 2.0,
        w: TOGGLE.0,
        h: TOGGLE.1,
    };
    let replay_row = row(0);
    let replay_toggle = toggle(replay_row);
    let chip = Rect {
        x: replay_toggle.x - 8.0 - CHIP_W,
        y: replay_row.y + 4.0,
        w: CHIP_W,
        h: ROW - 8.0,
    };
    let buttons = row(1);
    let inner = w - 2.0 * PAD - 8.0;
    let save = Rect {
        x: PAD,
        y: buttons.y + 3.0,
        w: (inner * 0.58).round(),
        h: ROW - 6.0,
    };
    let rec = Rect {
        x: save.x + save.w + 8.0,
        w: w - PAD - (save.x + save.w + 8.0),
        ..save
    };
    let (mic_row, audio_row) = (row(2), row(3));
    let hint_row = Rect { h: HINT, ..row(4) };
    // The rows under the hint move down by its height.
    let below = |i: usize| Rect {
        y: row(i).y + HINT,
        ..row(i)
    };
    CaptureParts {
        replay_row,
        replay_toggle,
        chip,
        save,
        rec,
        mic_row,
        mic_toggle: toggle(mic_row),
        audio_row,
        audio_toggle: toggle(audio_row),
        hint_row,
        output_row: below(4),
        status_row: below(5),
    }
}

/// The replay length after `now`, wrapping around.
pub fn next_length(now: u32) -> u32 {
    match REPLAY_SECONDS.iter().position(|&s| s == now) {
        Some(i) => REPLAY_SECONDS[(i + 1) % REPLAY_SECONDS.len()],
        None => crate::gamebar::state::defaults().replay_seconds,
    }
}

fn set(pair: String) -> Option<Action> {
    Some(Action::Engine(Request::Set { pairs: vec![pair] }))
}

/// Replay, save, record, audio toggles and the captured output.
#[derive(Debug, Default)]
pub struct CaptureCard;

impl Module for CaptureCard {
    fn id(&self) -> &'static str {
        "capture"
    }

    fn title(&self) -> &'static str {
        "CAPTURE"
    }

    fn size(&self) -> (f32, f32) {
        CAPTURE_SIZE
    }

    fn draw(&self, cx: &mut Cx, rect: Rect, status: &StatusJson) {
        super::draw::capture(cx, rect, status);
    }

    fn click(&mut self, at: (f32, f32), status: &StatusJson) -> Option<Action> {
        let p = capture_parts();
        // Replay, length and audio are locked while recording.
        let locked = status.recording;
        if p.rec.contains(at) {
            Some(Action::Engine(Request::Record))
        } else if p.save.contains(at) {
            (status.replay && !locked).then_some(Action::Engine(Request::Save { seconds: None }))
        } else if locked {
            None
        } else if p.chip.contains(at) {
            set(format!(
                "replay_seconds={}",
                next_length(status.replay_seconds)
            ))
        } else if p.replay_row.contains(at) {
            Some(Action::Engine(Request::Replay { on: None }))
        } else if p.mic_row.contains(at) {
            set(format!("mic={}", !status.mic))
        } else if p.audio_row.contains(at) {
            set(format!("game_audio={}", !status.game_audio))
        } else {
            None
        }
    }
}

pub const CLIPS_SIZE: (f32, f32) = (248.0, HEADER + PAD + CLIPS_SHOWN as f32 * CLIP_ROW + GRID);

/// The newest clips, read when the panel opens.
#[derive(Debug, Default)]
pub struct ClipsCard {
    pub clips: Vec<Clip>,
}

impl ClipsCard {
    pub fn new(clips: Vec<Clip>) -> ClipsCard {
        ClipsCard { clips }
    }

    pub fn open(root: &Path) -> ClipsCard {
        ClipsCard::new(clips::recent(root, CLIPS_SHOWN))
    }

    /// Clip row `i`, relative to the card.
    pub fn row(i: usize) -> Rect {
        Rect {
            x: 0.0,
            y: HEADER + PAD / 2.0 + i as f32 * CLIP_ROW,
            w: CLIPS_SIZE.0,
            h: CLIP_ROW,
        }
    }
}

impl Module for ClipsCard {
    fn id(&self) -> &'static str {
        "clips"
    }

    fn title(&self) -> &'static str {
        "RECENT CLIPS"
    }

    fn size(&self) -> (f32, f32) {
        CLIPS_SIZE
    }

    fn draw(&self, cx: &mut Cx, rect: Rect, _status: &StatusJson) {
        super::draw::clips(cx, rect, &self.clips);
    }

    fn click(&mut self, at: (f32, f32), _status: &StatusJson) -> Option<Action> {
        let i = (0..self.clips.len()).find(|&i| ClipsCard::row(i).contains(at))?;
        let folder = self.clips[i].path.parent()?.to_path_buf();
        Some(Action::OpenPath(folder))
    }
}

/// The DISPLAY card's controls, relative to the card.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayParts {
    pub gamma_row: Rect,
    pub gamma_toggle: Rect,
    pub level_row: Rect,
    /// `-`: one step down.
    pub down: Rect,
    pub level: Rect,
    /// `+`: one step up.
    pub up: Rect,
    pub output_row: Rect,
    pub status_row: Rect,
}

pub const DISPLAY_SIZE: (f32, f32) = (272.0, HEADER + PAD + 4.0 * ROW + GRID);

pub fn display_parts() -> DisplayParts {
    let w = DISPLAY_SIZE.0;
    let row = |i: usize| Rect {
        x: 0.0,
        y: HEADER + PAD / 2.0 + i as f32 * ROW,
        w,
        h: ROW,
    };
    let gamma_row = row(0);
    let gamma_toggle = Rect {
        x: w - PAD - TOGGLE.0,
        y: gamma_row.y + (ROW - TOGGLE.1) / 2.0,
        w: TOGGLE.0,
        h: TOGGLE.1,
    };
    let level_row = row(1);
    // `- 1.4 +` at the right end of the row.
    let arrow = |x: f32| Rect {
        x,
        y: level_row.y + 4.0,
        w: 22.0,
        h: ROW - 8.0,
    };
    let up = arrow(w - PAD - 22.0);
    let level = Rect {
        x: up.x - 4.0 - CHIP_W,
        w: CHIP_W,
        ..up
    };
    let down = arrow(level.x - 4.0 - 22.0);
    DisplayParts {
        gamma_row,
        gamma_toggle,
        level_row,
        down,
        level,
        up,
        output_row: row(2),
        status_row: row(3),
    }
}

/// Gamma boost: on/off, level, the output it is on.
#[derive(Debug, Default)]
pub struct DisplayCard;

impl Module for DisplayCard {
    fn id(&self) -> &'static str {
        "display"
    }

    fn title(&self) -> &'static str {
        "DISPLAY"
    }

    fn size(&self) -> (f32, f32) {
        DISPLAY_SIZE
    }

    fn draw(&self, cx: &mut Cx, rect: Rect, status: &StatusJson) {
        super::draw::display(cx, rect, status);
    }

    fn click(&mut self, at: (f32, f32), status: &StatusJson) -> Option<Action> {
        let p = display_parts();
        let tenths = (status.gamma.level * 10.0).round() as u8;
        let gamma = |action| Some(Action::Engine(Request::Gamma { action }));
        if p.down.contains(at) {
            (tenths > crate::gamebar::gamma::MIN_TENTHS)
                .then(|| gamma(GammaAction::Level(tenths - 1)))
                .flatten()
        } else if p.up.contains(at) {
            (tenths < crate::gamebar::gamma::MAX_TENTHS)
                .then(|| gamma(GammaAction::Level(tenths + 1)))
                .flatten()
        } else if p.gamma_row.contains(at) {
            gamma(GammaAction::Toggle)
        } else {
            None
        }
    }

    fn left(&self) -> bool {
        true
    }
}

/// The mosaic's side: 4 px per square.
pub const COVER: f32 = 128.0;
pub const MEDIA_SIZE: (f32, f32) = (320.0, HEADER + PAD + COVER + ROW + GRID + 2.0);

/// The MEDIA card's controls, relative to the card.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MediaParts {
    pub cover: Rect,
    pub title: Rect,
    pub artist: Rect,
    pub prev: Rect,
    pub toggle: Rect,
    pub next: Rect,
    pub elapsed: Rect,
    /// The seek bar's clickable area, taller than the line in it.
    pub seek: Rect,
    pub length: Rect,
}

pub fn media_parts() -> MediaParts {
    let w = MEDIA_SIZE.0;
    let cover = Rect {
        x: PAD,
        y: HEADER + PAD,
        w: COVER,
        h: COVER,
    };
    let x = cover.x + cover.w + 12.0;
    let title = Rect {
        x,
        y: cover.y,
        w: w - PAD - x,
        h: ROW,
    };
    let artist = Rect {
        y: title.y + 20.0,
        ..title
    };
    let button = |x: f32, w: f32| Rect {
        x,
        y: cover.y + cover.h - ROW,
        w,
        h: ROW,
    };
    let toggle_w = title.w - 2.0 * (ROW + 8.0);
    let times = Rect {
        x: PAD,
        y: cover.y + cover.h + 2.0,
        w: 46.0,
        h: ROW,
    };
    MediaParts {
        cover,
        title,
        artist,
        prev: button(x, ROW),
        toggle: button(x + ROW + 8.0, toggle_w),
        next: button(w - PAD - ROW, ROW),
        elapsed: times,
        seek: Rect {
            x: PAD + 54.0,
            w: w - 2.0 * (PAD + 54.0),
            ..times
        },
        length: Rect {
            x: w - PAD - times.w,
            ..times
        },
    }
}

/// The playing track, its mosaic cover and its controls.
pub struct MediaCard {
    pub view: media::View,
    pub mosaic: Mosaic,
    /// What a cover-less track's squares light up in.
    tint: [f32; 3],
    /// A cover has been shown since the panel opened: the next one fades in
    /// through the blocks, the first just appears.
    covered: bool,
}

impl MediaCard {
    pub fn new(tint: [f32; 3], now: Instant) -> MediaCard {
        MediaCard {
            view: media::View::default(),
            mosaic: Mosaic::new(Cover::pattern("", tint), now),
            tint,
            covered: false,
        }
    }

    fn cover(&mut self, cover: Cover, now: Instant) {
        if self.covered {
            self.mosaic.set(cover, now);
        } else {
            self.mosaic.show(cover);
            self.covered = true;
        }
    }

    /// Takes an update; true if the card itself must be drawn again (not
    /// just the mosaic).
    pub fn update(&mut self, event: media::Event, now: Instant) -> bool {
        match event {
            media::Event::View(view) => {
                if view == self.view {
                    return false;
                }
                let bare = view.art_url.is_empty();
                let other = view.title != self.view.title || !self.view.art_url.is_empty();
                self.view = view;
                if bare && other {
                    let pattern = Cover::pattern(&self.view.title, self.tint);
                    self.cover(pattern, now);
                }
                true
            }
            // Loaded too late: the track has changed since.
            media::Event::Cover { url, .. } if url != self.view.art_url => false,
            media::Event::Cover { cover, .. } => {
                let cover = match cover {
                    Some(cover) => *cover,
                    None => Cover::pattern(&self.view.title, self.tint),
                };
                self.cover(cover, now);
                false
            }
        }
    }

    /// The pointer moved over the card.
    pub fn hover(&mut self, at: (f32, f32), now: Instant) {
        let c = media_parts().cover;
        if c.contains(at) {
            self.mosaic
                .hover(((at.0 - c.x) / c.w, (at.1 - c.y) / c.h), now);
        }
    }
}

impl Module for MediaCard {
    fn id(&self) -> &'static str {
        "media"
    }

    fn title(&self) -> &'static str {
        "MEDIA"
    }

    fn size(&self) -> (f32, f32) {
        MEDIA_SIZE
    }

    fn draw(&self, cx: &mut Cx, rect: Rect, _status: &StatusJson) {
        super::draw::media(cx, rect, &self.view);
    }

    fn click(&mut self, at: (f32, f32), _status: &StatusJson) -> Option<Action> {
        let p = media_parts();
        let v = &self.view;
        let command = if p.toggle.contains(at) {
            v.can_toggle.then_some(media::Command::Toggle)
        } else if p.prev.contains(at) {
            v.can_prev.then_some(media::Command::Previous)
        } else if p.next.contains(at) {
            v.can_next.then_some(media::Command::Next)
        } else if p.seek.contains(at) {
            let k = (at.0 - p.seek.x) / p.seek.w;
            v.length
                .filter(|_| v.can_seek)
                .map(|l| media::Command::Seek((l as f32 * k) as u64))
        } else {
            None
        };
        command.map(Action::Media)
    }

    fn media(&self) -> Option<&MediaCard> {
        Some(self)
    }

    fn media_mut(&mut self) -> Option<&mut MediaCard> {
        Some(self)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::SystemTime;

    pub(crate) fn status() -> StatusJson {
        StatusJson {
            replay: true,
            recording: false,
            recording_secs: None,
            replay_seconds: 30,
            mic: false,
            game_audio: true,
            panel: true,
            last_clip: None,
            error: None,
            output: Some("HDMI-A-1".into()),
            accents: crate::gamebar::proto::AccentsJson {
                rec: "#cf7670".into(),
                replay: "#8ca38a".into(),
            },
            gamma: crate::gamebar::proto::GammaJson {
                on: false,
                level: 1.4,
                output: None,
                busy: false,
            },
        }
    }

    fn centre(r: Rect) -> (f32, f32) {
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    pub(crate) fn track() -> media::View {
        media::View {
            player: true,
            playing: true,
            title: "Weight of the World".into(),
            artist: "Keiichi Okabe".into(),
            art_url: "a".into(),
            position: 72,
            length: Some(220),
            can_toggle: true,
            can_next: true,
            can_prev: true,
            can_seek: true,
        }
    }

    fn media_card(view: media::View) -> MediaCard {
        let now = Instant::now();
        let mut card = MediaCard::new([1.0; 3], now);
        assert!(card.update(media::Event::View(view), now));
        card
    }

    #[test]
    fn media_hits() {
        use media::Command::*;
        let p = media_parts();
        for r in [
            p.cover, p.title, p.artist, p.prev, p.toggle, p.next, p.seek, p.length,
        ] {
            assert!(inside(r, MEDIA_SIZE), "{r:?}");
        }
        let spots = [(p.prev, Previous), (p.toggle, Toggle), (p.next, Next)];
        let mut on = media_card(track());
        let mut off = media_card(media::View {
            can_toggle: false,
            can_next: false,
            can_prev: false,
            ..track()
        });
        for (r, command) in spots {
            assert_eq!(on.click(centre(r), &status()), Some(Action::Media(command)));
            assert_eq!(off.click(centre(r), &status()), None);
        }
        assert_eq!(on.click(centre(p.cover), &status()), None);
        let mut none = MediaCard::new([1.0; 3], Instant::now());
        assert_eq!(none.click(centre(p.toggle), &status()), None, "no player");
    }

    #[test]
    fn seek_maps_to_seconds() {
        let r = media_parts().seek;
        let mut card = media_card(track());
        let mut at = |x: f32| card.click((x, r.y + 5.0), &status());
        let seek = |s| Some(Action::Media(media::Command::Seek(s)));
        assert_eq!(at(r.x), seek(0));
        assert_eq!(at(r.x + r.w / 2.0), seek(110));
        assert_eq!(at(r.x + r.w - 0.01), seek(219));
    }

    #[test]
    fn no_length_no_seek() {
        let at = centre(media_parts().seek);
        for view in [
            media::View {
                length: None,
                ..track()
            },
            media::View {
                can_seek: false,
                ..track()
            },
        ] {
            assert_eq!(media_card(view).click(at, &status()), None);
        }
    }

    #[test]
    fn stale_cover_ignored() {
        let now = Instant::now();
        let mut card = media_card(track());
        let before = card.mosaic.texture();
        let cover = |url: &str| media::Event::Cover {
            url: url.into(),
            cover: Some(Box::new(Cover {
                grey: [7; media::cover::CELLS],
                colour: [[7; 3]; media::cover::CELLS],
            })),
        };
        card.update(cover("old"), now);
        assert_eq!(card.mosaic.texture(), before);
        card.update(cover("a"), now);
        assert_eq!(card.mosaic.texture()[0], 7, "the first just appears");
        // A track without a cover goes back to a pattern.
        let bare = media::View {
            art_url: String::new(),
            title: "Other".into(),
            ..track()
        };
        card.update(media::Event::View(bare), now);
        card.mosaic.tick(now + std::time::Duration::from_secs(1));
        assert_ne!(card.mosaic.texture()[0], 7);
    }

    fn board(size: (f32, f32), saved: &BTreeMap<String, CardPos>) -> Board {
        Board::new(
            "HDMI-A-1",
            size,
            saved,
            &[&CaptureCard, &ClipsCard::default()],
        )
    }

    fn inside(r: Rect, size: (f32, f32)) -> bool {
        r.x >= 0.0 && r.y >= 0.0 && r.x + r.w <= size.0 && r.y + r.h <= size.1
    }

    #[test]
    fn board_defaults_on_screen() {
        for size in [(1366.0, 768.0), (1920.0, 1080.0)] {
            let b = board(size, &BTreeMap::new());
            assert_eq!(b.cards.len(), 2);
            let (cap, clips) = (&b.cards[0], &b.cards[1]);
            assert_eq!((cap.id, clips.id), ("capture", "clips"));
            assert!(cap.shown && clips.shown);
            assert_eq!((cap.rect.x, cap.rect.y), (24.0, 64.0));
            assert_eq!(clips.rect.x + clips.rect.w, size.0 - MARGIN, "top-right");
            assert_eq!(clips.rect.y, TOP);
            assert!(inside(cap.rect, size) && inside(clips.rect, size));
            // The strip sits at the top centre, above the cards.
            assert_eq!(b.strip.len(), 2);
            let left = b.strip[0].x;
            let right = b.strip[1].x + b.strip[1].w;
            assert!(((left + right) / 2.0 - size.0 / 2.0).abs() < 0.5);
            assert!(b.strip[0].y + b.strip[0].h <= TOP);
        }
    }

    #[test]
    fn board_restores_saved() {
        let mut saved = BTreeMap::new();
        saved.insert(
            "HDMI-A-1/capture".into(),
            CardPos {
                x: 300.0,
                y: 200.0,
                shown: true,
            },
        );
        saved.insert(
            "HDMI-A-1/clips".into(),
            CardPos {
                x: 50.0,
                y: 400.0,
                shown: false,
            },
        );
        // Another output's spot doesn't apply here.
        saved.insert(
            "eDP-1/capture".into(),
            CardPos {
                x: 1.0,
                y: 1.0,
                shown: false,
            },
        );
        let b = board((1366.0, 768.0), &saved);
        assert_eq!((b.cards[0].rect.x, b.cards[0].rect.y), (300.0, 200.0));
        assert!(b.cards[0].shown);
        assert_eq!((b.cards[1].rect.x, b.cards[1].rect.y), (50.0, 400.0));
        assert!(!b.cards[1].shown);
        let back = b.positions("HDMI-A-1");
        assert_eq!(back.len(), 2);
        assert_eq!(back["HDMI-A-1/capture"], saved["HDMI-A-1/capture"]);
        assert_eq!(back["HDMI-A-1/clips"], saved["HDMI-A-1/clips"]);

        // A spot saved on a bigger output is pulled back on screen.
        let mut far = BTreeMap::new();
        far.insert(
            "HDMI-A-1/capture".into(),
            CardPos {
                x: 1800.0,
                y: 1000.0,
                shown: true,
            },
        );
        let b = board((1366.0, 768.0), &far);
        assert!(inside(b.cards[0].rect, (1366.0, 768.0)));
    }

    #[test]
    fn drag_clamps_inside() {
        let size = (1366.0, 768.0);
        let mut b = board(size, &BTreeMap::new());
        b.drag(0, (100.0, 50.0));
        assert_eq!((b.cards[0].rect.x, b.cards[0].rect.y), (124.0, 114.0));
        b.drag(0, (-5000.0, -5000.0));
        assert_eq!((b.cards[0].rect.x, b.cards[0].rect.y), (0.0, 0.0));
        b.drag(0, (5000.0, 5000.0));
        let r = b.cards[0].rect;
        assert_eq!((r.x + r.w, r.y + r.h), size);
    }

    #[test]
    fn hit_backdrop_outside_cards() {
        let b = board((1366.0, 768.0), &BTreeMap::new());
        assert_eq!(b.hit((5.0, 700.0)), Hit::Backdrop);
        assert_eq!(b.hit((683.0, 400.0)), Hit::Backdrop);
        assert_eq!(b.hit((30.0, 70.0)), Hit::Card(0, (6.0, 6.0)));
        assert_eq!(b.hit(centre(b.strip[1])), Hit::Strip(1));
    }

    #[test]
    fn strip_click_toggles_card() {
        let mut b = board((1366.0, 768.0), &BTreeMap::new());
        let at = centre(b.strip[0]);
        assert_eq!(b.hit(at), Hit::Strip(0));
        let inside_card = (30.0, 70.0);
        b.toggle(0);
        assert!(!b.cards[0].shown);
        assert_eq!(
            b.hit(inside_card),
            Hit::Backdrop,
            "a hidden card takes no clicks"
        );
        assert!(!b.positions("HDMI-A-1")["HDMI-A-1/capture"].shown);
        b.toggle(0);
        assert!(b.cards[0].shown);
    }

    #[test]
    fn top_card_wins_the_hit() {
        let mut b = board((1366.0, 768.0), &BTreeMap::new());
        // Drag the clips card over the capture card.
        let d = (b.cards[0].rect.x - b.cards[1].rect.x, 0.0);
        b.drag(1, d);
        assert!(matches!(b.hit((30.0, 70.0)), Hit::Card(1, _)));
    }

    fn click(at: Rect, status: &StatusJson) -> Option<Action> {
        CaptureCard.click(centre(at), status)
    }

    #[test]
    fn capture_click_save() {
        let p = capture_parts();
        assert_eq!(
            click(p.save, &status()),
            Some(Action::Engine(Request::Save { seconds: None }))
        );
        let off = StatusJson {
            replay: false,
            ..status()
        };
        assert_eq!(click(p.save, &off), None, "nothing to save");
    }

    #[test]
    fn capture_click_rec() {
        let p = capture_parts();
        assert_eq!(
            click(p.rec, &status()),
            Some(Action::Engine(Request::Record))
        );
        let rec = StatusJson {
            recording: true,
            recording_secs: Some(5),
            ..status()
        };
        assert_eq!(
            click(p.rec, &rec),
            Some(Action::Engine(Request::Record)),
            "the same button stops"
        );
    }

    #[test]
    fn capture_click_toggles() {
        let p = capture_parts();
        let set = |s: &str| {
            Some(Action::Engine(Request::Set {
                pairs: vec![s.into()],
            }))
        };
        assert_eq!(click(p.mic_row, &status()), set("mic=true"));
        assert_eq!(click(p.mic_toggle, &status()), set("mic=true"));
        assert_eq!(click(p.audio_row, &status()), set("game_audio=false"));
        assert_eq!(
            click(p.replay_toggle, &status()),
            Some(Action::Engine(Request::Replay { on: None }))
        );
        assert_eq!(click(p.output_row, &status()), None);
        assert_eq!(CaptureCard.click((1.0, 1.0), &status()), None, "header");
    }

    #[test]
    fn capture_length_cycles() {
        let p = capture_parts();
        assert_eq!(
            click(p.chip, &status()),
            Some(Action::Engine(Request::Set {
                pairs: vec!["replay_seconds=60".into()],
            }))
        );
        assert_eq!(next_length(10), 30);
        assert_eq!(next_length(300), 10, "wraps");
        assert_eq!(next_length(45), 30, "unknown: the default");
    }

    #[test]
    fn locked_while_recording() {
        let p = capture_parts();
        let rec = StatusJson {
            recording: true,
            recording_secs: Some(5),
            ..status()
        };
        for r in [p.replay_toggle, p.chip, p.mic_row, p.audio_row, p.save] {
            assert_eq!(click(r, &rec), None, "{r:?}");
        }
    }

    #[test]
    fn capture_parts_fit_the_card() {
        let p = capture_parts();
        let card = Rect {
            x: 0.0,
            y: HEADER,
            w: CAPTURE_SIZE.0,
            h: CAPTURE_SIZE.1 - HEADER - GRID,
        };
        for r in [
            p.replay_row,
            p.save,
            p.rec,
            p.mic_row,
            p.audio_row,
            p.hint_row,
            p.output_row,
            p.status_row,
        ] {
            assert!(
                r.x >= 0.0 && r.y >= card.y && r.x + r.w <= card.w && r.y + r.h <= card.y + card.h,
                "{r:?}"
            );
        }
        assert!(p.save.x + p.save.w < p.rec.x, "side by side");
        assert!(
            p.audio_row.y + p.audio_row.h <= p.hint_row.y
                && p.hint_row.y + p.hint_row.h <= p.output_row.y,
            "the hint sits between the audio toggles and the output"
        );
        assert!(!p.replay_toggle.contains(centre(p.chip)));
    }

    #[test]
    fn clips_click_opens_folder() {
        let clip = |game: &str| Clip {
            game: game.into(),
            path: PathBuf::from(format!("/v/{game}/2026-12-18_21-04-33.mp4")),
            modified: SystemTime::UNIX_EPOCH,
        };
        let mut card = ClipsCard::new(vec![clip("L4D2"), clip("Hades")]);
        assert_eq!(
            card.click(centre(ClipsCard::row(1)), &status()),
            Some(Action::OpenPath(PathBuf::from("/v/Hades")))
        );
        assert_eq!(card.click(centre(ClipsCard::row(3)), &status()), None);
        assert_eq!(card.click((2.0, 2.0), &status()), None, "header");
        assert!(ClipsCard::row(4).y + CLIP_ROW <= CLIPS_SIZE.1 - GRID);
    }

    #[test]
    fn clips_open_reads_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("G")).unwrap();
        for i in 0..7 {
            std::fs::write(dir.path().join(format!("G/{i}.mp4")), b"").unwrap();
        }
        assert_eq!(ClipsCard::open(dir.path()).clips.len(), 5);
    }

    fn centre_of(r: Rect) -> (f32, f32) {
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    fn gamma(tenths: u8) -> StatusJson {
        let mut st = status();
        st.gamma.level = f64::from(tenths) / 10.0;
        st
    }

    #[test]
    fn display_click_toggle() {
        let p = display_parts();
        assert_eq!(
            DisplayCard.click(centre_of(p.gamma_toggle), &status()),
            Some(Action::Engine(Request::Gamma {
                action: GammaAction::Toggle
            }))
        );
        assert_eq!(
            DisplayCard.click(centre_of(p.gamma_row), &status()),
            Some(Action::Engine(Request::Gamma {
                action: GammaAction::Toggle
            }))
        );
    }

    #[test]
    fn display_level_steps() {
        let p = display_parts();
        let level = |t: u8| {
            Some(Action::Engine(Request::Gamma {
                action: GammaAction::Level(t),
            }))
        };
        assert_eq!(DisplayCard.click(centre_of(p.down), &gamma(14)), level(13));
        assert_eq!(DisplayCard.click(centre_of(p.up), &gamma(14)), level(15));
        assert_eq!(DisplayCard.click(centre_of(p.up), &gamma(20)), None);
        assert_eq!(DisplayCard.click(centre_of(p.down), &gamma(10)), None);
        // The number itself and the output row do nothing.
        assert_eq!(DisplayCard.click(centre_of(p.level), &gamma(14)), None);
        assert_eq!(DisplayCard.click(centre_of(p.output_row), &gamma(14)), None);
    }

    #[test]
    fn display_parts_fit_the_card() {
        let p = display_parts();
        let card = Rect {
            x: 0.0,
            y: 0.0,
            w: DISPLAY_SIZE.0,
            h: DISPLAY_SIZE.1,
        };
        for r in [
            p.gamma_row,
            p.gamma_toggle,
            p.level_row,
            p.down,
            p.level,
            p.up,
            p.output_row,
            p.status_row,
        ] {
            assert!(
                r.x >= 0.0 && r.y >= HEADER && r.x + r.w <= card.w && r.y + r.h <= card.h - GRID,
                "{r:?}"
            );
        }
        assert!(p.down.x + p.down.w <= p.level.x && p.level.x + p.level.w <= p.up.x);
    }

    #[test]
    fn display_card_in_board_defaults() {
        let clips = ClipsCard::new(Vec::new());
        let modules: [&dyn Module; 3] = [&CaptureCard, &clips, &DisplayCard];
        let board = Board::new("HDMI-A-1", (1366.0, 768.0), &BTreeMap::new(), &modules);
        assert_eq!(board.strip.len(), 3);
        let (cap, display) = (board.cards[0].rect, board.cards[2].rect);
        // Left column, under CAPTURE, fully on screen, no overlap.
        assert_eq!(display.x, cap.x);
        assert!(display.y >= cap.y + cap.h);
        assert!(display.y + display.h <= 768.0);
        assert!(board.cards[2].shown);
    }
}
