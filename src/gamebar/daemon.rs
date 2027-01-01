//! The `valw gamebar` daemon and its client side.
//!
//! The daemon owns the recording engine and answers line-JSON requests on
//! `$XDG_RUNTIME_DIR/valw/gamebar.sock`. `watch` connections get a
//! `StatusJson` line now and whenever it changes, including once a second
//! while recording (`recording_secs` ticks), so clients never compute time.

use std::cell::Cell;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use smithay_client_toolkit::reexports::calloop::{
    self, EventLoop, EventSource, Interest, LoopHandle, LoopSignal, Mode, Poll, PostAction,
    Readiness, RegistrationToken, Token, TokenFactory,
    channel::{self, Channel, Event as ChannelEvent},
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use wayland_client::{Connection, DispatchError, EventQueue, QueueHandle};

use super::engine::{Cmd, Deps, Driver, Status};
use super::gamma;
use super::media;
use super::panel::{self, Panel, gl::Gles, layout::Action};
use super::proto::{self, GammaAction, Reply, Request, StatusJson};
use super::state;
use crate::config;
use crate::lock::Lock;
use crate::wayland::{GammaEvent, State, Wayland};
use wayland_client::protocol::wl_output::WlOutput;
use wayland_protocols_wlr::gamma_control::v1::client::zwlr_gamma_control_v1::ZwlrGammaControlV1;

/// How long a client tries to reach the daemon.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
/// How long a client waits for an answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const NOT_RUNNING: &str = "valw gamebar is not running";
const ENGINE_GONE: &str = "the recording engine stopped";
const GAMMA_UNAVAILABLE: &str = "gamma control is not available";
/// A client sending this much without a newline is dropped.
const MAX_LINE: usize = 64 * 1024;

pub struct Opts {
    /// Holds the lock and the `valw/` socket dir.
    pub runtime: PathBuf,
    pub state_path: PathBuf,
    pub cfg: config::Gamebar,
    pub sound: config::Sound,
    /// `None`: the real gpu-screen-recorder and niri.
    pub deps: Option<Deps>,
    /// Quit on SIGTERM/SIGINT/SIGHUP (the real daemon; not in tests).
    pub signals: bool,
    /// How to reach the compositor. The daemon connects at start (and
    /// fails without one) and stops when the compositor goes away. `None`
    /// (tests): headless, `toggle` only flips the `panel` flag.
    pub wayland: Option<fn() -> Result<Wayland>>,
}

/// `valw gamebar`: runs until killed.
pub fn run_daemon() -> Result<()> {
    let config = config::load(&config::default_path())?;
    // Nothing sends on it; signals stop the real daemon.
    let (_never, quit) = channel::channel();
    run_daemon_with(
        Opts {
            runtime: proto::runtime_dir(),
            state_path: state::default_path(),
            cfg: config.gamebar,
            sound: config.sound,
            deps: None,
            signals: true,
            wayland: Some(Wayland::connect),
        },
        quit,
    )
}

struct Daemon {
    driver: Driver,
    /// The latest status the engine sent.
    status: Status,
    /// The panel is shown (or opening); false while it dissolves away.
    panel_open: bool,
    /// No compositor (tests).
    headless: bool,
    /// The compositor connection, made at start; `None` once it is gone.
    wl: Option<Wl>,
    /// Stops the loop.
    stop: LoopSignal,
    clip_root: PathBuf,
    watchers: Vec<(u64, UnixStream)>,
    /// The last line the watchers got.
    sent: Option<StatusJson>,
    handle: LoopHandle<'static, Daemon>,
    /// The gamma boost; off at every start.
    gamma: gamma::Ctl,
    /// Started with the first panel; idle while no panel is open.
    media: Option<media::Watcher>,
    media_tx: channel::Sender<media::Event>,
}

/// The daemon with its parts swapped for tests; stops on a message on `quit`.
pub fn run_daemon_with(opts: Opts, quit: Channel<()>) -> Result<()> {
    let _lock = match Lock::acquire(&proto::lock_in(&opts.runtime)) {
        Ok(lock) => lock,
        // Lock's own message names plain valw.
        Err(e) if e.root_cause().to_string() == "valw is already running" => {
            bail!("valw gamebar is already running")
        }
        Err(e) => return Err(e),
    };
    let mut event_loop: EventLoop<'static, Daemon> =
        EventLoop::try_new().context("could not create the event loop")?;
    let handle = event_loop.handle();
    let signal = event_loop.get_signal();
    let fail = |e: &dyn std::fmt::Display| anyhow!("could not set up the gamebar loop: {e}");

    // First, so nothing starts recording without a compositor.
    let wl = match opts.wayland {
        Some(connect) => {
            Some(Wl::connect(connect, &handle).context("could not connect to the compositor")?)
        }
        None => None,
    };

    let socket = proto::socket_in(&opts.runtime);
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    // Safe under the lock: whatever is there is left over from a crash.
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)
        .with_context(|| format!("could not listen on {}", socket.display()))?;
    listener.set_nonblocking(true)?;

    let clip_root = opts.cfg.clip_dir();
    let (status_tx, status_rx) = channel::channel::<Status>();
    let notify = move |s: Status| {
        let _ = status_tx.send(s);
    };
    let driver = match opts.deps {
        Some(deps) => Driver::spawn_with(opts.cfg, opts.sound, opts.state_path, deps, notify),
        None => Driver::spawn(opts.cfg, opts.sound, opts.state_path, notify),
    };
    let status = driver.status().map_err(|e| anyhow!(e))?;
    let gamma = gamma::Ctl::new(status.settings.gamma_level);
    let (media_tx, media_rx) = channel::channel::<media::Event>();
    let mut daemon = Daemon {
        gamma,
        media: None,
        media_tx,
        driver,
        status,
        panel_open: false,
        headless: wl.is_none(),
        wl,
        stop: signal.clone(),
        clip_root,
        watchers: Vec::new(),
        sent: None,
        handle: handle.clone(),
    };

    handle
        .insert_source(status_rx, |event, _, d| {
            if let ChannelEvent::Msg(status) = event {
                d.adopt_gamma_level(status.settings.gamma_level);
                d.status = status;
                d.broadcast();
            }
        })
        .map_err(|e| fail(&e))?;
    handle
        .insert_source(media_rx, |event, _, d| {
            if let (ChannelEvent::Msg(event), Some(p)) = (event, d.panel()) {
                p.set_media(event);
            }
        })
        .map_err(|e| fail(&e))?;
    let stop = signal.clone();
    handle
        .insert_source(quit, move |event, _, _| {
            if let ChannelEvent::Msg(()) = event {
                stop.stop();
            }
        })
        .map_err(|e| fail(&e))?;
    if opts.signals {
        let stop = signal.clone();
        handle
            .insert_source(
                Generic::new(signal_pipe()?, Interest::READ, Mode::Level),
                move |_, _, _| {
                    tracing::info!("gamebar stopping on a signal");
                    stop.stop();
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| fail(&e))?;
    }
    handle
        .insert_source(Timer::from_duration(Duration::from_secs(1)), |_, _, d| {
            d.broadcast();
            TimeoutAction::ToDuration(d.next_tick())
        })
        .map_err(|e| fail(&e))?;
    let mut next_client = 0u64;
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            move |_, listener, d| {
                while let Ok((stream, _)) = listener.accept() {
                    next_client += 1;
                    d.add_client(stream, next_client);
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| fail(&e))?;

    tracing::info!("gamebar listening on {}", socket.display());
    let result = event_loop
        .run(None, &mut daemon, Daemon::sync_panel)
        .context("gamebar event loop failed");
    let _ = std::fs::remove_file(&socket);
    // The panel goes first, not after a running recording has finished.
    daemon.drop_wl();
    // Watchers see the end now, not after the engine has finished a
    // running recording: their streams are shared with the loop's
    // sources, so closing one copy alone would not end them.
    for (_, stream) in daemon.watchers.drain(..) {
        let _ = stream.shutdown(Shutdown::Both);
    }
    // Closes the other clients, then lets the engine finish a running
    // recording.
    drop(event_loop);
    drop(daemon);
    tracing::info!("gamebar done");
    result
}

impl Daemon {
    fn add_client(&mut self, stream: UnixStream, id: u64) {
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let mut buf = Vec::new();
        let inserted = self.handle.insert_source(
            Generic::new(stream, Interest::READ, Mode::Level),
            move |_, stream, d| {
                let mut chunk = [0u8; 4096];
                let mut closed = false;
                loop {
                    let mut reader: &UnixStream = stream;
                    match reader.read(&mut chunk) {
                        Ok(0) => {
                            closed = true;
                            break;
                        }
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => {
                            closed = true;
                            break;
                        }
                    }
                }
                while let Some(end) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=end).collect();
                    match proto::parse_request(&String::from_utf8_lossy(&line)) {
                        Ok(Request::Watch) => d.watch(id, stream),
                        Ok(request) => {
                            let reply = d.handle(request);
                            let mut writer: &UnixStream = stream;
                            let _ = writer.write_all(proto::encode(&reply).as_bytes());
                        }
                        Err(e) => {
                            let reply = Reply {
                                ok: false,
                                error: Some(e),
                                status: None,
                            };
                            let mut writer: &UnixStream = stream;
                            let _ = writer.write_all(proto::encode(&reply).as_bytes());
                        }
                    }
                }
                if closed || buf.len() > MAX_LINE {
                    d.watchers.retain(|(w, _)| *w != id);
                    return Ok(PostAction::Remove);
                }
                Ok(PostAction::Continue)
            },
        );
        if let Err(e) = inserted {
            tracing::warn!("could not watch a gamebar client: {e}");
        }
    }

    /// A socket request: runs it, then answers with the status after it.
    fn handle(&mut self, request: Request) -> Reply {
        let result = self.run(request);
        // Asked after the command, so the reply already shows its effect.
        let status = self.driver.status().ok().map(|s| {
            self.adopt_gamma_level(s.settings.gamma_level);
            let mut json = StatusJson::new(&s, self.panel_open, Instant::now());
            json.gamma = self.gamma.json();
            json
        });
        let error = match result {
            Err(e) => Some(e),
            Ok(()) if status.is_none() => Some(ENGINE_GONE.to_string()),
            Ok(()) => None,
        };
        Reply {
            ok: error.is_none(),
            error,
            status,
        }
    }

    /// Every request, from the socket or a panel click, goes through here.
    /// It doesn't wait for the engine's new status (that arrives through
    /// the notify channel), so a click never stalls the panel.
    fn run(&mut self, request: Request) -> Result<(), String> {
        let result = match request {
            Request::Toggle => self.toggle(),
            Request::Record => self.driver.send(Cmd::Record),
            Request::Save { seconds } => self.driver.send(Cmd::Save(seconds)),
            Request::Replay { on } => self.replay(on),
            Request::Set { pairs } => self.set(&pairs),
            Request::Gamma { action } => self.gamma(action),
            Request::State | Request::Watch => Ok(()),
        };
        self.broadcast();
        result
    }

    fn panel(&mut self) -> Option<&mut Panel> {
        self.wl.as_mut()?.state.gamebar_panel.as_mut()
    }

    /// Opens the panel, closes it, or turns a closing one around.
    fn toggle(&mut self) -> Result<(), String> {
        if self.headless {
            self.panel_open = !self.panel_open;
            return Ok(());
        }
        // A panel that finished closing is gone, whatever drops it later.
        if self.panel().is_some_and(|p| p.done(Instant::now())) {
            self.drop_panel();
        }
        match self.panel() {
            Some(p) if p.closing() => p.reopen(),
            Some(p) => p.close(),
            None => self.open_panel().map_err(|e| {
                tracing::warn!("could not open the gamebar panel: {e:#}");
                format!("could not open the panel: {e:#}")
            })?,
        }
        self.sync_open();
        Ok(())
    }

    fn open_panel(&mut self) -> Result<()> {
        let status = StatusJson::new(&self.status, true, Instant::now());
        let saved = self.status.settings.cards.clone();
        let wl = self.wl.as_mut().context("the compositor is gone")?;
        // EGL only once the panel is first wanted.
        let gles = match &wl.gles {
            Some(gles) => gles.clone(),
            None => wl.gles.insert(Gles::open(&wl.conn)?).clone(),
        };
        let name = crate::niri::focused_output().unwrap_or_else(|e| {
            tracing::warn!("could not ask niri for the focused output: {e:#}");
            None
        });
        let outputs = wl.state.output_list();
        let output = name
            .and_then(|n| outputs.iter().find(|o| o.geom.name == n))
            .or(outputs.first())
            .context("there is no output to show the panel on")?
            .clone();
        Panel::open(
            &mut wl.state,
            &wl.qh,
            &output,
            status,
            saved,
            &self.clip_root,
            gles,
        )?;
        let tx = &self.media_tx;
        self.media
            .get_or_insert_with(|| {
                let tx = tx.clone();
                media::Watcher::new(move |event| {
                    let _ = tx.send(event);
                })
            })
            .open();
        tracing::info!("gamebar panel open on {}", output.geom.name);
        Ok(())
    }

    fn drop_panel(&mut self) {
        if let Some(wl) = &mut self.wl
            && wl.state.gamebar_panel.take().is_some()
        {
            let _ = wl.conn.flush();
            if let Some(media) = &self.media {
                media.close();
            }
        }
    }

    /// Keeps `panel_open` in step with the panel; when it starts closing,
    /// saves the cards the user moved or toggled.
    fn sync_open(&mut self) {
        let open = self.panel().is_some_and(|p| !p.closing());
        if self.headless || open == self.panel_open {
            return;
        }
        self.panel_open = open;
        if !open {
            let changes = self
                .panel()
                .map(|p| p.ui.take_changes())
                .unwrap_or_default();
            self.save_cards(changes);
        }
        self.broadcast();
    }

    fn save_cards(&mut self, changes: std::collections::BTreeMap<String, state::CardPos>) {
        if changes.is_empty() {
            return;
        }
        // Only the cards: the engine merges them into its own state, so a
        // setting it hasn't reported yet isn't undone.
        if let Err(e) = self.driver.send(Cmd::Cards(changes)) {
            tracing::warn!("could not save the gamebar cards: {e}");
        }
    }

    /// After every loop iteration: runs what panel input asked for, notices
    /// a close, drops a finished panel. A lost compositor stops the daemon
    /// like SIGTERM does (a running recording is finished), so it never
    /// outlives its session.
    fn sync_panel(&mut self) {
        if self.wl.as_ref().is_some_and(|wl| wl.failed.get()) {
            tracing::warn!("lost the compositor; gamebar stopping");
            self.drop_wl();
            self.stop.stop();
            return;
        }
        self.sync_gamma();
        let actions = self
            .panel()
            .map(|p| p.ui.take_pending())
            .unwrap_or_default();
        for action in actions {
            match action {
                Action::Engine(request) => {
                    if let Err(e) = self.run(request) {
                        tracing::info!("gamebar panel: {e}");
                        if let Some(p) = self.panel() {
                            p.flash_error(e);
                        }
                    }
                }
                Action::OpenPath(dir) => panel::open_folder(&dir),
                Action::Media(command) => {
                    if let Some(media) = &self.media {
                        media.run(command);
                    }
                }
            }
        }
        self.sync_open();
        if self.panel().is_some_and(|p| p.done(Instant::now())) {
            self.drop_panel();
            self.sync_open();
        }
    }

    fn drop_wl(&mut self) {
        if let Some(wl) = self.wl.take() {
            let token = wl.token;
            drop(wl);
            self.handle.remove(token);
        }
        self.sync_open();
    }

    fn replay(&mut self, on: Option<bool>) -> Result<(), String> {
        let on = match on {
            Some(on) => on,
            None => !self.driver.status()?.replay,
        };
        self.driver.send(Cmd::Replay(on))
    }

    /// Every pair checked before anything changes; the engine writes the
    /// file atomically.
    fn set(&mut self, pairs: &[String]) -> Result<(), String> {
        let current = self.driver.status()?.settings;
        let next = state::apply_sets(current, pairs).map_err(|e| format!("{e:#}"))?;
        self.driver.send(Cmd::Settings(next))
    }

    fn gamma(&mut self, action: GammaAction) -> Result<(), String> {
        let on = match action {
            GammaAction::Level(tenths) => {
                self.set(&[format!("gamma_level={}", gamma::format_level(tenths))])?;
                let fx = self.gamma.level(tenths);
                self.apply_gamma(fx);
                return Ok(());
            }
            GammaAction::On => true,
            GammaAction::Off => false,
            GammaAction::Toggle => !self.gamma.is_on(),
        };
        if !on {
            let fx = self.gamma.off();
            self.apply_gamma(fx);
            return Ok(());
        }
        let wl = self
            .wl
            .as_ref()
            .filter(|wl| wl.state.gamma_manager.is_some());
        let Some(wl) = wl else {
            return Err(GAMMA_UNAVAILABLE.into());
        };
        let name = crate::niri::focused_output().unwrap_or_else(|e| {
            tracing::warn!("could not ask niri for the focused output: {e:#}");
            None
        });
        let outputs = wl.state.output_list();
        let output = name
            .and_then(|n| outputs.into_iter().find(|o| o.geom.name == n))
            .or_else(|| wl.state.output_list().into_iter().next())
            .ok_or("there is no output for the gamma boost")?;
        let fx = self.gamma.on(output.geom.name);
        self.apply_gamma(fx);
        Ok(())
    }

    /// The saved level changed (a `--set` or the panel): the boost follows.
    fn adopt_gamma_level(&mut self, tenths: u8) {
        if tenths != self.gamma.tenths() {
            let fx = self.gamma.level(tenths);
            self.apply_gamma(fx);
        }
    }

    /// Carries out what the gamma state asks of the compositor.
    fn apply_gamma(&mut self, fx: Vec<gamma::GEffect>) {
        let Some(wl) = &mut self.wl else {
            return;
        };
        for effect in fx {
            match effect {
                gamma::GEffect::Acquire(name) => {
                    let output = wl
                        .state
                        .output_list()
                        .into_iter()
                        .find(|o| o.geom.name == name);
                    if let (Some(manager), Some(output)) = (&wl.state.gamma_manager, output) {
                        let control = manager.get_gamma_control(&output.wl, &wl.qh, ());
                        wl.gamma = Some((control, output.wl));
                    }
                }
                gamma::GEffect::Release => {
                    if let Some((control, _)) = wl.gamma.take() {
                        control.destroy();
                    }
                }
                gamma::GEffect::Send { size, tenths } => {
                    if let Some((control, _)) = &wl.gamma
                        && let Err(e) = send_ramp(control, size, tenths)
                    {
                        tracing::warn!("could not set the gamma: {e:#}");
                    }
                }
            }
        }
        let _ = wl.conn.flush();
    }

    /// Feeds the compositor's gamma events to the gamma state.
    fn sync_gamma(&mut self) {
        let Some(wl) = &mut self.wl else {
            return;
        };
        if wl.state.gamma_events.is_empty() {
            return;
        }
        let held = wl.gamma.as_ref().map(|(_, output)| output.clone());
        let events = std::mem::take(&mut wl.state.gamma_events);
        let mut fx = Vec::new();
        for event in events {
            fx.extend(match event {
                GammaEvent::Size(n) => self.gamma.size(n),
                GammaEvent::Failed => {
                    tracing::warn!("gamma is busy (night light on?)");
                    self.gamma.failed()
                }
                GammaEvent::OutputGone(output) if held.as_ref() == Some(&output) => {
                    let name = self.gamma.json().output.unwrap_or_default();
                    self.gamma.output_gone(&name)
                }
                GammaEvent::OutputGone(_) => Vec::new(),
            });
        }
        self.apply_gamma(fx);
        self.broadcast();
    }

    fn current(&self) -> StatusJson {
        let mut json = StatusJson::new(&self.status, self.panel_open, Instant::now());
        json.gamma = self.gamma.json();
        json
    }

    fn watch(&mut self, id: u64, stream: &UnixStream) {
        // Others first, so `sent` stays what every watcher has.
        self.broadcast();
        let Ok(mut clone) = stream.try_clone() else {
            return;
        };
        if clone
            .write_all(proto::encode(&self.current()).as_bytes())
            .is_ok()
        {
            self.watchers.push((id, clone));
        }
    }

    /// Sends the status to every watcher if it changed since the last line.
    fn broadcast(&mut self) {
        let now = self.current();
        if let Some(p) = self.panel() {
            p.set_status(now.clone());
        }
        if self.sent.as_ref() == Some(&now) {
            return;
        }
        let line = proto::encode(&now);
        self.watchers.retain(|(_, stream)| {
            let mut writer: &UnixStream = stream;
            let ok = writer.write_all(line.as_bytes()).is_ok();
            if !ok {
                // A watcher that can't keep up is closed, not left stale.
                let _ = stream.shutdown(Shutdown::Both);
            }
            ok
        });
        self.sent = Some(now);
    }

    /// While recording: just after the next whole second, so
    /// `recording_secs` ticks on time.
    fn next_tick(&self) -> Duration {
        match self.status.recording {
            Some(since) => {
                let ms = since.elapsed().as_millis() as u64 % 1000;
                Duration::from_millis(1000 - ms + 5)
            }
            None => Duration::from_secs(1),
        }
    }
}

