//! The gamebar overlay: a module strip and floating cards, drawn with
//! tiny-skia and shown on a layer surface through the NieR block dissolve.

pub mod draw;
pub mod gl;
pub mod layout;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use smithay_client_toolkit::{
    compositor::{FrameCallbackData, Region},
    seat::{
        keyboard::{Keysym, Modifiers},
        pointer::{BTN_LEFT, PointerEvent, PointerEventKind},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerSurface},
    },
};
use wayland_client::{QueueHandle, protocol::wl_surface::WlSurface};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

use self::gl::{Dissolve, Gles, Spot};
use self::layout::{
    Action, Board, CaptureCard, ClipsCard, DisplayCard, HEADER, Hit, MediaCard, Module, Rect,
};
use crate::error::HintExt;
use crate::gamebar::media;
use crate::gamebar::proto::StatusJson;
use crate::gamebar::state::CardPos;
use crate::theme::{Accents, Palette};
use crate::wayland::{Output, State};

pub const NAMESPACE: &str = "valw-gamebar";

/// The open (and close) dissolve, in seconds.
pub const DURATION: f32 = 0.3;
/// The backdrop's darkness once open.
pub const MAX_DIM: f32 = 0.45;

/// The dissolve's block size in logical px, `t` seconds into opening or
/// closing: 24 → 12 → 6 → 3 → 1 (sharp), 75 ms each; closing runs it back.
pub fn block_size(t: f32, opening: bool) -> f32 {
    const STEPS: [f32; 5] = [24.0, 12.0, 6.0, 3.0, 1.0];
    // Whole ms, so 0.3 s lands on the last step despite float error.
    let ms = (t * 1000.0).round() as i64;
    let total = (DURATION * 1000.0).round() as i64;
    let ms = if opening { ms } else { total - ms };
    STEPS[(ms.max(0) / 75).min(4) as usize]
}

/// The backdrop's darkness: 0 → 0.45 over the dissolve, back on close.
pub fn dim(t: f32, opening: bool) -> f32 {
    let k = (t / DURATION).clamp(0.0, 1.0);
    MAX_DIM * if opening { k } else { 1.0 - k }
}

/// The cell grid's strength over the panel while it is pixelated.
pub const GRID: f32 = 0.12;

/// The grid's strength at `block`: only while the panel is pixelated.
pub fn grid(block: f32) -> f32 {
    if block > 1.0 { GRID } else { 0.0 }
}

/// How long a refused click's error stays on the status line.
pub const FLASH: Duration = Duration::from_secs(3);

/// The dissolve's block in buffer px: steps scale with the output, but
/// sharp stays exactly 1 px at any scale.
pub fn buffer_block(block: f32, scale: f32) -> f32 {
    if block <= 1.0 {
        1.0
    } else {
        (block * scale).round().max(1.0)
    }
}

/// Esc, or Alt+Z (the key that opened it).
pub fn closes_on_key(key: Keysym, alt: bool) -> bool {
    key == Keysym::Escape || (alt && matches!(key, Keysym::z | Keysym::Z))
}

/// What a left press at `p` does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Press {
    Close,
    /// Show or hide card `i`.
    Toggle(usize),
    /// Start dragging card `i` by its header.
    Drag(usize),
    /// A click inside card `i`, relative to its top-left.
    Click(usize, (f32, f32)),
}

pub fn press(board: &Board, p: (f32, f32)) -> Press {
    match board.hit(p) {
        Hit::Backdrop => Press::Close,
        Hit::Strip(i) => Press::Toggle(i),
        Hit::Card(i, at) if at.1 < HEADER => Press::Drag(i),
        Hit::Card(i, at) => Press::Click(i, at),
    }
}

/// Which way the dissolve runs and since when.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Anim {
    pub opening: bool,
    pub start: Instant,
}

impl Anim {
    pub fn t(&self, now: Instant) -> f32 {
        now.saturating_duration_since(self.start).as_secs_f32()
    }

    pub fn running(&self, now: Instant) -> bool {
        self.t(now) < DURATION
    }

    /// Turns around from where it is, so the blocks don't jump.
    pub fn reverse(&mut self, now: Instant) {
        let left = DURATION - self.t(now).min(DURATION);
        self.opening = !self.opening;
        self.start = now
            .checked_sub(Duration::from_secs_f32(left))
            .unwrap_or(now);
    }

