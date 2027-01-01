//! Painting the panel with tiny-skia: flat dark cards, 1 px borders,
//! small uppercase labels, square corners, accents only for state.

use ab_glyph::FontRef;
use chrono::{DateTime, Local};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};

use super::layout::{
    Board, CLIP_ROW, CLIPS_SIZE, GRID, HEADER, Module, PAD, Rect, capture_parts, display_parts,
    media_parts,
};
use crate::editor::text;
use crate::gamebar::clips::Clip;
use crate::gamebar::media;
use crate::gamebar::proto::StatusJson;
use crate::theme::{Accents, Palette};

/// Label size in logical px.
pub const LABEL: f32 = 12.0;
/// Extra space between letters.
const TRACK: f32 = 1.2;
const CARD_ALPHA: f32 = 0.92;
const LINE_ALPHA: f32 = 0.16;
const DIM: f32 = 0.55;
/// Disabled controls.
const OFF: f32 = 0.28;
/// The bottom grid's cell size.
const CELL: f32 = 4.0;

/// What a module draws with.
pub struct Cx<'a> {
    pub pixmap: &'a mut Pixmap,
    pub scale: f32,
    pub palette: Palette,
    pub accents: Accents,
    pub font: &'a FontRef<'static>,
}

fn paint(c: [f32; 3], a: f32, anti_alias: bool) -> Paint<'static> {
    let mut p = Paint::default();
    let [r, g, b] = c.map(|v| v.clamp(0.0, 1.0));
    p.set_color(Color::from_rgba(r, g, b, a.clamp(0.0, 1.0)).expect("clamped"));
    p.anti_alias = anti_alias;
    p
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Align {
    Left,
    Centre,
    Right,
}