/// The daemon's compositor connection, for the panel.
struct Wl {
    // Dropped first: the panel goes before EGL and the connection.
    state: State,
    /// Opened with the first panel.
    gles: Option<Rc<Gles>>,
    conn: Connection,
    qh: QueueHandle<State>,
    token: RegistrationToken,
    /// The connection broke (the compositor is gone); the daemon stops.
    failed: Rc<Cell<bool>>,
    /// The gamma control while the boost is on, and its output.
    gamma: Option<(ZwlrGammaControlV1, WlOutput)>,
}

/// Writes the ramp for `tenths` to a memfd and hands it to the compositor.
fn send_ramp(control: &ZwlrGammaControlV1, size: u32, tenths: u8) -> Result<()> {
    use std::io::Write;
    use std::os::fd::AsFd;
    let fd = rustix::fs::memfd_create("valw-gamma", rustix::fs::MemfdFlags::CLOEXEC)
        .context("could not create the gamma memfd")?;
    let bytes: Vec<u8> = gamma::ramp(size, tenths)
        .iter()
        .flat_map(|v| v.to_ne_bytes())
        .collect();
    let mut file = std::fs::File::from(fd);
    file.write_all(&bytes)
        .context("could not write the gamma ramp")?;
    std::io::Seek::rewind(&mut file).context("could not rewind the gamma memfd")?;
    control.set_gamma(file.as_fd());
    Ok(())
}