    /// Closed all the way.
    pub fn done(&self, now: Instant) -> bool {
        !self.opening && !self.running(now)
    }

    /// Block size, dim and grid for the frame at `now`.
    pub fn frame(&self, now: Instant) -> (f32, f32, f32) {
        let t = self.t(now);
        let block = block_size(t, self.opening);
        (block, dim(t, self.opening), grid(block))
    }
}

/// The panel without its surface: board, cards, status, animation and what
/// input asked for. Everything here is testable without Wayland.
pub struct Ui {
    pub output: String,
    pub board: Board,
    pub modules: Vec<Box<dyn Module>>,
    pub status: StatusJson,
    pub anim: Anim,
    /// Card being dragged and the last pointer spot.
    drag: Option<(usize, (f32, f32))>,
    /// Cards moved or shown/hidden since the last save.
    changed: BTreeSet<usize>,
    /// Engine requests and folders to open, for the daemon.
    pending: Vec<Action>,
    alt: bool,
    /// The pixmap needs drawing again.
    pub dirty: bool,
    /// The last frame put on screen (block, dim, grid).
    drawn: Option<(f32, f32, f32)>,
    /// A refused click's error and when it came.
    flash: Option<(String, Instant)>,
}

impl Ui {
    pub fn new(
        output: &str,
        size: (f32, f32),
        saved: &BTreeMap<String, CardPos>,
        modules: Vec<Box<dyn Module>>,
        status: StatusJson,
        now: Instant,
    ) -> Ui {
        let board = {
            let refs: Vec<&dyn Module> = modules.iter().map(|m| m.as_ref()).collect();
            Board::new(output, size, saved, &refs)
        };
        Ui {
            output: output.to_string(),
            board,
            modules,
            status,
            anim: Anim {
                opening: true,
                start: now,
            },
            drag: None,
            changed: BTreeSet::new(),
            pending: Vec::new(),
            alt: false,
            dirty: true,
            drawn: None,
            flash: None,
        }
    }

    /// Something to draw at `now`: a new pixmap, or another frame than the
    /// last one (so the sharp end of the dissolve is drawn too).
    pub fn needs_draw(&self, now: Instant) -> bool {
        self.dirty
            || self.drawn != Some(self.anim.frame(now))
            || self.media().is_some_and(|(_, m)| m.mosaic.animating())
    }

    /// The MEDIA card and its spot, while it is shown.
    fn media(&self) -> Option<(Rect, &MediaCard)> {
        self.board
            .cards
            .iter()
            .zip(&self.modules)
            .filter(|(card, _)| card.shown)
            .find_map(|(card, m)| Some((card.rect, m.media()?)))
    }

    fn media_mut(&mut self) -> Option<&mut MediaCard> {
        self.modules.iter_mut().find_map(|m| m.media_mut())
    }

    pub fn set_media(&mut self, event: media::Event, now: Instant) {
        if let Some(card) = self.media_mut()
            && card.update(event, now)
        {
            self.dirty = true;
        }
    }

    /// Moves the mosaic on to `now`: its new colours if they may have
    /// changed, and where it is in a buffer of `scale`.
    pub fn mosaic(&mut self, now: Instant, scale: f32) -> Option<(Option<Vec<u8>>, Spot)> {
        let (card, _) = self.media()?;
        let m = &mut self.media_mut()?.mosaic;
        let colours = m.animating().then(|| {
            m.tick(now);
            m.texture()
        });
        let c = layout::media_parts().cover;
        let px = |v: f32| (v * scale).round();
        let spot = Spot {
            rect: [px(card.x + c.x), px(card.y + c.y), px(c.w), px(c.h)],
            cells: m.cells() as f32,
            gap: scale.round().max(1.0),
        };
        Some((colours, spot))
    }

    pub fn mark_drawn(&mut self, frame: (f32, f32, f32)) {
        self.drawn = Some(frame);
    }

    /// Shows `error` on the status line for a while.
    pub fn flash_error(&mut self, error: String, now: Instant) {
        self.flash = Some((error, now));
        self.dirty = true;
    }