impl Cx<'_> {
    /// A flat rectangle on whole device pixels.
    pub fn fill(&mut self, r: Rect, c: [f32; 3], a: f32) {
        let k = self.scale;
        let (x0, y0) = ((r.x * k).round(), (r.y * k).round());
        let (x1, y1) = (((r.x + r.w) * k).round(), ((r.y + r.h) * k).round());
        if let Some(rect) = tiny_skia::Rect::from_ltrb(x0, y0, x1, y1) {
            self.pixmap
                .fill_rect(rect, &paint(c, a, false), Transform::identity(), None);
        }
    }

    /// One device pixel per logical one, at least one.
    fn line(&self) -> f32 {
        self.scale.round().max(1.0) / self.scale
    }

    /// A 1 px frame just inside `r`.
    pub fn border(&mut self, r: Rect, c: [f32; 3], a: f32) {
        let t = self.line();
        let edges = [
            Rect { h: t, ..r },
            Rect {
                y: r.y + r.h - t,
                h: t,
                ..r
            },
            Rect {
                y: r.y + t,
                w: t,
                h: r.h - 2.0 * t,
                ..r
            },
            Rect {
                x: r.x + r.w - t,
                y: r.y + t,
                w: t,
                h: r.h - 2.0 * t,
            },
        ];
        for e in edges {
            self.fill(e, c, a);
        }
    }

    pub fn hline(&mut self, x: f32, y: f32, w: f32, c: [f32; 3], a: f32) {
        let h = self.line();
        self.fill(Rect { x, y, w, h }, c, a);
    }

    pub fn dot(&mut self, centre: (f32, f32), radius: f32, c: [f32; 3], a: f32) {
        let k = self.scale;
        if let Some(path) = PathBuilder::from_circle(centre.0 * k, centre.1 * k, radius * k) {
            self.pixmap.fill_path(
                &path,
                &paint(c, a, true),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    /// A solid triangle in the middle of `r`, pointing left or right.
    fn arrow(&mut self, r: Rect, right: bool, c: [f32; 3], a: f32) {
        let k = self.scale;
        let (x, y) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
        let d = if right { 4.0 } else { -4.0 };
        let mut path = PathBuilder::new();
        path.move_to((x + d) * k, y * k);
        path.line_to((x - d) * k, (y - 5.0) * k);
        path.line_to((x - d) * k, (y + 5.0) * k);
        path.close();
        if let Some(path) = path.finish() {
            self.pixmap.fill_path(
                &path,
                &paint(c, a, true),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    /// `s`'s width in logical px at `size`, letter-spaced.
    pub fn measure(&self, s: &str, size: f32) -> f32 {
        let n = s.chars().count();
        let glyphs: f32 = s
            .chars()
            .map(|c| text::layout_with(self.font, c.encode_utf8(&mut [0; 4]), size).width)
            .sum();
        glyphs + TRACK * n.saturating_sub(1) as f32
    }

    /// `s`, cut with `...` until it fits `max` logical px.
    pub fn fit(&self, s: &str, size: f32, max: f32) -> String {
        if self.measure(s, size) <= max {
            return s.to_string();
        }
        let mut chars: Vec<char> = s.chars().collect();
        while !chars.is_empty() {
            chars.pop();
            let cut = format!("{}...", chars.iter().collect::<String>().trim_end());
            if self.measure(&cut, size) <= max {
                return cut;
            }
        }
        String::new()
    }

    /// `s` centred vertically in `r`, `inset` logical px from the aligned
    /// edge.
    pub fn text(&mut self, s: &str, r: Rect, align: Align, inset: f32, c: [f32; 3], a: f32) {
        let w = self.measure(s, LABEL);
        let x = match align {
            Align::Left => r.x + inset,
            Align::Centre => r.x + (r.w - w) / 2.0,
            Align::Right => r.x + r.w - inset - w,
        };
        let k = self.scale;
        let size = LABEL * k;
        let top = ((r.y + (r.h - text::line_height(LABEL)) / 2.0 + 0.5) * k).round();
        let mut pen = (x * k).round();
        let fill = paint(c, a, true);
        for ch in s.chars() {
            let one = ch.encode_utf8(&mut [0; 4]).to_string();
            if let Some(path) = text::path_with(self.font, &one, size, (pen, top)) {
                self.pixmap
                    .fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
            }
            pen += text::layout_with(self.font, &one, size).width + TRACK * k;
        }
    }

    /// A square switch: a block on the right when on.
    pub fn toggle(&mut self, r: Rect, on: bool, c: [f32; 3], enabled: bool) {
        let en = if enabled { 1.0 } else { OFF };
        let text = self.accents.text;
        self.border(r, text, 0.5 * en);
        let half = (r.w - 4.0) / 2.0;
        let block = Rect {
            x: if on { r.x + 2.0 + half } else { r.x + 2.0 },
            y: r.y + 2.0,
            w: half,
            h: r.h - 4.0,
        };
        if on {
            self.fill(block, c, en);
        } else {
            self.fill(block, text, 0.35 * en);
        }
    }

    /// The faint cell grid along a card's bottom edge.
    fn grid(&mut self, r: Rect) {
        let c = self.accents.text;
        let mut y = r.y;
        while y < r.y + r.h {
            self.hline(r.x, y, r.w, c, 0.08);
            y += CELL;
        }
        let t = self.line();
        let mut x = r.x;
        while x < r.x + r.w {
            self.fill(
                Rect {
                    x,
                    y: r.y,
                    w: t,
                    h: r.h,
                },
                c,
                0.08,
            );
            x += CELL;
        }
    }

    /// Card background, border, `NN // TITLE` header and the bottom grid.
    fn frame(&mut self, r: Rect, n: usize, title: &str) {
        let text = self.accents.text;
        self.fill(r, self.palette.base, CARD_ALPHA);
        self.border(r, text, LINE_ALPHA);
        let header = Rect { h: HEADER, ..r };
        self.fill(
            Rect {
                x: r.x + PAD,
                y: r.y + HEADER / 2.0 - 2.0,
                w: 4.0,
                h: 4.0,
            },
            text,
            DIM,
        );
        let label = format!("{n:02} // {title}");
        self.text(&label, header, Align::Left, PAD + 10.0, text, DIM);
        self.hline(r.x, r.y + HEADER, r.w, text, LINE_ALPHA);
        self.grid(Rect {
            x: r.x + 1.0,
            y: r.y + r.h - GRID - 1.0,
            w: r.w - 2.0,
            h: GRID,
        });
    }
}

/// The whole output: transparent but for the strip and the shown cards.
pub fn panel(
    board: &Board,
    modules: &[&dyn Module],
    status: &StatusJson,
    size: (u32, u32),
    scale: f32,
    palette: Palette,
    accents: Accents,
) -> Pixmap {
    let mut pixmap = Pixmap::new(size.0.max(1), size.1.max(1)).expect("the output has a size");
    let mut cx = Cx {
        pixmap: &mut pixmap,
        scale,
        palette,
        accents,
        font: crate::theme::font(),
    };
    strip(&mut cx, board);
    for (i, card) in board.cards.iter().enumerate() {
        let Some(module) = modules.get(i).filter(|_| card.shown) else {
            continue;
        };
        cx.frame(card.rect, i + 1, module.title());
        module.draw(&mut cx, card.rect, status);
    }
    pixmap
}

/// The module names at the top centre; shown cards are lit.
fn strip(cx: &mut Cx, board: &Board) {
    let text = cx.accents.text;
    for (r, card) in board.strip.iter().zip(&board.cards) {
        cx.fill(*r, cx.palette.base, CARD_ALPHA);
        if card.shown {
            cx.fill(*r, cx.palette.highlight, 0.12);
        }
        let a = if card.shown { 1.0 } else { 0.4 };
        cx.text(&card.id.to_uppercase(), *r, Align::Centre, 0.0, text, a);
    }
    if let (Some(first), Some(last)) = (board.strip.first(), board.strip.last()) {
        let all = Rect {
            w: last.x + last.w - first.x,
            ..*first
        };
        cx.border(all, text, LINE_ALPHA);
        for r in &board.strip[1..] {
            cx.fill(Rect { w: cx.line(), ..*r }, text, LINE_ALPHA);
        }
    }
}

/// `mm:ss`, or `h:mm:ss` from an hour on.
pub fn elapsed(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Under the length and audio toggles while replay runs.
pub const RESTART_HINT: &str = "CHANGES RESTART REPLAY";

/// The CAPTURE card's body.
pub fn capture(cx: &mut Cx, rect: Rect, status: &StatusJson) {
    let p = capture_parts();
    let at = |r: Rect| Rect {
        x: rect.x + r.x,
        y: rect.y + r.y,
        ..r
    };
    let Accents { rec, replay, text } = cx.accents;
    let locked = status.recording;
    let en = if locked { OFF } else { 1.0 };

    // REPLAY [30s] [toggle]
    let row = at(p.replay_row);
    let dot = Rect {
        x: row.x + PAD,
        y: row.y + row.h / 2.0 - 3.0,
        w: 6.0,
        h: 6.0,
    };
    if status.replay {
        cx.fill(dot, replay, en);
    } else {
        cx.fill(dot, text, OFF);
    }
    cx.text("REPLAY", row, Align::Left, PAD + 12.0, text, en);
    let chip = at(p.chip);
    cx.border(chip, text, 0.3 * en);
    let length = format!("{}s", status.replay_seconds);
    cx.text(&length, chip, Align::Centre, 0.0, text, en);
    cx.toggle(at(p.replay_toggle), status.replay, replay, !locked);

    // SAVE LAST 30s | REC / STOP 02:14
    let save = at(p.save);
    let label = format!("SAVE LAST {}s", status.replay_seconds);
    if status.replay && !locked {
        cx.border(save, replay, 0.45);
        cx.text(&label, save, Align::Centre, 0.0, replay, 1.0);
    } else {
        cx.border(save, text, LINE_ALPHA);
        cx.text(&label, save, Align::Centre, 0.0, text, OFF);
    }
    let button = at(p.rec);
    let label = if locked {
        format!("STOP {}", elapsed(status.recording_secs.unwrap_or(0)))
    } else {
        "REC".to_string()
    };
    // The mark sits left of the centred label.
    let w = cx.measure(&label, LABEL) + 12.0;
    let left = button.x + (button.w - w) / 2.0;
    let mid = button.y + button.h / 2.0;
    let label_r = Rect {
        x: left + 12.0,
        w: button.w,
        ..button
    };
    if locked {
        cx.fill(button, rec, 0.18);
        cx.border(button, rec, 0.7);
        let mark = Rect {
            x: left,
            y: mid - 3.5,
            w: 7.0,
            h: 7.0,
        };
        cx.fill(mark, rec, 1.0);
    } else {
        cx.border(button, rec, 0.45);
        cx.dot((left + 3.5, mid), 3.5, rec, 1.0);
    }
    cx.text(&label, label_r, Align::Left, 0.0, rec, 1.0);

    // MIC, GAME AUDIO
    for (row, toggle, label, on) in [
        (p.mic_row, p.mic_toggle, "MIC", status.mic),
        (p.audio_row, p.audio_toggle, "GAME AUDIO", status.game_audio),
    ] {
        cx.text(label, at(row), Align::Left, PAD, text, en);
        cx.toggle(at(toggle), on, text, !locked);
    }

    // Spec 3.2: changing these while replay runs restarts it and the
    // buffer is lost; say so while that is true.
    if status.replay && !locked {
        cx.text(RESTART_HINT, at(p.hint_row), Align::Left, PAD, text, OFF);
    }

    // OUTPUT and the status line.
    let out = at(p.output_row);
    cx.hline(out.x + PAD, out.y, out.w - 2.0 * PAD, text, 0.08);
    cx.text("OUTPUT", out, Align::Left, PAD, text, DIM);
    let name = status.output.as_deref().unwrap_or("AUTO");
    let name = cx.fit(name, LABEL, out.w / 2.0);
    cx.text(&name, out, Align::Right, PAD, text, 1.0);
    let line = at(p.status_row);
    let max = line.w - 2.0 * PAD;
    match &status.error {
        Some(e) => {
            let msg = cx.fit(&format!("ERROR // {e}"), LABEL, max);
            cx.text(&msg, line, Align::Left, PAD, rec, 1.0);
        }
        None => {
            let state = if status.recording {
                "RECORDING"
            } else if status.replay {
                "REPLAY ARMED"
            } else {
                "IDLE"
            };
            let msg = format!("STATUS // {state}");
            cx.text(&msg, line, Align::Left, PAD, text, DIM);
        }
    }
}

/// The DISPLAY card: gamma toggle, level, output, busy line.
pub fn display(cx: &mut Cx, rect: Rect, status: &StatusJson) {
    let p = display_parts();
    let at = |r: Rect| Rect {
        x: rect.x + r.x,
        y: rect.y + r.y,
        ..r
    };
    let Accents { rec, replay, text } = cx.accents;
    let g = &status.gamma;

    // ■ GAMMA [toggle]
    let row = at(p.gamma_row);
    let mark = Rect {
        x: row.x + PAD,
        y: row.y + row.h / 2.0 - 3.0,
        w: 6.0,
        h: 6.0,
    };
    if g.on {
        cx.fill(mark, replay, 1.0);
    } else {
        cx.fill(mark, text, OFF);
    }
    cx.text("GAMMA", row, Align::Left, PAD + 12.0, text, 1.0);
    cx.toggle(at(p.gamma_toggle), g.on, replay, true);

    // LEVEL ◂ 1.4 ▸
    let tenths = (g.level * 10.0).round() as u8;
    cx.text("LEVEL", at(p.level_row), Align::Left, PAD, text, 1.0);
    let down = tenths > crate::gamebar::gamma::MIN_TENTHS;
    let up = tenths < crate::gamebar::gamma::MAX_TENTHS;
    for (r, label, enabled) in [(p.down, "-", down), (p.up, "+", up)] {
        let r = at(r);
        let a = if enabled { 1.0 } else { OFF };
        cx.border(r, text, 0.3 * a);
        cx.text(label, r, Align::Centre, 0.0, text, a);
    }
    let level = at(p.level);
    cx.border(level, text, 0.3);
    let shown = crate::gamebar::gamma::format_level(tenths);
    cx.text(
        &shown,
        level,
        Align::Centre,
        0.0,
        if g.on { replay } else { text },
        1.0,
    );

    // OUTPUT and the status line.
    let out = at(p.output_row);
    cx.hline(out.x + PAD, out.y, out.w - 2.0 * PAD, text, 0.08);
    cx.text("OUTPUT", out, Align::Left, PAD, text, DIM);
    let name = g.output.as_deref().unwrap_or("—");
    let name = cx.fit(name, LABEL, out.w / 2.0);
    cx.text(&name, out, Align::Right, PAD, text, 1.0);
    let line = at(p.status_row);
    if g.busy {
        let msg = cx.fit(GAMMA_BUSY, LABEL, line.w - 2.0 * PAD);
        cx.text(&msg, line, Align::Left, PAD, rec, 1.0);
    } else {
        let state = if g.on { "BOOSTED" } else { "NORMAL" };
        cx.text(
            &format!("STATUS // {state}"),
            line,
            Align::Left,
            PAD,
            text,
            DIM,
        );
    }
}

/// Shown when another client (night light) holds the gamma.
pub const GAMMA_BUSY: &str = "GAMMA BUSY — NIGHT LIGHT ON?";

/// The MEDIA card's body; the shader puts the mosaic over the cover spot.
pub fn media(cx: &mut Cx, rect: Rect, v: &media::View) {
    let p = media_parts();
    let at = |r: Rect| Rect {
        x: rect.x + r.x,
        y: rect.y + r.y,
        ..r
    };
    let Accents { replay, text, .. } = cx.accents;
    // Shows through between the squares.
    cx.fill(at(p.cover), [0.0; 3], 0.45);

    let title = match (v.player, v.title.as_str()) {
        (false, _) => "NO SIGNAL",
        (true, "") => "UNKNOWN TRACK",
        (true, title) => title,
    };
    let a = if v.player { 1.0 } else { DIM };
    let title = cx.fit(title, LABEL, p.title.w);
    cx.text(&title, at(p.title), Align::Left, 0.0, text, a);
    let artist = cx.fit(&v.artist, LABEL, p.artist.w);
    cx.text(&artist, at(p.artist), Align::Left, 0.0, text, DIM);

    for (r, enabled, right) in [(p.prev, v.can_prev, false), (p.next, v.can_next, true)] {
        let a = if enabled { 1.0 } else { OFF };
        cx.border(at(r), text, 0.3 * a);
        cx.arrow(at(r), right, text, a);
    }
    let a = if v.can_toggle { 1.0 } else { OFF };
    let toggle = at(p.toggle);
    cx.border(toggle, if v.playing { replay } else { text }, 0.5 * a);
    let label = if v.playing { "PAUSE" } else { "PLAY" };
    let colour = if v.playing { replay } else { text };
    cx.text(label, toggle, Align::Centre, 0.0, colour, a);

    const NO_TIME: &str = "--:--";
    let time = |secs: Option<u64>| secs.map_or(NO_TIME.to_string(), elapsed);
    let now = time(v.player.then_some(v.position));
    cx.text(&now, at(p.elapsed), Align::Left, 0.0, text, DIM);
    cx.text(&time(v.length), at(p.length), Align::Right, 0.0, text, DIM);
    let bar = at(p.seek);
    let line = Rect {
        y: bar.y + bar.h / 2.0 - 1.0,
        h: 2.0,
        ..bar
    };
    cx.fill(line, text, 0.16);
    if let Some(length) = v.length {
        let w = (bar.w * (v.position as f32 / length as f32).min(1.0)).round();
        cx.fill(Rect { w, ..line }, text, 0.8);
        let head = Rect {
            x: line.x + w - 1.0,
            y: line.y - 3.0,
            w: 2.0,
            h: 8.0,
        };
        cx.fill(head, text, 1.0);
    }
}

/// The RECENT CLIPS card's body: `Game  HH:MM` rows.
pub fn clips(cx: &mut Cx, rect: Rect, clips: &[Clip]) {
    let text = cx.accents.text;
    let row = |i: usize| Rect {
        x: rect.x,
        y: rect.y + HEADER + PAD / 2.0 + i as f32 * CLIP_ROW,
        w: rect.w,
        h: CLIP_ROW,
    };
    if clips.is_empty() {
        cx.text("NO CLIPS YET", row(0), Align::Left, PAD, text, DIM);
        return;
    }
    let time_w = cx.measure("00:00", LABEL);
    for (i, clip) in clips.iter().enumerate() {
        let r = row(i);
        if i > 0 {
            cx.hline(r.x + PAD, r.y, r.w - 2.0 * PAD, text, 0.06);
        }
        let name = cx.fit(&clip.game, LABEL, CLIPS_SIZE.0 - 3.0 * PAD - time_w);
        cx.text(&name, r, Align::Left, PAD, text, 1.0);
        let time = DateTime::<Local>::from(clip.modified)
            .format("%H:%M")
            .to_string();
        cx.text(&time, r, Align::Right, PAD, text, DIM);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::gamebar::panel::layout::tests::status;
    use crate::gamebar::panel::layout::{
        CaptureCard, ClipsCard, DisplayCard, MediaCard, tests::track,
    };

    fn render(status: &StatusJson, size: (u32, u32), scale: f32) -> (Board, Pixmap) {
        let clips = ClipsCard::new(Vec::new());
        let modules: [&dyn Module; 2] = [&CaptureCard, &clips];
        let logical = (size.0 as f32 / scale, size.1 as f32 / scale);
        let board = Board::new("HDMI-A-1", logical, &BTreeMap::new(), &modules);
        let p = panel(
            &board,
            &modules,
            status,
            size,
            scale,
            Palette::DEFAULT,
            Accents::DEFAULT,
        );
        (board, p)
    }

    fn alpha(p: &Pixmap, x: f32, y: f32) -> u8 {
        p.pixel(x as u32, y as u32).unwrap().alpha()
    }

    #[test]
    fn draw_smoke() {
        let (board, p) = render(&status(), (1366, 768), 1.0);
        assert_eq!((p.width(), p.height()), (1366, 768));
        let cap = board.cards[0].rect;
        assert!(alpha(&p, cap.x + cap.w / 2.0, cap.y + cap.h / 2.0) > 200);
        assert_eq!(alpha(&p, 5.0, 700.0), 0);
        let strip = board.strip[0];
        assert!(alpha(&p, strip.x + 2.0, strip.y + 2.0) > 200);
    }

    #[test]
    fn draw_scales_and_hides() {
        let (board, p) = render(&status(), (2732, 1536), 2.0);
        assert_eq!((p.width(), p.height()), (2732, 1536));
        let cap = board.cards[0].rect;
        assert!(alpha(&p, (cap.x + cap.w / 2.0) * 2.0, (cap.y + cap.h / 2.0) * 2.0) > 200);

        let clips = ClipsCard::new(Vec::new());
        let modules: [&dyn Module; 2] = [&CaptureCard, &clips];
        let mut board = Board::new("X", (1366.0, 768.0), &BTreeMap::new(), &modules);
        board.toggle(0);
        let p = panel(
            &board,
            &modules,
            &status(),
            (1366, 768),
            1.0,
            Palette::DEFAULT,
            Accents::DEFAULT,
        );
        assert_eq!(alpha(&p, cap.x + cap.w / 2.0, cap.y + cap.h / 2.0), 0);
    }

    /// Pixels close to `c` inside `r`.
    fn count(p: &Pixmap, r: Rect, c: [f32; 3]) -> usize {
        let mut n = 0;
        for y in r.y as u32..(r.y + r.h) as u32 {
            for x in r.x as u32..(r.x + r.w) as u32 {
                let px = p.pixel(x, y).unwrap().demultiply();
                let got = [px.red(), px.green(), px.blue()].map(|v| v as f32 / 255.0);
                if px.alpha() > 200 && (0..3).all(|i| (got[i] - c[i]).abs() < 0.06) {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn rec_red_only_while_recording() {
        let (board, idle) = render(&status(), (1366, 768), 1.0);
        let cap = board.cards[0].rect;
        let rec = StatusJson {
            recording: true,
            recording_secs: Some(134),
            ..status()
        };
        let (_, busy) = render(&rec, (1366, 768), 1.0);
        let red = Accents::DEFAULT.rec;
        let p = crate::gamebar::panel::layout::capture_parts();
        let button = Rect {
            x: cap.x + p.rec.x,
            y: cap.y + p.rec.y,
            ..p.rec
        };
        assert!(count(&busy, button, red) > count(&idle, button, red));
        // The replay dot is green while the replay runs.
        let row = Rect {
            x: cap.x + p.replay_row.x,
            y: cap.y + p.replay_row.y,
            ..p.replay_row
        };
        assert!(count(&idle, row, Accents::DEFAULT.replay) > 10);
    }

    /// Pixels that differ between `a` and `b` inside `r`.
    fn diff(a: &Pixmap, b: &Pixmap, r: Rect) -> usize {
        let mut n = 0;
        for y in r.y as u32..(r.y + r.h) as u32 {
            for x in r.x as u32..(r.x + r.w) as u32 {
                if a.pixel(x, y) != b.pixel(x, y) {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn restart_hint_only_while_replay_runs() {
        let (board, on) = render(&status(), (1366, 768), 1.0);
        let off = StatusJson {
            replay: false,
            ..status()
        };
        let (_, off) = render(&off, (1366, 768), 1.0);
        let rec = StatusJson {
            recording: true,
            recording_secs: Some(3),
            ..status()
        };
        let (_, rec) = render(&rec, (1366, 768), 1.0);
        let cap = board.cards[0].rect;
        let p = crate::gamebar::panel::layout::capture_parts();
        let hint = Rect {
            x: cap.x + p.hint_row.x,
            y: cap.y + p.hint_row.y,
            ..p.hint_row
        };
        assert!(diff(&on, &off, hint) > 20, "drawn while replay runs");
        // Locked while recording: nothing to restart, no hint.
        assert_eq!(diff(&off, &rec, hint), 0);
    }

    #[test]
    fn elapsed_format() {
        assert_eq!(elapsed(0), "00:00");
        assert_eq!(elapsed(134), "02:14");
        assert_eq!(elapsed(3600 + 75), "1:01:15");
    }

    /// Writes a preview PNG for eyeballing: `cargo nextest run --run-ignored
    /// only panel_preview` with `VALW_PANEL_PREVIEW=/path.png`.
    #[test]
    #[ignore]
    fn panel_preview() {
        let Some(out) = std::env::var_os("VALW_PANEL_PREVIEW") else {
            return;
        };
        let now = SystemTime::now();
        let clip = |game: &str, ago: u64| Clip {
            game: game.into(),
            path: format!("/v/{game}/x.mp4").into(),
            modified: now - std::time::Duration::from_secs(ago),
        };
        let clips = ClipsCard::new(vec![
            clip("Left 4 Dead 2", 60),
            clip("Left 4 Dead 2", 900),
            clip("Hades II", 7200),
            clip("A very long game title that will not fit the row", 9000),
        ]);
        let t = std::time::Instant::now();
        let mut media = MediaCard::new([0.9, 0.85, 0.7], t);
        media.update(media::Event::View(track()), t);
        let modules: [&dyn Module; 4] = [&CaptureCard, &clips, &DisplayCard, &media];
        let board = Board::new("HDMI-A-1", (1366.0, 768.0), &BTreeMap::new(), &modules);
        let palette = crate::theme::current();
        let accents = crate::theme::accents();
        let p = panel(
            &board,
            &modules,
            &status(),
            (1366, 768),
            1.0,
            palette,
            accents,
        );
        // A stand-in for the game and the shader's dim.
        let mut bg = Pixmap::new(1366, 768).unwrap();
        bg.fill(tiny_skia::Color::from_rgba8(38, 44, 32, 255));
        bg.draw_pixmap(
            0,
            0,
            p.as_ref(),
            &tiny_skia::PixmapPaint::default(),
            tiny_skia::Transform::identity(),
            None,
        );
        bg.save_png(out).unwrap();
    }

    use std::time::SystemTime;

    #[test]
    fn media_card_draws() {
        let now = std::time::Instant::now();
        let draw = |view: Option<media::View>| {
            let mut card = MediaCard::new([1.0; 3], now);
            if let Some(view) = view {
                card.update(media::Event::View(view), now);
            }
            let modules: [&dyn Module; 1] = [&card];
            let board = Board::new("HDMI-A-1", (1366.0, 768.0), &BTreeMap::new(), &modules);
            let p = panel(
                &board,
                &modules,
                &status(),
                (1366, 768),
                1.0,
                Palette::DEFAULT,
                Accents::DEFAULT,
            );
            (board.cards[0].rect, p)
        };
        let (card, none) = draw(None);
        let (_, playing) = draw(Some(track()));
        let parts = media_parts();
        let at = |r: Rect| Rect {
            x: card.x + r.x,
            y: card.y + r.y,
            ..r
        };
        let lit = |p: &Pixmap| count(p, at(parts.toggle), Accents::DEFAULT.replay);
        assert!(lit(&playing) > lit(&none), "PAUSE is lit");
        for r in [parts.title, parts.artist, parts.seek, parts.length] {
            assert!(diff(&none, &playing, at(r)) > 0, "{r:?}");
        }
        // Position past the length (players do that) and long names.
        draw(Some(media::View {
            position: 9999,
            title: "ö".repeat(300),
            ..track()
        }));
    }

    fn render_display(status: &StatusJson) -> (Board, Pixmap) {
        let clips = ClipsCard::new(Vec::new());
        let modules: [&dyn Module; 3] = [&CaptureCard, &clips, &DisplayCard];
        let board = Board::new("HDMI-A-1", (1366.0, 768.0), &BTreeMap::new(), &modules);
        let p = panel(
            &board,
            &modules,
            status,
            (1366, 768),
            1.0,
            Palette::DEFAULT,
            Accents::DEFAULT,
        );
        (board, p)
    }

    fn display_row(board: &Board, r: Rect) -> Rect {
        let card = board.cards[2].rect;
        Rect {
            x: card.x + r.x,
            y: card.y + r.y,
            ..r
        }
    }

    #[test]
    fn display_busy_line_drawn() {
        let (board, idle) = render_display(&status());
        let mut busy = status();
        busy.gamma.busy = true;
        let (_, busy) = render_display(&busy);
        let line = display_row(&board, display_parts().status_row);
        assert!(diff(&idle, &busy, line) > 20, "busy text drawn");
        assert!(
            count(&busy, line, Accents::DEFAULT.rec) > 10,
            "in the error colour"
        );
    }

    #[test]
    fn display_gamma_on_uses_accent() {
        let (board, off) = render_display(&status());
        let mut on = status();
        on.gamma.on = true;
        on.gamma.output = Some("HDMI-A-1".into());
        let (_, on) = render_display(&on);
        let row = display_row(&board, display_parts().gamma_row);
        assert!(
            count(&on, row, Accents::DEFAULT.replay) > count(&off, row, Accents::DEFAULT.replay)
        );
        let out = display_row(&board, display_parts().output_row);
        assert!(diff(&off, &on, out) > 20, "output name drawn");
    }
}
