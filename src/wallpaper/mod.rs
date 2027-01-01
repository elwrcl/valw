//! `valw wallpaper`: a carousel of the images in Noctalia's wallpaper
//! folder. Noctalia sets the chosen one, so its transition and theme update
//! run as usual.

pub mod carousel;
pub mod gl;
pub mod previews;

use std::collections::HashMap;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use smithay_client_toolkit::reexports::calloop::{
    EventLoop, Interest, Mode, PostAction,
    channel::{self, Event as ChannelEvent, Sender},
    generic::Generic,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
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
use tiny_skia::Pixmap;
use wayland_client::{QueueHandle, protocol::wl_surface::WlSurface};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

use self::carousel::{Carousel, Rect};
use self::gl::{Fill, Image, Quad, Scene};
use self::previews::{Loaded, Loader, NEAR, distance};
use crate::error::HintExt;
use crate::gamebar::panel::draw::{Align, Cx, LABEL};
use crate::gamebar::panel::gl::Gles;
use crate::gamebar::panel::{Anim, DURATION, buffer_block};
use crate::gamebar::proto::runtime_dir;
use crate::lock::Lock;
use crate::theme::{Accents, Palette};
use crate::wayland::{Output, State, Wayland};

pub const NAMESPACE: &str = "valw-wallpaper";
const BACKDROP: f32 = 0.94;
const PANEL: (f32, f32) = (440.0, 92.0);
const PANEL_BOTTOM: f32 = 56.0;
const HINT: &str = "ARROWS / WHEEL MOVE   ENTER ALL SCREENS   SHIFT+ENTER THIS SCREEN   ESC CLOSE";

enum Msg {
    Loaded(Loaded),
    Applied(Result<(), String>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Act {
    Step(i64),
    /// On every screen, or only on this one.
    Apply {
        all: bool,
    },
    Close,
}

fn key_act(key: Keysym, shift: bool) -> Option<Act> {
    match key {
        Keysym::Escape => Some(Act::Close),
        Keysym::Left | Keysym::Up => Some(Act::Step(-1)),
        Keysym::Right | Keysym::Down => Some(Act::Step(1)),
        Keysym::Return | Keysym::KP_Enter | Keysym::space => Some(Act::Apply { all: !shift }),
        _ => None,
    }
}

/// The bottom panel on an output of `size`.
fn panel_rect(size: (f32, f32)) -> Rect {
    let w = PANEL.0.min(size.0 - 20.0);
    Rect {
        x: ((size.0 - w) / 2.0).round(),
        y: size.1 - PANEL_BOTTOM - PANEL.1,
        w,
        h: PANEL.1,
    }
}

/// THIS SCREEN and ALL SCREENS in a panel `w` wide, relative to it.
fn buttons(w: f32) -> [Rect; 2] {
    let each = ((w - 36.0) / 2.0).floor();
    [0.0, 1.0].map(|i| Rect {
        x: 12.0 + i * (each + 12.0),
        y: 44.0,
        w: each,
        h: 34.0,
    })
}

/// Which button is at `p`.
fn button_at(size: (f32, f32), p: (f32, f32)) -> Option<usize> {
    let r = panel_rect(size);
    buttons(r.w)
        .iter()
        .position(|b| b.contains((p.0 - r.x, p.1 - r.y)))
}

/// Asks a picker that is already open to close; `None` then. Else the lock
/// and the socket the next run will find.
fn claim(dir: &Path) -> Result<Option<(Lock, UnixListener)>> {
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let socket = dir.join("wallpaper.sock");
    if UnixStream::connect(&socket).is_ok() {
        return Ok(None);
    }
    let lock = Lock::acquire(&dir.join("wallpaper.lock"))?;
    // Safe under the lock: left over from a crash.
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)
        .with_context(|| format!("could not listen on {}", socket.display()))?;
    listener.set_nonblocking(true)?;
    Ok(Some((lock, listener)))
}

pub fn run() -> Result<()> {
    let started = Instant::now();
    let runtime = runtime_dir().join("valw");
    let Some((_lock, listener)) = claim(&runtime)? else {
        return Ok(());
    };
    // Both ask Noctalia, which takes a moment: one meanwhile.
    let dir = std::thread::spawn(crate::theme::wallpaper_dir);
    let Wayland {
        conn,
        queue,
        mut state,
        ..
    } = Wayland::connect()?;
    let qh = queue.handle();
    let outputs = state.output_list();
    anyhow::ensure!(!outputs.is_empty(), "the compositor reported no outputs");
    let output = &outputs[crate::focused_output(&outputs)];
    let current = crate::theme::wallpaper(&output.geom.name);
    let dir = dir.join().map_err(|_| anyhow!("no wallpaper folder"))?;
    let files = previews::list(&dir);
    tracing::info!("{} wallpapers in {}", files.len(), dir.display());
    let first = current
        .and_then(|c| files.iter().position(|f| *f == c))
        .unwrap_or(0);

    let mut event_loop: EventLoop<'static, State> =
        EventLoop::try_new().context("could not create the event loop")?;
    let handle = event_loop.handle();
    let fail = |e: &dyn std::fmt::Display| anyhow!("could not set up the wallpaper loop: {e}");
    let (tx, rx) = channel::channel::<Msg>();
    let send = tx.clone();
    let loader = Loader::spawn(
        &dir,
        files.clone(),
        first,
        previews::cache_dir(),
        move |loaded| {
            let _ = send.send(Msg::Loaded(loaded));
        },
    );
    let gles = Gles::open(&conn)?;
    Chooser::open(
        &mut state, &qh, output, gles, dir, files, first, loader, tx, started,
    )?;

    handle
        .insert_source(WaylandSource::new(conn, queue), |_, queue, state| {
            queue.dispatch_pending(state)
        })
        .map_err(|e| fail(&e))?;
    handle
        .insert_source(rx, |event, _, state| {
            if let (ChannelEvent::Msg(msg), Some(c)) = (event, &mut state.chooser) {
                c.message(msg);
            }
        })
        .map_err(|e| fail(&e))?;
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            |_, listener, state| {
                while listener.accept().is_ok() {
                    if let Some(c) = &mut state.chooser {
                        c.toggle();
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| fail(&e))?;
    let signal = event_loop.get_signal();
    let result = event_loop
        .run(None, &mut state, |state| {
            let done = |c: &Chooser| c.error.is_some() || c.anim.done(Instant::now());
            if state.chooser.as_ref().is_none_or(done) {
                signal.stop();
            }
        })
        .context("the wallpaper picker's event loop failed");
    let _ = std::fs::remove_file(runtime.join("wallpaper.sock"));
    let error = state.chooser.take().and_then(|mut c| c.error.take());
    result?;
    error.map_or(Ok(()), Err)
}

/// A preview as far as it is known.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Preview {
    Ready(Image),
    Broken,
}

/// The labels' textures; the panel's changes with the choice.
struct Labels {
    top: Image,
    hint: Image,
    broken: Image,
    empty: Option<Image>,
    panel: Option<Image>,
}

/// The picker on screen.
pub struct Chooser {
    // Dropped first: the EGL surface goes before the wl_surface under it.
    scene: Option<Scene>,
    layer: LayerSurface,
    viewport: WpViewport,
    /// Set as the input region while closing.
    no_input: Region,
    gles: Rc<Gles>,
    qh: QueueHandle<State>,
    output: String,
    scale: f64,
    /// Logical size once configured.
    size: Option<(u32, u32)>,
    dir: PathBuf,
    files: Vec<PathBuf>,
    carousel: Carousel,
    loader: Loader,
    tx: Sender<Msg>,
    previews: HashMap<usize, Preview>,
    /// Loaded before there was anything to upload them to.
    waiting: Vec<(usize, image::RgbImage)>,
    labels: Option<Labels>,
    palette: Palette,
    accents: Accents,
    anim: Anim,
    /// Noctalia is setting a wallpaper.
    applying: bool,
    /// What Noctalia said when it refused.
    refused: Option<String>,
    hovered: Option<usize>,
    shift: bool,
    /// Wheel steps not yet taken.
    wheel: f64,
    dirty: bool,
    /// The last drawn frame was part of a glide, so one more is needed.
    gliding: bool,
    /// The last frame's dissolve.
    drawn: Option<(f32, f32, f32)>,
    frame_pending: bool,
    started: Instant,
    error: Option<anyhow::Error>,
}

impl Chooser {
    #[allow(clippy::too_many_arguments)]
    fn open(
        state: &mut State,
        qh: &QueueHandle<State>,
        output: &Output,
        gles: Rc<Gles>,
        dir: PathBuf,
        files: Vec<PathBuf>,
        first: usize,
        loader: Loader,
        tx: Sender<Msg>,
        started: Instant,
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
        let now = Instant::now();
        state.chooser = Some(Chooser {
            scene: None,
            layer,
            viewport,
            no_input,
            gles,
            qh: qh.clone(),
            output: output.geom.name.clone(),
            scale: output.scale,
            size: None,
            dir,
            carousel: Carousel::new(files.len(), first, now),
            files,
            loader,
            tx,
            previews: HashMap::new(),
            waiting: Vec::new(),
            labels: None,
            palette: crate::theme::current(),
            accents: crate::theme::accents(),
            anim: Anim {
                opening: true,
                start: now,
            },
            applying: false,
            refused: None,
            hovered: None,
            shift: false,
            wheel: 0.0,
            dirty: true,
            gliding: false,
            drawn: None,
            frame_pending: false,
            started,
            error: None,
        });
        Ok(())
    }

    fn is(&self, surface: &WlSurface) -> bool {
        self.layer.wl_surface() == surface
    }

    fn sizef(&self) -> (f32, f32) {
        let (w, h) = self.size.unwrap_or((1, 1));
        (w as f32, h as f32)
    }

    fn message(&mut self, msg: Msg) {
        match msg {
            Msg::Loaded((i, _)) if !self.near(i) => {}
            Msg::Loaded((i, Some(img))) => {
                tracing::debug!("preview {i} after {:?}", self.started.elapsed());
                self.waiting.push((i, img));
            }
            Msg::Loaded((i, None)) => {
                self.previews.insert(i, Preview::Broken);
            }
            Msg::Applied(Ok(())) => {
                self.applying = false;
                self.close();
            }
            Msg::Applied(Err(e)) => {
                tracing::warn!("noctalia did not set the wallpaper: {e}");
                self.applying = false;
                self.refused = Some(e);
                self.drop_panel();
            }
        }
        self.dirty = true;
        self.kick();
    }

    fn near(&self, i: usize) -> bool {
        distance(i, self.carousel.index(), self.files.len()) <= NEAR
    }

    fn act(&mut self, act: Act) {
        if !self.anim.opening {
            return;
        }
        match act {
            Act::Close => self.close(),
            Act::Step(by) => {
                self.carousel.step(by, Instant::now());
                let centre = self.carousel.index();
                self.loader.recentre(centre);
                let n = self.files.len();
                let near = |i: usize| distance(i, centre, n) <= NEAR;
                self.waiting.retain(|(i, _)| near(*i));
                let scene = self.scene.as_ref();
                self.previews.retain(|i, p| match p {
                    Preview::Ready(image) if !near(*i) => {
                        if let Some(scene) = scene {
                            scene.delete(*image);
                        }
                        false
                    }
                    _ => true,
                });
                self.refused = None;
                self.drop_panel();
            }
            Act::Apply { all } => {
                let Some(path) = self.files.get(self.carousel.index()).cloned() else {
                    return;
                };
                if self.applying {
                    return;
                }
                self.applying = true;
                let output = (!all).then(|| self.output.clone());
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let done = crate::theme::set_wallpaper(output.as_deref(), &path);
                    let _ = tx.send(Msg::Applied(done));
                });
            }
        }
    }

    /// Another `valw wallpaper` was started.
    fn toggle(&mut self) {
        if self.anim.opening {
            self.close();
        } else {
            self.turn();
        }
        self.kick();
    }

    fn close(&mut self) {
        if self.anim.opening {
            self.turn();
        }
    }

    /// Starts closing, or opens again. The keyboard and the pointer go back
    /// to the windows as soon as it closes.
    fn turn(&mut self) {
        self.anim.reverse(Instant::now());
        let surface = self.layer.wl_surface();
        let (keyboard, region) = if self.anim.opening {
            (KeyboardInteractivity::Exclusive, None)
        } else {
            (KeyboardInteractivity::None, Some(self.no_input.wl_region()))
        };
        self.layer.set_keyboard_interactivity(keyboard);
        surface.set_input_region(region);
    }

    /// The bottom panel must be drawn again.
    fn drop_panel(&mut self) {
        if let (Some(labels), Some(scene)) = (&mut self.labels, &self.scene)
            && let Some(image) = labels.panel.take()
        {
            scene.delete(image);
        }
        self.dirty = true;
    }

    pub fn configure(&mut self, layer: &LayerSurface, (w, h): (u32, u32)) {
        if !self.is(layer.wl_surface()) || w == 0 || h == 0 {
            return;
        }
        let first = self.size.is_none();
        self.size = Some((w, h));
        let px = |v: u32| (v as f64 * self.scale).round() as u32;
        let px = (px(w), px(h));
        self.viewport.set_destination(w as i32, h as i32);
        match &mut self.scene {
            Some(scene) => scene.resize(px),
            None => match Scene::new(self.gles.clone(), self.layer.wl_surface(), px) {
                Ok(scene) => self.scene = Some(scene),
                Err(e) => {
                    self.error =
                        Some(e.context("could not start OpenGL ES for the wallpaper picker"));
                    return;
                }
            },
        }
        // The dissolve starts when there is something to see.
        if first && self.anim.opening {
            self.anim.start = Instant::now();
        }
        self.drop_panel();
        self.kick();
    }

    pub fn closed(&mut self, layer: &LayerSurface) {
        if self.is(layer.wl_surface()) {
            self.error = Some(anyhow!("the compositor closed the wallpaper picker"));
        }
    }

    pub fn frame_done(&mut self, surface: &WlSurface) {
        if self.is(surface) {
            self.frame_pending = false;
            self.kick();
        }
    }

    /// Draws now if something changed and no frame is on its way.
    fn kick(&mut self) {
        let now = Instant::now();
        let needed = self.dirty
            || self.gliding
            || self.carousel.moving(now)
            || self.drawn != Some(self.anim.frame(now));
        if self.frame_pending || self.error.is_some() || self.scene.is_none() || !needed {
            return;
        }
        if let Err(e) = self.draw(now) {
            self.error = Some(e);
        }
    }

    /// A label of `size` logical px, drawn by `paint`.
    fn label(&self, size: (f32, f32), paint: impl FnOnce(&mut Cx)) -> Result<Image> {
        let scale = self.scale as f32;
        let px = |v: f32| ((v * scale).ceil() as u32).max(1);
        let mut pixmap = Pixmap::new(px(size.0), px(size.1)).context("a label has no size")?;
        paint(&mut Cx {
            pixmap: &mut pixmap,
            scale,
            palette: self.palette,
            accents: self.accents,
            font: crate::theme::font(),
        });
        self.scene
            .as_ref()
            .context("nothing to draw on")?
            .label(&pixmap)
    }

    /// One line of text as a label just wide enough, at most `max`.
    fn line(&self, text: &str, max: f32, c: [f32; 3], a: f32) -> Result<Image> {
        let h = 20.0;
        self.label((max, h), |cx| {
            let text = cx.fit(text, LABEL, max);
            let r = Rect {
                x: 0.0,
                y: 0.0,
                w: max,
                h,
            };
            cx.text(&text, r, Align::Left, 0.0, c, a);
        })
    }

    fn make_labels(&mut self) -> Result<()> {
        let (w, _) = self.sizef();
        let text = self.accents.text;
        if self.labels.is_none() {
            let top = format!("WALLPAPER // {}", self.output);
            let empty = self.files.is_empty().then(|| {
                let line = format!("NO IMAGES // {}", self.dir.display());
                self.line(&line, w - 48.0, text, 0.6)
            });
            self.labels = Some(Labels {
                top: self.line(&top, 400.0, text, 0.6)?,
                hint: self.line(HINT, w - 48.0, text, 0.4)?,
                broken: self.line("UNREADABLE", 100.0, self.accents.rec, 1.0)?,
                empty: empty.transpose()?,
                panel: None,
            });
        }
        if self.files.is_empty() || self.labels.as_ref().is_some_and(|l| l.panel.is_some()) {
            return Ok(());
        }
        let i = self.carousel.index();
        let name = self.files[i]
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let count = format!("{}/{}", i + 1, self.files.len());
        let size = panel_rect(self.sizef());
        let panel = self.label((size.w, size.h), |cx| {
            let all = Rect {
                x: 0.0,
                y: 0.0,
                ..size
            };
            let (base, rec) = (cx.palette.base, cx.accents.rec);
            cx.fill(all, base, 1.0);
            cx.border(all, text, 0.3);
            let row = Rect { h: 40.0, ..all };
            match &self.refused {
                Some(e) => {
                    let e = cx.fit(&format!("ERROR // {e}"), LABEL, row.w - 24.0);
                    cx.text(&e, row, Align::Left, 12.0, rec, 1.0);
                }
                None => {
                    let used = cx.measure(&count, LABEL) + 36.0;
                    let name = cx.fit(&name, LABEL, row.w - used);
                    cx.text(&name, row, Align::Left, 12.0, text, 1.0);
                    cx.text(&count, row, Align::Right, 12.0, text, 0.55);
                }
            }
            for (b, (r, label)) in buttons(size.w)
                .into_iter()
                .zip(["THIS SCREEN", "ALL SCREENS"])
                .enumerate()
            {
                let lit = self.hovered == Some(b);
                if lit {
                    cx.fill(r, text, 0.9);
                }
                cx.border(r, text, 0.4);
                cx.text(
                    label,
                    r,
                    Align::Centre,
                    0.0,
                    if lit { base } else { text },
                    1.0,
                );
            }
        })?;
        if let Some(labels) = &mut self.labels {
            labels.panel = Some(panel);
        }
        Ok(())
    }

    fn quads(&self, now: Instant) -> Vec<Quad> {
        let (w, h) = self.sizef();
        let k = self.scale as f32;
        let text = self.accents.text;
        let base = self.palette.base;
        let px = |r: Rect| Rect {
            x: r.x * k,
            y: r.y * k,
            w: r.w * k,
            h: r.h * k,
        };
        let colour = |r: Rect, c: [f32; 3], alpha: f32| Quad {
            rect: px(r),
            fill: Fill::Colour(c),
            alpha,
        };
        // Labels keep their own size, on whole pixels.
        let label = |image: Image, x: f32, y: f32, alpha: f32| Quad {
            rect: Rect {
                x: (x * k).round(),
                y: (y * k).round(),
                w: image.size.0 as f32,
                h: image.size.1 as f32,
            },
            fill: Fill::Picture(image),
            alpha,
        };
        let mut quads = vec![colour(
            Rect {
                x: 0.0,
                y: 0.0,
                w,
                h,
            },
            base,
            BACKDROP,
        )];
        for slot in self.carousel.slots((w, h), now) {
            // Pictures further back must not shine through.
            let solid = (slot.alpha * 4.0).min(1.0);
            let line = if slot.centre { 2.0 } else { 1.0 };
            let frame = Rect {
                x: slot.rect.x - line,
                y: slot.rect.y - line,
                w: slot.rect.w + 2.0 * line,
                h: slot.rect.h + 2.0 * line,
            };
            quads.push(colour(frame, base, solid));
            let edge = if slot.centre { 1.0 } else { 0.3 * slot.alpha };
            quads.push(colour(frame, text, edge));
            quads.push(colour(slot.rect, base, solid));
            match self.previews.get(&slot.index) {
                Some(Preview::Ready(image)) => quads.push(Quad {
                    rect: px(slot.rect),
                    fill: Fill::Picture(*image),
                    alpha: slot.alpha,
                }),
                Some(Preview::Broken) => {
                    if let Some(l) = &self.labels {
                        let (x, y) = (
                            slot.rect.x + (slot.rect.w - 84.0) / 2.0,
                            slot.rect.y + slot.rect.h / 2.0 - 10.0,
                        );
                        quads.push(label(l.broken, x, y, slot.alpha));
                    }
                }
                None => {}
            }
        }
        if let Some(l) = &self.labels {
            quads.push(label(l.top, 24.0, 22.0, 1.0));
            quads.push(label(l.hint, 24.0, h - 36.0, 1.0));
            if let Some(empty) = l.empty {
                quads.push(label(empty, 24.0, h / 2.0, 1.0));
            }
            if let Some(panel) = l.panel {
                let r = panel_rect((w, h));
                quads.push(label(panel, r.x, r.y, 1.0));
            }
        }
        quads
    }

    fn draw(&mut self, now: Instant) -> Result<()> {
        self.make_labels()?;
        let scene = self.scene.as_ref().context("nothing to draw on")?;
        for (i, img) in std::mem::take(&mut self.waiting) {
            let image = scene.picture(&img)?;
            if let Some(Preview::Ready(old)) = self.previews.insert(i, Preview::Ready(image)) {
                scene.delete(old);
            }
        }
        let frame = self.anim.frame(now);
        let t = (self.anim.t(now) / DURATION).clamp(0.0, 1.0);
        let fade = if self.anim.opening { t } else { 1.0 - t };
        let surface = self.layer.wl_surface();
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        scene.draw(
            &self.quads(now),
            buffer_block(frame.0, self.scale as f32),
            fade,
        )?;
        if self.drawn.is_none() {
            tracing::info!("wallpaper picker up after {:?}", self.started.elapsed());
        }
        self.frame_pending = true;
        self.drawn = Some(frame);
        self.gliding = self.carousel.moving(now);
        self.dirty = false;
        Ok(())
    }

    pub fn key(&mut self, key: Keysym) {
        if let Some(act) = key_act(key, self.shift) {
            self.act(act);
            self.kick();
        }
    }

    pub fn modifiers(&mut self, m: Modifiers) {
        self.shift = m.shift;
    }

    pub fn pointer(&mut self, events: &[PointerEvent], cursor: Option<&WpCursorShapeDeviceV1>) {
        for event in events {
            if !self.is(&event.surface) {
                continue;
            }
            let p = (event.position.0 as f32, event.position.1 as f32);
            let size = self.sizef();
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    if let Some(cursor) = cursor {
                        cursor.set_shape(serial, Shape::Default);
                    }
                }
                PointerEventKind::Motion { .. } => {
                    let over = button_at(size, p);
                    if over != self.hovered {
                        self.hovered = over;
                        self.drop_panel();
                    }
                }
                PointerEventKind::Press {
                    button: BTN_LEFT, ..
                } => {
                    if let Some(b) = button_at(size, p) {
                        self.act(Act::Apply { all: b == 1 });
                    } else if !panel_rect(size).contains(p) {
                        match self.carousel.hit(size, Instant::now(), p) {
                            Some(0) => self.act(Act::Apply { all: true }),
                            Some(by) => self.act(Act::Step(by)),
                            None => {}
                        }
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    // Down goes on, up goes back.
                    self.wheel -=
                        crate::zoom::view::scroll_steps(vertical.value120, vertical.absolute);
                    let whole = self.wheel.trunc();
                    self.wheel -= whole;
                    if whole != 0.0 {
                        self.act(Act::Step(whole as i64));
                    }
                }
                _ => {}
            }
        }
        self.kick();
    }
}