impl Wl {
    fn connect(
        connect: fn() -> Result<Wayland>,
        handle: &LoopHandle<'static, Daemon>,
    ) -> Result<Wl> {
        let Wayland {
            conn, queue, state, ..
        } = connect()?;
        let qh = queue.handle();
        let failed = Rc::new(Cell::new(false));
        let source = Guarded {
            inner: WaylandSource::new(conn.clone(), queue),
            failed: failed.clone(),
        };
        let token = handle
            .insert_source(source, |_, queue, d: &mut Daemon| match &mut d.wl {
                Some(wl) => queue.dispatch_pending(&mut wl.state),
                None => Ok(0),
            })
            .map_err(|e| anyhow!("could not watch the Wayland socket: {e}"))?;
        Ok(Wl {
            state,
            gles: None,
            conn,
            qh,
            token,
            failed,
            gamma: None,
        })
    }
}

/// A Wayland source whose errors (the compositor went away) don't fail the
/// daemon's loop: it goes quiet and sets `failed`, and the daemon then
/// stops in order.
struct Guarded {
    inner: WaylandSource<State>,
    failed: Rc<Cell<bool>>,
}

impl Guarded {
    fn fail(&self, e: impl std::fmt::Display) {
        if !self.failed.replace(true) {
            tracing::warn!("Wayland connection failed: {e}");
        }
    }
}