    /// Drops a flashed error that has been up long enough.
    pub fn expire(&mut self, now: Instant) {
        if self
            .flash
            .as_ref()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= FLASH)
        {
            self.flash = None;
            self.dirty = true;
        }
    }

    /// The status as drawn: with a flashed error on the status line.
    pub fn shown(&self) -> StatusJson {
        let mut status = self.status.clone();
        if let Some((error, _)) = &self.flash {
            status.error = Some(error.clone());
        }
        status
    }

    pub fn closing(&self) -> bool {
        !self.anim.opening
    }

    pub fn close(&mut self, now: Instant) {
        self.drag = None;
        if self.anim.opening {
            self.anim.reverse(now);
        }
    }

    pub fn reopen(&mut self, now: Instant) {
        if !self.anim.opening {
            self.anim.reverse(now);
        }
    }

    pub fn set_status(&mut self, status: StatusJson) {
        if status != self.status {
            self.status = status;
            self.flash = None;
            self.dirty = true;
        }
    }

    pub fn set_alt(&mut self, alt: bool) {
        self.alt = alt;
    }

    pub fn key(&mut self, key: Keysym, now: Instant) {
        if closes_on_key(key, self.alt) {
            self.close(now);
        }
    }

    pub fn press(&mut self, p: (f32, f32), now: Instant) {
        if self.closing() {
            return;
        }
        match press(&self.board, p) {
            Press::Close => self.close(now),
            Press::Toggle(i) => {
                self.board.toggle(i);
                self.changed.insert(i);
                self.dirty = true;
            }
            Press::Drag(i) => self.drag = Some((i, p)),
            Press::Click(i, at) => {
                let action = self
                    .modules
                    .get_mut(i)
                    .and_then(|m| m.click(at, &self.status));
                match action {
                    Some(open @ Action::OpenPath(_)) => {
                        self.pending.push(open);
                        self.close(now);
                    }
                    Some(other) => self.pending.push(other),
                    None => {}
                }
            }
        }
    }

    pub fn motion(&mut self, p: (f32, f32), now: Instant) {
        if let Some((i, last)) = self.drag {
            self.board.drag(i, (p.0 - last.0, p.1 - last.1));
            self.drag = Some((i, p));
            self.changed.insert(i);
            self.dirty = true;
        } else if !self.closing()
            && let Hit::Card(i, at) = self.board.hit(p)
            && let Some(card) = self.modules.get_mut(i).and_then(|m| m.media_mut())
        {
            card.hover(at, now);
        }
    }

    pub fn release(&mut self) {
        self.drag = None;
    }

    /// Lays the cards out for another output size: saved spots, except
    /// for cards changed since the last save, which keep where they are.
    pub fn relayout(&mut self, size: (f32, f32), saved: &BTreeMap<String, CardPos>) {
        let mut spots = saved.clone();
        spots.extend(self.changed_positions());
        let refs: Vec<&dyn Module> = self.modules.iter().map(|m| m.as_ref()).collect();
        self.board = Board::new(&self.output, size, &spots, &refs);
        self.drag = None;
        self.dirty = true;
    }

    fn changed_positions(&self) -> BTreeMap<String, CardPos> {
        let ids: BTreeSet<&str> = self
            .changed
            .iter()
            .filter_map(|&i| self.board.cards.get(i).map(|c| c.id))
            .collect();
        self.board
            .positions(&self.output)
            .into_iter()
            .filter(|(key, _)| key.rsplit_once('/').is_some_and(|(_, id)| ids.contains(id)))
            .collect()
    }

    /// What input asked the daemon to do.
    pub fn take_pending(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.pending)
    }

    /// The spots of cards moved or toggled since the last call, so a spot
    /// clamped onto a smaller output doesn't overwrite the saved one.
    pub fn take_changes(&mut self) -> BTreeMap<String, CardPos> {
        let changes = self.changed_positions();
        self.changed.clear();
        changes
    }
}
/// The panel on screen. Created on open, destroyed once the close dissolve
/// ends (the daemon drops it).
pub struct Panel {
    // Dropped first: the EGL surface goes before the wl_surface under it.
    gl: Option<Dissolve>,
    layer: LayerSurface,
    viewport: WpViewport,
    /// Set as the input region while closing, so clicks reach the game.
    no_input: Region,
    gles: Rc<Gles>,
    qh: QueueHandle<State>,
    scale: f64,
    /// Logical size once configured.
    size: Option<(u32, u32)>,
    saved: BTreeMap<String, CardPos>,
    pub ui: Ui,
    palette: Palette,
    accents: Accents,
    /// A frame callback is on its way; drawing waits for it.
    frame_pending: bool,
    /// Keyboard and input region are given up (closing).
    input_released: bool,
    /// The compositor closed the surface or GL failed: drop it now.
    gone: bool,
}