impl Drop for Chooser {
    fn drop(&mut self) {
        // EGL first, then the viewport, then (field drop) the layer surface.
        self.scene = None;
        self.viewport.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(key_act(Keysym::Escape, false), Some(Act::Close));
        assert_eq!(key_act(Keysym::Left, false), Some(Act::Step(-1)));
        assert_eq!(key_act(Keysym::Down, false), Some(Act::Step(1)));
        for key in [Keysym::Return, Keysym::KP_Enter, Keysym::space] {
            assert_eq!(key_act(key, false), Some(Act::Apply { all: true }));
            assert_eq!(key_act(key, true), Some(Act::Apply { all: false }));
        }
        assert_eq!(key_act(Keysym::a, false), None);
    }

    #[test]
    fn buttons_are_in_the_panel() {
        for size in [(1366.0, 768.0), (1920.0, 1080.0), (400.0, 700.0)] {
            let r = panel_rect(size);
            assert!(r.x >= 0.0 && r.x + r.w <= size.0);
            for (i, b) in buttons(r.w).into_iter().enumerate() {
                assert!(b.x + b.w <= r.w && b.y + b.h <= r.h);
                let p = (r.x + b.x + b.w / 2.0, r.y + b.y + b.h / 2.0);
                assert_eq!(button_at(size, p), Some(i));
            }
            assert_eq!(button_at(size, (r.x + 5.0, r.y + 5.0)), None);
        }
    }

    #[test]
    fn a_second_run_closes_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let first = claim(dir.path()).unwrap().expect("nothing is open");
        assert!(first.1.accept().is_err(), "nobody asked yet");
        assert!(claim(dir.path()).unwrap().is_none());
        assert!(first.1.accept().is_ok(), "the first one hears it");
        // A crashed run's socket is no obstacle.
        drop(first);
        assert!(claim(dir.path()).unwrap().is_some());
    }
}