impl EventSource for Guarded {
    type Event = ();
    type Metadata = EventQueue<State>;
    type Ret = Result<usize, DispatchError>;
    type Error = calloop::Error;

    const NEEDS_EXTRA_LIFECYCLE_EVENTS: bool = true;

    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        if self.failed.get() {
            return Ok(PostAction::Disable);
        }
        self.inner
            .process_events(readiness, token, callback)
            .or_else(|e| {
                self.fail(e);
                Ok(PostAction::Disable)
            })
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.inner.register(poll, factory)
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.inner.reregister(poll, factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.inner.unregister(poll)
    }

    fn before_sleep(&mut self) -> calloop::Result<Option<(Readiness, Token)>> {
        if self.failed.get() {
            return Ok(None);
        }
        self.inner.before_sleep().or_else(|e| {
            self.fail(e);
            Ok(None)
        })
    }

    fn before_handle_events(&mut self, events: calloop::EventIterator<'_>) {
        if !self.failed.get() {
            self.inner.before_handle_events(events);
        }
    }
}

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    let fd = SIGNAL_PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; the fd lives for the process.
        unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) };
    }
}

/// A pipe that turns readable on SIGTERM, SIGINT or SIGHUP, so the loop can
/// stop and the engine can finish a running recording.
fn signal_pipe() -> Result<OwnedFd> {
    use rustix::pipe::{PipeFlags, pipe_with};
    let (read, write) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)
        .context("could not create the signal pipe")?;
    SIGNAL_PIPE.store(write.into_raw_fd(), Ordering::Relaxed);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only calls write(2).
        unsafe {
            libc::signal(
                sig,
                on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            )
        };
    }
    Ok(read)
}