impl Panel {
    /// Shows the panel on `output`. Colours, font and clips are read here,
    /// not while drawing.
    pub fn open(
        state: &mut State,
        qh: &QueueHandle<State>,
        output: &Output,
        status: StatusJson,
        saved: BTreeMap<String, CardPos>,
        clip_root: &Path,
        gles: Rc<Gles>,
    ) -> Result<()> {
        let layer_shell = state
            .layer_shell
            .as_ref()
            .context("compositor does not support wlr-layer-shell")
            .hint("run `valw doctor` to see what the compositor supports")?;
        let viewporter = state
            .viewporter
            .as_ref()
            .context("compositor does not support wp-viewporter")
            .hint("run `valw doctor` to see what the compositor supports")?;
        let palette = crate::theme::current();
        let accents = crate::theme::accents();
        // The font lookup runs fc-match: do it now, not in the first draw.
        let _ = crate::theme::font();
        let modules: Vec<Box<dyn Module>> = vec![
            Box::new(CaptureCard),
            Box::new(ClipsCard::open(clip_root)),
            Box::new(DisplayCard),
            // Last, so on top: the shader draws its mosaic over every card.
            Box::new(MediaCard::new(accents.text, Instant::now())),
        ];
        let size = (output.geom.width as f32, output.geom.height as f32);
        let ui = Ui::new(
            &output.geom.name,
            size,
            &saved,
            modules,
            status,
            Instant::now(),
        );

        let surface = state.compositor.create_surface(qh);
        let layer = layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some(NAMESPACE),
            Some(&output.wl),
        );
        layer.set_anchor(Anchor::all());
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        layer.commit();
        let viewport = viewporter.get_viewport(layer.wl_surface(), qh, ());
        let no_input = Region::new(&state.compositor).context("could not create a region")?;
        state.gamebar_panel = Some(Panel {
            gl: None,
            layer,
            viewport,
            no_input,
            gles,
            qh: qh.clone(),
            scale: output.scale,
            size: None,
            saved,
            ui,
            palette,
            accents,
            frame_pending: false,
            input_released: false,
            gone: false,
        });
        Ok(())
    }

    fn is(&self, surface: &WlSurface) -> bool {
        self.layer.wl_surface() == surface
    }

    fn px(&self, (w, h): (u32, u32)) -> (u32, u32) {
        (
            (w as f64 * self.scale).round() as u32,
            (h as f64 * self.scale).round() as u32,
        )
    }

    /// The close dissolve ended, or the surface is unusable.
    pub fn done(&self, now: Instant) -> bool {
        self.gone || self.ui.anim.done(now)
    }

    pub fn closing(&self) -> bool {
        self.gone || self.ui.closing()
    }

    pub fn close(&mut self) {
        self.ui.close(Instant::now());
        self.kick();
    }

    pub fn reopen(&mut self) {
        self.ui.reopen(Instant::now());
        self.kick();
    }

    pub fn set_status(&mut self, status: StatusJson) {
        self.ui.set_status(status);
        self.kick();
    }

    /// News from the media players.
    pub fn set_media(&mut self, event: media::Event) {
        self.ui.set_media(event, Instant::now());
        self.kick();
    }

    /// A click the engine refused: its error on the status line.
    pub fn flash_error(&mut self, error: String) {
        self.ui.flash_error(error, Instant::now());
        self.kick();
    }

    /// Keyboard and pointer go back to the game as soon as the close
    /// starts (applied with the next commit, the next frame); a reopen
    /// takes them again.
    fn sync_input(&mut self) {
        let closing = self.ui.closing();
        if closing == self.input_released {
            return;
        }
        self.input_released = closing;
        let surface = self.layer.wl_surface();
        if closing {
            self.layer
                .set_keyboard_interactivity(KeyboardInteractivity::None);
            surface.set_input_region(Some(self.no_input.wl_region()));
        } else {
            self.layer
                .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
            surface.set_input_region(None);
        }
    }

    pub fn configure(&mut self, layer: &LayerSurface, (w, h): (u32, u32)) {
        if !self.is(layer.wl_surface()) || w == 0 || h == 0 {
            return;
        }
        let logical = (w as f32, h as f32);
        if self.ui.board.size() != logical {
            self.ui.relayout(logical, &self.saved);
        }
        let first = self.size.is_none();
        self.size = Some((w, h));
        let px = self.px((w, h));
        self.viewport.set_destination(w as i32, h as i32);
        match &mut self.gl {
            Some(gl) => gl.resize(px),
            None => match Dissolve::new(self.gles.clone(), self.layer.wl_surface(), px) {
                Ok(gl) => self.gl = Some(gl),
                Err(e) => {
                    tracing::warn!("could not start OpenGL ES for the gamebar: {e:#}");
                    self.gone = true;
                    return;
                }
            },
        }
        // The dissolve starts when there is something to see.
        if first && self.ui.anim.opening {
            self.ui.anim.start = Instant::now();
        }
        self.ui.dirty = true;
        self.kick();
    }

    pub fn closed(&mut self, layer: &LayerSurface) {
        if self.is(layer.wl_surface()) {
            tracing::info!("gamebar panel closed by the compositor");
            self.gone = true;
        }
    }

    pub fn frame_done(&mut self, surface: &WlSurface) {
        if self.is(surface) {
            self.frame_pending = false;
            self.kick();
        }
    }

    /// Draws now if something changed and no frame is on its way; at most
    /// one draw per frame however much input arrives.
    fn kick(&mut self) {
        let now = Instant::now();
        self.sync_input();
        self.ui.expire(now);
        if self.frame_pending || self.gone || self.gl.is_none() || !self.ui.needs_draw(now) {
            return;
        }
        self.draw(now);
    }

    fn draw(&mut self, now: Instant) {
        let Some(size) = self.size else {
            return;
        };
        let px = self.px(size);
        if self.ui.dirty {
            let refs: Vec<&dyn Module> = self.ui.modules.iter().map(|m| m.as_ref()).collect();
            let pixmap = draw::panel(
                &self.ui.board,
                &refs,
                &self.ui.shown(),
                px,
                self.scale as f32,
                self.palette,
                self.accents,
            );
            if let Some(gl) = &mut self.gl {
                gl.set_panel(&pixmap);
            }
            self.ui.dirty = false;
        }
        let frame = self.ui.anim.frame(now);
        let (block, dim, grid) = frame;
        let surface = self.layer.wl_surface();
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        self.frame_pending = true;
        let block = buffer_block(block, self.scale as f32);
        let mosaic = self.ui.mosaic(now, self.scale as f32);
        if let Some(gl) = &mut self.gl {
            let (colours, spot) = mosaic.unzip();
            if let Some(colours) = colours.flatten() {
                gl.set_cover(&colours);
            }
            if let Err(e) = gl.draw(block, dim, grid, spot) {
                tracing::warn!("gamebar panel: {e:#}");
                self.gone = true;
            }
        }
        self.ui.mark_drawn(frame);
    }

    pub fn key(&mut self, key: Keysym) {
        self.ui.key(key, Instant::now());
        self.kick();
    }

    pub fn modifiers(&mut self, m: Modifiers) {
        self.ui.set_alt(m.alt);
    }

    pub fn pointer(&mut self, events: &[PointerEvent], cursor: Option<&WpCursorShapeDeviceV1>) {
        for event in events {
            if !self.is(&event.surface) {
                continue;
            }
            let p = (event.position.0 as f32, event.position.1 as f32);
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    if let Some(cursor) = cursor {
                        cursor.set_shape(serial, Shape::Default);
                    }
                }
                PointerEventKind::Leave { .. } => self.ui.release(),
                PointerEventKind::Motion { .. } => self.ui.motion(p, Instant::now()),
                PointerEventKind::Press {
                    button: BTN_LEFT, ..
                } => self.ui.press(p, Instant::now()),
                PointerEventKind::Release {
                    button: BTN_LEFT, ..
                } => self.ui.release(),
                _ => {}
            }
        }
        self.kick();
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        // EGL first, then the viewport, then (field drop) the layer surface;
        // the daemon opens many panels, so nothing may leak.
        self.gl = None;
        self.viewport.destroy();
    }
}