/// Sends one request to the running daemon.
pub fn client(request: &Request) -> Result<Reply> {
    client_at(&proto::socket_path(), request)
}

/// Prints nothing itself: `on_status` gets each line; returning false stops.
/// Ends with `Ok` when the daemon goes away.
pub fn watch(on_status: impl FnMut(StatusJson) -> bool) -> Result<()> {
    watch_at(&proto::socket_path(), on_status)
}

/// Connects within `CONNECT_TIMEOUT`, or the daemon counts as not running.
fn connect(socket: &Path) -> Result<UnixStream> {
    // connect(2) on a Unix socket can block when the daemon's backlog is
    // full, so it runs on a thread that may be left behind.
    let (tx, rx) = std::sync::mpsc::channel();
    let path = socket.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(UnixStream::connect(path));
    });
    let stream = match rx.recv_timeout(CONNECT_TIMEOUT) {
        Ok(Ok(stream)) => stream,
        _ => bail!(NOT_RUNNING),
    };
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    Ok(stream)
}

pub fn client_at(socket: &Path, request: &Request) -> Result<Reply> {
    let mut stream = connect(socket)?;
    stream
        .write_all(proto::encode(request).as_bytes())
        .map_err(|_| anyhow!(NOT_RUNNING))?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    let mut line = String::new();
    BufReader::new(&stream)
        .read_line(&mut line)
        .context("valw gamebar did not answer")?;
    if line.is_empty() {
        bail!("valw gamebar closed the connection");
    }
    serde_json::from_str(&line).context("bad reply from valw gamebar")
}

/// The status from a reply, or its error.
pub fn check(reply: Reply) -> Result<StatusJson> {
    match reply {
        Reply {
            ok: true,
            status: Some(status),
            ..
        } => Ok(status),
        Reply { error, .. } => Err(anyhow!(
            error.unwrap_or_else(|| "valw gamebar sent no status".into())
        )),
    }
}

pub fn watch_at(socket: &Path, mut on_status: impl FnMut(StatusJson) -> bool) -> Result<()> {
    let mut stream = connect(socket)?;
    stream
        .write_all(proto::encode(&Request::Watch).as_bytes())
        .map_err(|_| anyhow!(NOT_RUNNING))?;
    for line in BufReader::new(stream).lines() {
        let line = match line {
            Ok(line) => line,
            Err(e) if e.kind() == ErrorKind::ConnectionReset => break,
            Err(e) => return Err(e).context("could not read from valw gamebar"),
        };
        let status: StatusJson =
            serde_json::from_str(&line).context("bad status from valw gamebar")?;
        if !on_status(status) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use smithay_client_toolkit::reexports::calloop::channel::{self, Sender};

    use super::*;
    use crate::gamebar::fake_gsr::ThreadLauncher;
    use crate::gamebar::proto;
    use crate::gamebar::state;

    struct Rig {
        dir: tempfile::TempDir,
        quit: Sender<()>,
        thread: Option<JoinHandle<Result<()>>>,
    }

    fn opts(dir: &Path) -> Opts {
        let launcher = ThreadLauncher::default();
        Opts {
            runtime: dir.join("run"),
            state_path: dir.join("state/gamebar.toml"),
            cfg: config::Gamebar {
                clip_dir: dir.join("clips").to_string_lossy().into_owned(),
                ..Default::default()
            },
            sound: config::Sound {
                enabled: false,
                ..Default::default()
            },
            deps: Some(Deps {
                launcher: Box::new(launcher),
                focused: || (Some("Game".into()), None),
                output: || Some("HDMI-A-1".into()),
                socket: dir.join("run/valw/gsr.sock"),
            }),
            signals: false,
            wayland: None,
        }
    }

    fn start(dir: tempfile::TempDir) -> Rig {
        std::fs::create_dir_all(dir.path().join("run")).unwrap();
        let o = opts(dir.path());
        start_with(dir, o)
    }

    fn start_with(dir: tempfile::TempDir, o: Opts) -> Rig {
        let (quit, rx) = channel::channel();
        let thread = std::thread::spawn(move || run_daemon_with(o, rx));
        let rig = Rig {
            dir,
            quit,
            thread: Some(thread),
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while client_at(&rig.socket(), &Request::State).is_err() {
            assert!(Instant::now() < deadline, "daemon did not come up");
            std::thread::sleep(Duration::from_millis(10));
        }
        rig
    }

    impl Rig {
        fn socket(&self) -> PathBuf {
            proto::socket_in(&self.dir.path().join("run"))
        }

        fn ask(&self, req: Request) -> Reply {
            client_at(&self.socket(), &req).unwrap()
        }

        fn stop(mut self) -> Result<()> {
            self.quit.send(()).unwrap();
            self.thread.take().unwrap().join().unwrap()
        }
    }

    #[test]
    fn client_without_daemon_fails_fast() {
        let dir = tempfile::tempdir().unwrap();
        let t = Instant::now();
        let err = client_at(&proto::socket_in(dir.path()), &Request::State).unwrap_err();
        assert!(t.elapsed() < Duration::from_millis(500));
        assert_eq!(err.to_string(), "valw gamebar is not running");
    }

    #[test]
    fn stale_socket_is_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let socket = proto::socket_in(dir.path());
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let err = client_at(&socket, &Request::Record).unwrap_err();
        assert_eq!(err.to_string(), "valw gamebar is not running");
    }

    #[test]
    fn gamma_without_compositor_errors() {
        let rig = start(tempfile::tempdir().unwrap());
        for action in [GammaAction::On, GammaAction::Toggle] {
            let reply = rig.ask(Request::Gamma { action });
            assert!(!reply.ok, "{action:?}");
            assert_eq!(reply.error.as_deref(), Some(GAMMA_UNAVAILABLE));
        }
        // Off has nothing to undo.
        assert!(
            rig.ask(Request::Gamma {
                action: GammaAction::Off
            })
            .ok
        );
        // The level is a setting: remembered without a compositor.
        let reply = rig.ask(Request::Gamma {
            action: GammaAction::Level(16),
        });
        assert!(reply.ok, "{reply:?}");
        let status = rig.ask(Request::State).status.unwrap();
        assert_eq!(status.gamma.level, 1.6);
        assert!(!status.gamma.on);
        let path = rig.dir.path().join("state/gamebar.toml");
        assert_eq!(state::load(&path).gamma_level, 16);
    }

    #[test]
    fn set_gamma_level_reaches_the_gamma_state() {
        let rig = start(tempfile::tempdir().unwrap());
        let socket = rig.socket();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || watch_at(&socket, |s| tx.send(s).is_ok()));
        assert_eq!(
            lines
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .gamma
                .level,
            1.4
        );
        assert!(
            rig.ask(Request::Set {
                pairs: vec!["gamma_level=1.8".into()],
            })
            .ok
        );
        // Watchers (the panel and the bar) see the new level.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = lines.recv_timeout(left).expect("the new level never came");
            if line.gamma.level == 1.8 {
                break;
            }
        }
        rig.stop().unwrap();
    }

    #[test]
    fn daemon_state_and_set() {
        let rig = start(tempfile::tempdir().unwrap());
        let reply = rig.ask(Request::State);
        assert!(reply.ok);
        assert_eq!(reply.status.unwrap().replay_seconds, 30);

        let reply = rig.ask(Request::Set {
            pairs: vec!["replay_seconds=60".into()],
        });
        assert!(reply.ok, "{reply:?}");
        assert_eq!(rig.ask(Request::State).status.unwrap().replay_seconds, 60);
        let path = rig.dir.path().join("state/gamebar.toml");
        assert_eq!(state::load(&path).replay_seconds, 60);

        // All or nothing: one bad pair changes nothing.
        let reply = rig.ask(Request::Set {
            pairs: vec!["mic=true".into(), "nope=1".into()],
        });
        assert!(!reply.ok);
        assert!(reply.error.unwrap().contains("nope"));
        assert!(!rig.ask(Request::State).status.unwrap().mic);
        rig.stop().unwrap();
    }

    #[test]
    fn save_when_replay_off_exits_1() {
        let rig = start(tempfile::tempdir().unwrap());
        let reply = rig.ask(Request::Save { seconds: None });
        assert!(!reply.ok);
        assert_eq!(reply.error.as_deref(), Some("replay is off"));
        // The CLI turns that into an error (exit 1).
        let err = check(reply).unwrap_err();
        assert_eq!(err.to_string(), "replay is off");
        rig.stop().unwrap();
    }

    #[test]
    fn second_daemon_refused() {
        let rig = start(tempfile::tempdir().unwrap());
        let (_quit, rx) = channel::channel();
        let err = run_daemon_with(opts(rig.dir.path()), rx).unwrap_err();
        assert_eq!(err.to_string(), "valw gamebar is already running");
        // The first one still answers.
        assert!(rig.ask(Request::State).ok);
        rig.stop().unwrap();
    }

    #[test]
    fn toggle_flips_panel() {
        let rig = start(tempfile::tempdir().unwrap());
        assert!(!rig.ask(Request::State).status.unwrap().panel);
        assert!(rig.ask(Request::Toggle).status.unwrap().panel);
        assert!(rig.ask(Request::State).status.unwrap().panel);
        assert!(!rig.ask(Request::Toggle).status.unwrap().panel);
        rig.stop().unwrap();
    }

    #[test]
    fn no_compositor_no_daemon() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("run")).unwrap();
        let mut st = state::defaults();
        st.replay = true;
        state::save(&dir.path().join("state/gamebar.toml"), &st).unwrap();
        let mut o = opts(dir.path());
        let launcher = ThreadLauncher::default();
        let launched = launcher.launched.clone();
        o.deps.as_mut().unwrap().launcher = Box::new(launcher);
        o.wayland = Some(|| anyhow::bail!("no compositor here"));
        let (_quit, rx) = channel::channel();
        let err = format!("{:#}", run_daemon_with(o, rx).unwrap_err());
        assert!(err.contains("no compositor here"), "{err}");
        assert!(launched.lock().unwrap().is_empty(), "nothing recorded");
        let socket = proto::socket_in(&dir.path().join("run"));
        assert!(!socket.exists(), "no socket left");
        // The lock is free again.
        let (quit, rx) = channel::channel();
        let o = opts(dir.path());
        let thread = std::thread::spawn(move || run_daemon_with(o, rx));
        let rig = Rig {
            dir,
            quit,
            thread: Some(thread),
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while client_at(&rig.socket(), &Request::State).is_err() {
            assert!(Instant::now() < deadline, "daemon did not come up");
            std::thread::sleep(Duration::from_millis(10));
        }
        rig.stop().unwrap();
    }

    #[test]
    fn watchers_end_before_a_recording_is_finished() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("run")).unwrap();
        let mut o = opts(dir.path());
        o.deps.as_mut().unwrap().launcher = Box::new(ThreadLauncher {
            stop_delay: Some(Duration::from_millis(1500)),
            ..Default::default()
        });
        let rig = start_with(dir, o);
        assert!(rig.ask(Request::Record).ok);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !rig.ask(Request::State).status.unwrap().recording {
            assert!(Instant::now() < deadline, "recording did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        let socket = rig.socket();
        let (tx, lines) = std::sync::mpsc::channel();
        let watcher = std::thread::spawn(move || {
            watch_at(&socket, |s| tx.send(s).is_ok()).unwrap();
            Instant::now()
        });
        lines.recv_timeout(Duration::from_secs(2)).unwrap();
        let clips = rig.dir.path().join("clips/Game");
        let t0 = Instant::now();
        let Rig {
            dir: _dir,
            quit,
            mut thread,
        } = rig;
        quit.send(()).unwrap();
        let ended = watcher.join().unwrap();
        thread.take().unwrap().join().unwrap().unwrap();
        let done = Instant::now();
        assert!(ended - t0 < Duration::from_millis(1000), "watch ended late");
        assert!(
            done - t0 >= Duration::from_millis(1400),
            "stop was not slow"
        );
        assert_eq!(std::fs::read_dir(&clips).map_or(0, |d| d.count()), 1);
    }

    #[test]
    fn replay_toggle_and_record() {
        let rig = start(tempfile::tempdir().unwrap());
        assert!(rig.ask(Request::Replay { on: None }).ok);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !rig.ask(Request::State).status.unwrap().replay {
            assert!(Instant::now() < deadline, "replay did not come up");
            std::thread::sleep(Duration::from_millis(20));
        }
        let path = rig.dir.path().join("state/gamebar.toml");
        assert!(state::load(&path).replay);
        assert!(rig.ask(Request::Record).ok);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !rig.ask(Request::State).status.unwrap().recording {
            assert!(Instant::now() < deadline, "recording did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Locked while recording.
        let reply = rig.ask(Request::Replay { on: Some(false) });
        assert_eq!(reply.error.as_deref(), Some("stop the recording first"));
        assert!(!rig.ask(Request::Replay { on: None }).ok);
        rig.stop().unwrap();
    }

    #[test]
    fn watch_gets_changes_and_ends_with_daemon() {
        let rig = start(tempfile::tempdir().unwrap());
        let socket = rig.socket();
        let (tx, lines) = std::sync::mpsc::channel();
        let watcher = std::thread::spawn(move || watch_at(&socket, |s| tx.send(s).is_ok()));
        let first = lines.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!first.panel);
        rig.ask(Request::Toggle);
        let next = lines.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(next.panel);
        rig.ask(Request::Set {
            pairs: vec!["mic=true".into()],
        });
        let next = lines.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(next.mic);
        rig.stop().unwrap();
        // The daemon went away: the watch ends without an error.
        watcher.join().unwrap().unwrap();
    }

    #[test]
    fn watch_sees_a_command_error_expire() {
        let rig = start(tempfile::tempdir().unwrap());
        let socket = rig.socket();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || watch_at(&socket, |s| tx.send(s).is_ok()));
        assert_eq!(
            lines.recv_timeout(Duration::from_secs(2)).unwrap().error,
            None
        );
        assert!(!rig.ask(Request::Save { seconds: None }).ok);
        let line = lines.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(line.error.as_deref(), Some("replay is off"));
        let line = lines.recv_timeout(Duration::from_secs(8)).unwrap();
        assert_eq!(line.error, None, "pushed when it expires");
        rig.stop().unwrap();
    }

    #[test]
    fn watch_ticks_while_recording() {
        let rig = start(tempfile::tempdir().unwrap());
        let socket = rig.socket();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || watch_at(&socket, |s| tx.send(s).is_ok()));
        // Replay off: a plain recording.
        assert!(rig.ask(Request::Record).ok);
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = lines.recv_timeout(left).expect("no tick while recording");
            if line.recording_secs == Some(1) {
                assert!(line.recording);
                break;
            }
        }
        rig.stop().unwrap();
    }

    #[test]
    fn bad_line_gets_error_reply() {
        use std::io::{BufRead, BufReader, Write};
        let rig = start(tempfile::tempdir().unwrap());
        let mut stream = std::os::unix::net::UnixStream::connect(rig.socket()).unwrap();
        stream.write_all(b"{\"cmd\":\"fly\"}\n").unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let reply: Reply = serde_json::from_str(&line).unwrap();
        assert!(!reply.ok);
        assert!(reply.error.unwrap().starts_with("bad request"));
        rig.stop().unwrap();
    }
}