/// Opens `dir` in the file manager, detached from the daemon.
pub fn open_folder(dir: &Path) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let mut command = Command::new("xdg-open");
    command
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| rustix::process::setsid().map(drop).map_err(Into::into));
    }
    match command.spawn() {
        // Reaped on a thread so the long-running daemon keeps no zombie.
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => tracing::warn!("could not run xdg-open {}: {e}", dir.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::time::SystemTime;

    use super::layout::{CaptureCard, ClipsCard, capture_parts};
    use crate::gamebar::clips::Clip;
    use crate::gamebar::proto::Request;

    fn ui(now: Instant) -> Ui {
        let clip = Clip {
            game: "Hades".into(),
            path: PathBuf::from("/v/Hades/2026-12-18_21-04-33.mp4"),
            modified: SystemTime::UNIX_EPOCH,
        };
        Ui::new(
            "HDMI-A-1",
            (1366.0, 768.0),
            &BTreeMap::new(),
            vec![Box::new(CaptureCard), Box::new(ClipsCard::new(vec![clip]))],
            layout::tests::status(),
            now,
        )
    }

    fn at(card: &layout::Card, p: (f32, f32)) -> (f32, f32) {
        (card.rect.x + p.0, card.rect.y + p.1)
    }

    fn centre(r: layout::Rect) -> (f32, f32) {
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    #[test]
    fn hover_animates_only_while_shown() {
        let now = Instant::now();
        let mut u = ui(now);
        u.modules.push(Box::new(MediaCard::new([1.0; 3], now)));
        u.relayout((1366.0, 768.0), &BTreeMap::new());
        let late = now + Duration::from_secs(1);
        let settle = |u: &mut Ui, at: Instant| {
            let colours = u.mosaic(at, 1.0).and_then(|(c, _)| c);
            u.dirty = false;
            u.mark_drawn(u.anim.frame(at));
            colours
        };
        assert!(settle(&mut u, late).is_some(), "the first upload");
        assert!(!u.needs_draw(late));

        let cover = layout::media_parts().cover;
        let card = u.board.cards[2].rect;
        let spot = u.mosaic(late, 1.0).unwrap().1;
        assert_eq!(spot.rect, [card.x + 10.0, card.y + 32.0, 128.0, 128.0]);
        let p = (card.x + cover.x + 64.0, card.y + cover.y + 64.0);
        u.motion(p, late);
        assert!(u.needs_draw(late) && !u.dirty, "only the mosaic");
        u.board.toggle(2);
        assert!(!u.needs_draw(late), "hidden: nothing to animate");
        assert!(u.mosaic(late, 1.0).is_none());
        u.board.toggle(2);
        assert!(u.needs_draw(late));
        let end = late + Duration::from_secs(2);
        settle(&mut u, end);
        assert!(!u.needs_draw(end), "faded");
    }

    #[test]
    fn keys_that_close() {
        assert!(closes_on_key(Keysym::Escape, false));
        assert!(closes_on_key(Keysym::z, true));
        assert!(closes_on_key(Keysym::Z, true), "with Shift too");
        assert!(!closes_on_key(Keysym::z, false), "plain z");
        assert!(!closes_on_key(Keysym::a, true));
        assert!(!closes_on_key(Keysym::Return, false));
    }

    #[test]
    fn press_maps_hits() {
        let u = ui(Instant::now());
        let b = &u.board;
        assert_eq!(press(b, (5.0, 700.0)), Press::Close);
        assert_eq!(press(b, centre(b.strip[1])), Press::Toggle(1));
        assert_eq!(press(b, at(&b.cards[0], (40.0, 5.0))), Press::Drag(0));
        assert_eq!(
            press(b, at(&b.cards[1], (40.0, HEADER + 3.0))),
            Press::Click(1, (40.0, HEADER + 3.0))
        );
    }

    #[test]
    fn anim_reverse_keeps_the_block() {
        let t0 = Instant::now();
        let mut a = Anim {
            opening: true,
            start: t0,
        };
        let mid = t0 + Duration::from_millis(100);
        let before = a.frame(mid);
        a.reverse(mid);
        assert!(!a.opening);
        assert_eq!(a.frame(mid).0, before.0);
        assert!((a.frame(mid).1 - before.1).abs() < 1e-3);
        assert!(!a.done(mid));
        assert!(
            a.done(mid + Duration::from_millis(100)),
            "100 ms back to closed"
        );
        // Reversing again after the end opens from fully closed.
        let end = mid + Duration::from_millis(500);
        a.reverse(end);
        assert!(a.opening);
        assert_eq!(a.frame(end).0, 24.0);
        assert!(a.running(end));
        assert!(!a.running(end + Duration::from_millis(300)));
    }

    #[test]
    fn anim_frame_grid() {
        let t0 = Instant::now();
        let a = Anim {
            opening: true,
            start: t0,
        };
        assert_eq!(a.frame(t0), (24.0, 0.0, GRID));
        let open = a.frame(t0 + Duration::from_secs(1));
        assert_eq!(open.0, 1.0);
        assert_eq!(open.2, 0.0, "no grid once sharp");
    }

    #[test]
    fn esc_and_alt_z_close() {
        let t0 = Instant::now();
        let mut u = ui(t0);
        u.key(Keysym::z, t0);
        assert!(!u.closing(), "z alone does nothing");
        u.set_alt(true);
        u.key(Keysym::z, t0);
        assert!(u.closing());
        let mut u = ui(t0);
        u.key(Keysym::Escape, t0);
        assert!(u.closing());
    }

    #[test]
    fn backdrop_click_closes() {
        let t0 = Instant::now();
        let mut u = ui(t0);
        u.press((5.0, 700.0), t0);
        assert!(u.closing());
        assert!(u.take_pending().is_empty());
        // Close twice is still closing, and reopen turns it around.
        u.close(t0);
        assert!(u.closing());
        u.reopen(t0);
        assert!(!u.closing());
    }

    #[test]
    fn card_click_queues_engine_request() {
        let t0 = Instant::now();
        let mut u = ui(t0);
        let rec = capture_parts().rec;
        let p = at(&u.board.cards[0], centre(rec));
        u.press(p, t0);
        assert_eq!(u.take_pending(), vec![Action::Engine(Request::Record)]);
        assert!(u.take_pending().is_empty(), "taken once");
        assert!(!u.closing());
    }

    #[test]
    fn clip_click_opens_folder_and_closes() {
        let t0 = Instant::now();
        let mut u = ui(t0);
        let p = at(&u.board.cards[1], centre(ClipsCard::row(0)));
        u.press(p, t0);
        assert_eq!(
            u.take_pending(),
            vec![Action::OpenPath(PathBuf::from("/v/Hades"))]
        );
        assert!(u.closing());
    }

    #[test]
    fn no_input_while_closing() {
        let t0 = Instant::now();
        let mut u = ui(t0);
        u.close(t0);
        let p = at(&u.board.cards[0], centre(capture_parts().rec));
        u.press(p, t0);
        assert!(u.take_pending().is_empty());
    }

    #[test]
    fn drag_moves_and_only_changed_cards_save() {
        let t0 = Instant::now();
        let mut u = ui(t0);
        u.dirty = false;
        let start = at(&u.board.cards[0], (40.0, 5.0));
        u.press(start, t0);
        u.motion((start.0 + 30.0, start.1 + 20.0), Instant::now());
        u.motion((start.0 + 50.0, start.1 + 40.0), Instant::now());
        u.release();
        // Moving after release doesn't drag.
        u.motion((900.0, 600.0), Instant::now());
        assert!(u.dirty);
        let r = u.board.cards[0].rect;
        assert_eq!((r.x, r.y), (24.0 + 50.0, 64.0 + 40.0));
        let changes = u.take_changes();
        assert_eq!(changes.len(), 1, "the clips card didn't move");
        assert_eq!(
            changes["HDMI-A-1/capture"],
            CardPos {
                x: 74.0,
                y: 104.0,
                shown: true
            }
        );
        assert!(u.take_changes().is_empty(), "taken once");
    }

    #[test]
    fn relayout_keeps_moved_cards_and_saved_spots() {
        let t0 = Instant::now();
        let mut u = ui(t0);
        let start = at(&u.board.cards[0], (40.0, 5.0));
        u.press(start, t0);
        u.motion((start.0 + 10.0, start.1 + 10.0), Instant::now());
        u.release();
        let mut saved = BTreeMap::new();
        let spot = CardPos {
            x: 1500.0,
            y: 100.0,
            shown: true,
        };
        saved.insert("HDMI-A-1/clips".to_string(), spot);
        u.relayout((1920.0, 1080.0), &saved);
        assert_eq!(u.board.size(), (1920.0, 1080.0));
        let (cap, clips) = (u.board.cards[0].rect, u.board.cards[1].rect);
        assert_eq!((cap.x, cap.y), (34.0, 74.0), "moved card stays");
        assert_eq!((clips.x, clips.y), (1500.0, 100.0), "saved spot fits now");
        assert_eq!(u.take_changes().len(), 1);
    }

    #[test]
    fn strip_toggle_is_a_change() {
        let t0 = Instant::now();
        let mut u = ui(t0);
        let p = centre(u.board.strip[1]);
        u.press(p, t0);
        assert!(!u.board.cards[1].shown);
        let changes = u.take_changes();
        assert_eq!(changes.keys().collect::<Vec<_>>(), ["HDMI-A-1/clips"]);
        assert!(!changes["HDMI-A-1/clips"].shown);
    }

    #[test]
    fn sharp_frame_drawn_after_the_dissolve() {
        let t0 = Instant::now();
        let mut u = ui(t0);
        let last = t0 + Duration::from_millis(290);
        assert!(u.needs_draw(last));
        u.dirty = false;
        u.mark_drawn(u.anim.frame(last));
        assert!(!u.needs_draw(last), "nothing new at the same instant");
        let after = t0 + Duration::from_millis(310);
        assert_eq!(u.anim.frame(after), (1.0, MAX_DIM, 0.0));
        assert!(u.needs_draw(after), "one more draw, sharp");
        u.mark_drawn(u.anim.frame(after));
        assert!(!u.needs_draw(after + Duration::from_secs(5)), "then idle");
        u.set_status(StatusJson {
            mic: true,
            ..layout::tests::status()
        });
        assert!(u.needs_draw(after + Duration::from_secs(5)));
    }

    #[test]
    fn buffer_block_sharp_at_any_scale() {
        for scale in [1.0, 1.25, 1.5, 2.0, 3.0] {
            assert_eq!(buffer_block(1.0, scale), 1.0, "scale {scale}");
        }
        assert_eq!(buffer_block(3.0, 1.0), 3.0);
        assert_eq!(buffer_block(24.0, 1.25), 30.0);
        assert_eq!(buffer_block(3.0, 2.0), 6.0);
    }

    #[test]
    fn click_error_flashes_on_the_status_line() {
        let t0 = Instant::now();
        let mut u = ui(t0);
        u.dirty = false;
        u.flash_error("stop the recording first".into(), t0);
        assert!(u.dirty);
        assert_eq!(u.shown().error.as_deref(), Some("stop the recording first"));
        u.dirty = false;
        u.expire(t0 + Duration::from_secs(2));
        assert!(!u.dirty, "still up");
        assert!(u.shown().error.is_some());
        let later = t0 + FLASH + Duration::from_millis(10);
        u.expire(later);
        assert!(u.dirty, "redrawn without it");
        assert_eq!(u.shown().error, None);

        // A status change replaces it right away.
        u.flash_error("still starting".into(), t0);
        u.set_status(StatusJson {
            mic: true,
            ..layout::tests::status()
        });
        assert_eq!(u.shown().error, None);
    }

    #[test]
    fn status_change_marks_dirty() {
        let mut u = ui(Instant::now());
        u.dirty = false;
        u.set_status(layout::tests::status());
        assert!(!u.dirty, "same status: no redraw");
        u.set_status(StatusJson {
            recording: true,
            recording_secs: Some(1),
            ..layout::tests::status()
        });
        assert!(u.dirty);
    }

    #[test]
    fn block_schedule_open() {
        for (t, want) in [
            (0.0, 24.0),
            (0.08, 12.0),
            (0.16, 6.0),
            (0.23, 3.0),
            (0.3, 1.0),
        ] {
            assert_eq!(block_size(t, true), want, "t={t}");
        }
        assert_eq!(block_size(5.0, true), 1.0, "stays sharp");
        assert_eq!(block_size(-1.0, true), 24.0);
    }

    #[test]
    fn block_schedule_close_mirrors() {
        assert_eq!(block_size(0.0, false), 1.0, "starts sharp");
        assert_eq!(block_size(DURATION, false), 24.0, "ends coarse");
        for i in 0..=30 {
            let t = i as f32 / 100.0;
            assert_eq!(
                block_size(t, false),
                block_size(DURATION - t, true),
                "t={t}"
            );
        }
    }

    #[test]
    fn dim_ramps() {
        let close = |a: f32, b: f32| (a - b).abs() < 1e-4;
        assert!(close(dim(0.0, true), 0.0));
        assert!(close(dim(0.15, true), 0.225));
        assert!(close(dim(DURATION, true), 0.45));
        assert!(close(dim(2.0, true), 0.45), "holds");
        assert!(close(dim(0.0, false), 0.45));
        assert!(close(dim(0.15, false), 0.225));
        assert!(close(dim(DURATION, false), 0.0));
        assert!(close(dim(2.0, false), 0.0));
    }
}
