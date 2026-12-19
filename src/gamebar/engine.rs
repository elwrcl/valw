//! The recording engine: a pure state machine (`Core`) and the thread that
//! runs gpu-screen-recorder for it (`Driver`).

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::state::{self, CardPos, GamebarState, REPLAY_SECONDS};
use super::{clips, gsr};
use crate::config;
use crate::sound::{self, SoundKind};

#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    /// The replay buffer is actually running.
    pub replay: bool,
    /// When the running recording started.
    pub recording: Option<Instant>,
    pub error: Option<String>,
    pub last_clip: Option<PathBuf>,
    /// The output being captured.
    pub output: Option<String>,
    /// The remembered settings as the engine has them now.
    pub settings: GamebarState,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Replay(bool),
    Record,
    Save(Option<u32>),
    Settings(GamebarState),
    /// Card spots merged into the current state; nothing else changes.
    Cards(BTreeMap<String, CardPos>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildKind {
    Replay,
    Plain,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    StartChild(ChildKind),
    StopChild,
    Request(&'static str, Option<Value>),
    Sound(SoundKind),
    Move { from: PathBuf, game: String },
    Persist(GamebarState),
    RetryIn(Duration),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The child's socket answers. `file` is a plain recording's `-o` file.
    ChildUp {
        output: String,
        file: Option<PathBuf>,
    },
    ChildExited {
        code: Option<i32>,
    },
    /// The child could not be started (or never opened its socket).
    ChildFailed {
        error: String,
    },
    Replied {
        name: &'static str,
        result: Result<Option<String>, String>,
    },
    /// A `Move` finished: `Ok(new path)`, or `Err(path the file stayed at)`.
    Moved(Result<PathBuf, PathBuf>),
    Retry,
}

const LOCKED: &str = "stop the recording first";
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How long a command's error (a refused save, say) stays in the status.
pub const NOTICE_TTL: Duration = Duration::from_secs(5);
/// A retried replay child that stays up this long earns a new retry.
const STABLE_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    On,
    Stopping,
}

struct Rec {
    since: Instant,
    game: String,
    /// A plain recording's file, once its child is up.
    file: Option<PathBuf>,
    phase: Phase,
}

#[derive(Clone, Copy)]
struct Child {
    kind: ChildKind,
    up: bool,
}

pub struct Core {
    state: GamebarState,
    child: Option<Child>,
    rec: Option<Rec>,
    /// Game names of the saves waiting for a reply, oldest first.
    saves: VecDeque<String>,
    retry_pending: bool,
    /// The replay child died and was retried; reset once the retry has
    /// stayed up for `STABLE_AFTER`.
    crashed: bool,
    /// When the replay child's socket answered.
    up_since: Option<Instant>,
    /// Sticky: gsr is down, the retry gave up, a clip could not be moved.
    fault: Option<String>,
    /// A command's error and when it happened; gone after `NOTICE_TTL` or
    /// on the next command that succeeds.
    notice: Option<(String, Instant)>,
    last_clip: Option<PathBuf>,
    output: Option<String>,
}

impl Core {
    pub fn new(state: GamebarState) -> Core {
        Core {
            state,
            child: None,
            rec: None,
            saves: VecDeque::new(),
            retry_pending: false,
            crashed: false,
            up_since: None,
            fault: None,
            notice: None,
            last_clip: None,
            output: None,
        }
    }

    /// Effects to run once at start: the replay, if it was left on.
    pub fn boot(&mut self) -> Vec<Effect> {
        if self.state.replay && self.child.is_none() {
            self.start_replay()
        } else {
            Vec::new()
        }
    }

    pub fn settings(&self) -> &GamebarState {
        &self.state
    }

    /// `now` and `game` (the focused window's folder name) are only used
    /// when a recording starts or a replay is saved.
    pub fn command(
        &mut self,
        cmd: Cmd,
        now: Instant,
        game: impl FnOnce() -> String,
    ) -> Result<Vec<Effect>, String> {
        let result = match cmd {
            Cmd::Replay(on) => self.set_replay(on),
            Cmd::Record => self.record(now, game),
            Cmd::Save(secs) => self.save(secs, game, now),
            Cmd::Settings(s) => self.set_settings(s),
            // Not a user command: the panel saving where its cards are.
            Cmd::Cards(cards) => return self.set_cards(cards),
        };
        if result.is_ok() {
            self.notice = None;
        }
        result
    }

    /// Drops a command error older than `NOTICE_TTL`; true if one went.
    pub fn expire(&mut self, now: Instant) -> bool {
        let old = self
            .notice
            .as_ref()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= NOTICE_TTL);
        if old {
            self.notice = None;
        }
        old
    }

    fn note(&mut self, msg: impl Into<String>, now: Instant) {
        self.notice = Some((msg.into(), now));
    }

    pub fn event(&mut self, ev: Event) -> Vec<Effect> {
        self.event_at(ev, Instant::now())
    }

    pub fn event_at(&mut self, ev: Event, now: Instant) -> Vec<Effect> {
        match ev {
            Event::ChildUp { output, file } => {
                if let Some(child) = &mut self.child {
                    child.up = true;
                    self.output = Some(output);
                    self.fault = None;
                    if child.kind == ChildKind::Replay {
                        self.up_since = Some(now);
                    }
                    if let Some(rec) = &mut self.rec
                        && child.kind == ChildKind::Plain
                        && rec.phase == Phase::Starting
                    {
                        rec.phase = Phase::On;
                        rec.file = file;
                    }
                }
                Vec::new()
            }
            Event::ChildExited { code } => {
                let code = code.map_or("killed by a signal".to_string(), |c| c.to_string());
                self.lost(format!("gpu-screen-recorder stopped (exit {code})"), now)
            }
            Event::ChildFailed { error } => self.lost(error, now),
            Event::Replied { name, result } => self.replied(name, result, now),
            Event::Moved(Ok(path)) => {
                self.last_clip = Some(path);
                self.fault = None;
                self.notice = None;
                Vec::new()
            }
            Event::Moved(Err(path)) => {
                self.fault = Some(format!(
                    "could not move the clip; it is at {}",
                    path.display()
                ));
                self.last_clip = Some(path);
                Vec::new()
            }
            Event::Retry => {
                if !std::mem::take(&mut self.retry_pending)
                    || !self.state.replay
                    || self.child.is_some()
                    || self.rec.is_some()
                {
                    return Vec::new();
                }
                self.child = Some(Child {
                    kind: ChildKind::Replay,
                    up: false,
                });
                vec![Effect::StartChild(ChildKind::Replay)]
            }
        }
    }

    pub fn status(&self) -> Status {
        Status {
            replay: matches!(
                self.child,
                Some(Child {
                    kind: ChildKind::Replay,
                    up: true
                })
            ),
            recording: self
                .rec
                .as_ref()
                .filter(|r| r.phase != Phase::Starting)
                .map(|r| r.since),
            // The newest first: a command's error, then a lasting fault.
            error: self
                .notice
                .as_ref()
                .map(|(msg, _)| msg.clone())
                .or_else(|| self.fault.clone()),
            last_clip: self.last_clip.clone(),
            output: self.output.clone(),
            settings: self.state.clone(),
        }
    }

    /// A recording is starting, running or stopping.
    pub fn recording(&self) -> bool {
        self.rec.is_some()
    }

    /// Effects to finish a running recording before the child is killed.
    pub fn shutdown(&mut self) -> Vec<Effect> {
        let plain = self.kind() == Some(ChildKind::Plain);
        match &mut self.rec {
            Some(rec) if rec.phase == Phase::On => {
                rec.phase = Phase::Stopping;
                let name = if plain {
                    "stop"
                } else {
                    "stop-replay-recording"
                };
                vec![Effect::Request(name, None)]
            }
            _ => Vec::new(),
        }
    }

    fn kind(&self) -> Option<ChildKind> {
        self.child.map(|c| c.kind)
    }

    /// A recording runs, or a plain one is still finishing.
    fn locked(&self) -> bool {
        self.rec.is_some() || self.kind() == Some(ChildKind::Plain)
    }

    fn start_replay(&mut self) -> Vec<Effect> {
        self.crashed = false;
        self.retry_pending = false;
        self.child = Some(Child {
            kind: ChildKind::Replay,
            up: false,
        });
        vec![Effect::StartChild(ChildKind::Replay)]
    }

    fn stop_replay(&mut self) -> Vec<Effect> {
        self.retry_pending = false;
        self.fault = None;
        if self.kind() != Some(ChildKind::Replay) {
            return Vec::new();
        }
        self.child = None;
        self.up_since = None;
        self.output = None;
        self.saves.clear();
        vec![Effect::StopChild]
    }

    fn set_replay(&mut self, on: bool) -> Result<Vec<Effect>, String> {
        if on && self.rec.is_some() && self.kind() == Some(ChildKind::Replay) {
            return Ok(Vec::new());
        }
        if self.locked() {
            return Err(LOCKED.into());
        }
        let mut fx = Vec::new();
        if self.state.replay != on {
            self.state.replay = on;
            fx.push(Effect::Persist(self.state.clone()));
        }
        if !on {
            fx.extend(self.stop_replay());
        } else if self.child.is_none() {
            fx.extend(self.start_replay());
        }
        Ok(fx)
    }

    /// Allowed while recording: only where cards sit, no capture change.
    fn set_cards(&mut self, cards: BTreeMap<String, CardPos>) -> Result<Vec<Effect>, String> {
        let mut next = self.state.clone();
        next.cards.extend(cards);
        if next == self.state {
            return Ok(Vec::new());
        }
        self.state = next.clone();
        Ok(vec![Effect::Persist(next)])
    }

    fn set_settings(&mut self, s: GamebarState) -> Result<Vec<Effect>, String> {
        if !REPLAY_SECONDS.contains(&s.replay_seconds) {
            return Err(format!(
                "replay_seconds must be 10, 30, 60, 120 or 300, not {}",
                s.replay_seconds
            ));
        }
        let old = &self.state;
        let capture = s.replay_seconds != old.replay_seconds
            || s.mic != old.mic
            || s.game_audio != old.game_audio;
        let turn = s.replay != old.replay;
        if self.locked() && (capture || turn) {
            return Err(LOCKED.into());
        }
        let mut fx = Vec::new();
        if s != *old {
            fx.push(Effect::Persist(s.clone()));
        }
        let on = s.replay;
        self.state = s;
        if turn && on {
            if self.child.is_none() {
                fx.extend(self.start_replay());
            }
        } else if turn {
            fx.extend(self.stop_replay());
        } else if capture && self.kind() == Some(ChildKind::Replay) {
            self.child = Some(Child {
                kind: ChildKind::Replay,
                up: false,
            });
            self.up_since = None;
            self.output = None;
            self.saves.clear();
            fx.extend([Effect::StopChild, Effect::StartChild(ChildKind::Replay)]);
        }
        Ok(fx)
    }

    fn record(
        &mut self,
        now: Instant,
        game: impl FnOnce() -> String,
    ) -> Result<Vec<Effect>, String> {
        let plain = self.kind() == Some(ChildKind::Plain);
        if let Some(rec) = &mut self.rec {
            return match rec.phase {
                Phase::Starting => Err("the recording is still starting".into()),
                Phase::Stopping => Err("the recording is already stopping".into()),
                Phase::On => {
                    rec.phase = Phase::Stopping;
                    let name = if plain {
                        "stop"
                    } else {
                        "stop-replay-recording"
                    };
                    Ok(vec![Effect::Request(name, None)])
                }
            };
        }
        let fx = match self.child {
            Some(Child {
                kind: ChildKind::Replay,
                up: true,
            }) => vec![
                Effect::Sound(SoundKind::RecStart),
                Effect::Request("start-replay-recording", None),
            ],
            Some(Child {
                kind: ChildKind::Replay,
                up: false,
            }) => return Err("replay is still starting".into()),
            Some(_) => return Err("the last recording is still finishing".into()),
            None if self.retry_pending => {
                return Err("gpu-screen-recorder is restarting".into());
            }
            None => {
                self.child = Some(Child {
                    kind: ChildKind::Plain,
                    up: false,
                });
                vec![
                    Effect::Sound(SoundKind::RecStart),
                    Effect::StartChild(ChildKind::Plain),
                ]
            }
        };
        self.rec = Some(Rec {
            since: now,
            game: game(),
            file: None,
            phase: Phase::Starting,
        });
        Ok(fx)
    }

    fn save(
        &mut self,
        secs: Option<u32>,
        game: impl FnOnce() -> String,
        now: Instant,
    ) -> Result<Vec<Effect>, String> {
        let refused = match self.child {
            Some(Child {
                kind: ChildKind::Replay,
                up: true,
            }) => None,
            Some(Child {
                kind: ChildKind::Replay,
                up: false,
            }) => Some("replay is still starting"),
            _ => Some("replay is off"),
        };
        if let Some(msg) = refused {
            self.note(msg, now);
            return Err(msg.into());
        }
        let seconds = secs.unwrap_or(self.state.replay_seconds);
        if seconds == 0 {
            return Err("seconds must be at least 1".into());
        }
        self.saves.push_back(game());
        Ok(vec![Effect::Request(
            "save-replay",
            Some(json!({ "seconds": seconds })),
        )])
    }

    /// The child is gone: expected after a plain `stop`, a crash otherwise.
    fn lost(&mut self, error: String, now: Instant) -> Vec<Effect> {
        let Some(child) = self.child.take() else {
            return Vec::new();
        };
        self.output = None;
        // A retry that held for a while has proven itself: the next crash
        // gets a retry of its own.
        if let Some(up) = self.up_since.take()
            && now.saturating_duration_since(up) >= STABLE_AFTER
        {
            self.crashed = false;
        }
        // A plain child exits after `stop`, before or after its reply.
        let stopped = self.rec.as_ref().is_none_or(|r| r.phase == Phase::Stopping);
        if child.kind == ChildKind::Plain && stopped {
            return Vec::new();
        }
        self.rec = None;
        self.saves.clear();
        self.fault = Some(error);
        if child.kind != ChildKind::Replay || !self.state.replay || self.crashed {
            return Vec::new();
        }
        self.crashed = true;
        self.retry_pending = true;
        vec![Effect::RetryIn(RETRY_AFTER)]
    }

    fn replied(
        &mut self,
        name: &str,
        result: Result<Option<String>, String>,
        now: Instant,
    ) -> Vec<Effect> {
        const NO_PATH: &str = "gpu-screen-recorder did not say where the clip is";
        match name {
            "save-replay" => {
                let Some(game) = self.saves.pop_front() else {
                    return Vec::new();
                };
                match result {
                    Ok(Some(from)) => vec![
                        Effect::Move {
                            from: from.into(),
                            game,
                        },
                        Effect::Sound(SoundKind::ClipSaved),
                    ],
                    Ok(None) => {
                        self.note(NO_PATH, now);
                        Vec::new()
                    }
                    Err(e) => {
                        self.note(format!("could not save the replay: {e}"), now);
                        Vec::new()
                    }
                }
            }
            "start-replay-recording" => {
                if let Some(rec) = &mut self.rec
                    && rec.phase == Phase::Starting
                {
                    match result {
                        Ok(_) => rec.phase = Phase::On,
                        Err(e) => {
                            self.rec = None;
                            self.note(format!("could not start the recording: {e}"), now);
                        }
                    }
                }
                Vec::new()
            }
            "stop-replay-recording" | "stop" => {
                if !self
                    .rec
                    .as_ref()
                    .is_some_and(|r| r.phase == Phase::Stopping)
                {
                    return Vec::new();
                }
                let rec = self.rec.take().expect("checked above");
                // A plain recording's file is known: gsr may finish it and
                // exit without a usable reply.
                let from = match result {
                    Ok(Some(from)) => Ok(PathBuf::from(from)),
                    Ok(None) => rec.file.ok_or_else(|| NO_PATH.to_string()),
                    Err(e) => rec
                        .file
                        .inspect(|f| tracing::warn!("stop failed ({e}); taking {}", f.display()))
                        .ok_or_else(|| format!("could not stop the recording: {e}")),
                };
                match from {
                    Ok(from) => vec![
                        Effect::Move {
                            from,
                            game: rec.game,
                        },
                        Effect::Sound(SoundKind::RecStop),
                    ],
                    Err(e) => {
                        self.note(e, now);
                        if self.kind() == Some(ChildKind::Plain) {
                            self.child = None;
                            self.output = None;
                            vec![Effect::StopChild]
                        } else {
                            Vec::new()
                        }
                    }
                }
            }
            _ => Vec::new(),
        }
    }
}

// The driver: one thread that owns the gsr child and runs Core's effects.

/// What the driver takes from the outside world; tests swap these.
pub struct Deps {
    pub launcher: Box<dyn gsr::Launcher>,
    /// The focused window's (title, app_id).
    pub focused: fn() -> (Option<String>, Option<String>),
    /// The focused output's connector name.
    pub output: fn() -> Option<String>,
    /// Where gsr opens its `-ipc` socket.
    pub socket: PathBuf,
}

pub struct Driver {
    tx: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
}

impl Driver {
    pub fn spawn(
        cfg: config::Gamebar,
        sound: config::Sound,
        state_path: PathBuf,
        notify: impl Fn(Status) + Send + 'static,
    ) -> Driver {
        let deps = Deps {
            launcher: Box::new(gsr::CommandLauncher),
            focused: niri_focused,
            output: niri_output,
            socket: crate::lock::default_path()
                .with_file_name("valw")
                .join("gsr.sock"),
        };
        Driver::spawn_with(cfg, sound, state_path, deps, notify)
    }

    pub fn spawn_with(
        cfg: config::Gamebar,
        sound: config::Sound,
        state_path: PathBuf,
        deps: Deps,
        notify: impl Fn(Status) + Send + 'static,
    ) -> Driver {
        let (tx, rx) = mpsc::channel();
        let worker = Worker {
            core: Core::new(state::load(&state_path)),
            root: cfg.clip_dir(),
            cfg,
            sound,
            state_path,
            deps,
            tx: tx.clone(),
            child: None,
            generation: 0,
            retry_at: None,
        };
        let thread = std::thread::Builder::new()
            .name("gamebar-engine".into())
            .spawn(move || worker.run(rx, notify))
            .expect("could not start the gamebar engine thread");
        Driver {
            tx,
            thread: Some(thread),
        }
    }

    /// Returns once the command is accepted or refused; a save or a stop
    /// finishes later and shows up in the status.
    pub fn send(&self, cmd: Cmd) -> Result<(), String> {
        const GONE: &str = "the recording engine stopped";
        let (reply, answer) = mpsc::channel();
        self.tx
            .send(Msg::Cmd(cmd, reply))
            .map_err(|_| GONE.to_string())?;
        answer.recv().map_err(|_| GONE.to_string())?
    }

    /// The status right now, after every command sent before.
    pub fn status(&self) -> Result<Status, String> {
        const GONE: &str = "the recording engine stopped";
        let (reply, answer) = mpsc::channel();
        self.tx
            .send(Msg::Status(reply))
            .map_err(|_| GONE.to_string())?;
        answer.recv().map_err(|_| GONE.to_string())
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn niri_focused() -> (Option<String>, Option<String>) {
    match crate::niri::focused_window() {
        Ok(Some(w)) => (w.title, w.app_id),
        Ok(None) => (None, None),
        Err(e) => {
            tracing::warn!("no focused window from niri: {e:#}");
            (None, None)
        }
    }
}

fn niri_output() -> Option<String> {
    crate::niri::focused_output()
        .inspect_err(|e| tracing::warn!("no focused output from niri: {e:#}"))
        .ok()
        .flatten()
}

enum Msg {
    Cmd(Cmd, Sender<Result<(), String>>),
    Status(Sender<Status>),
    /// From a child's ipc thread, tagged with the child's generation.
    Child(u64, Event),
    Quit,
}

/// How often the child is checked for an exit.
const POLL: Duration = Duration::from_millis(250);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Saving a long replay or finishing a long recording can take a while.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a shutdown waits for a recording to be finished.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// How long gsr gets to exit on SIGINT before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);

struct Running {
    proc: Box<dyn gsr::Proc>,
    requests: Sender<(&'static str, Option<Value>)>,
}

/// Dropping it stops gsr gently and waits until it is gone, so the next
/// child never runs next to it.
impl Drop for Running {
    fn drop(&mut self) {
        gsr::stop(&mut *self.proc, STOP_GRACE);
    }
}

struct Worker {
    core: Core,
    cfg: config::Gamebar,
    sound: config::Sound,
    state_path: PathBuf,
    deps: Deps,
    /// The clip directory.
    root: PathBuf,
    tx: Sender<Msg>,
    child: Option<Running>,
    /// Bumped per launch; events from older children are dropped.
    generation: u64,
    retry_at: Option<Instant>,
}

impl Worker {
    fn run(mut self, rx: Receiver<Msg>, notify: impl Fn(Status)) {
        let fx = self.core.boot();
        self.apply(fx);
        let mut last = self.core.status();
        notify(last.clone());
        loop {
            let wait = self.retry_at.map_or(POLL, |t| {
                t.saturating_duration_since(Instant::now()).min(POLL)
            });
            match rx.recv_timeout(wait) {
                Ok(Msg::Cmd(cmd, reply)) => {
                    let focused = self.deps.focused;
                    let result = self.core.command(cmd, Instant::now(), || {
                        let (title, app_id) = focused();
                        clips::game_name(title.as_deref(), app_id.as_deref())
                    });
                    match result {
                        Ok(fx) => {
                            let _ = reply.send(Ok(()));
                            self.apply(fx);
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                Ok(Msg::Child(generation, ev)) if generation == self.generation => {
                    self.child_event(ev);
                }
                Ok(Msg::Status(reply)) => {
                    let _ = reply.send(self.core.status());
                }
                Ok(Msg::Child(..)) | Err(RecvTimeoutError::Timeout) => {}
                Ok(Msg::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            }
            self.poll();
            self.core.expire(Instant::now());
            if self.retry_at.is_some_and(|t| Instant::now() >= t) {
                self.retry_at = None;
                let fx = self.core.event(Event::Retry);
                self.apply(fx);
            }
            let now = self.core.status();
            if now != last {
                notify(now.clone());
                last = now;
            }
        }
        self.finish(&rx);
        notify(self.core.status());
    }

    /// Stops a running recording so gsr can finish its file, then lets the
    /// child go (stopped on drop).
    fn finish(&mut self, rx: &Receiver<Msg>) {
        let fx = self.core.shutdown();
        if fx.is_empty() {
            return;
        }
        self.apply(fx);
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while self.core.recording() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                tracing::warn!("gpu-screen-recorder did not finish the recording in time");
                break;
            }
            match rx.recv_timeout(left.min(Duration::from_millis(50))) {
                Ok(Msg::Child(generation, ev)) if generation == self.generation => {
                    self.child_event(ev);
                }
                Ok(Msg::Cmd(_, reply)) => {
                    let _ = reply.send(Err("the recording engine is stopping".into()));
                }
                Ok(Msg::Status(reply)) => {
                    let _ = reply.send(self.core.status());
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.poll();
        }
        self.child = None;
    }

    fn child_event(&mut self, ev: Event) {
        if matches!(ev, Event::ChildFailed { .. }) {
            self.child = None;
        }
        let fx = self.core.event(ev);
        self.apply(fx);
    }

    fn poll(&mut self) {
        let Some(child) = &mut self.child else {
            return;
        };
        if let Some(code) = child.proc.try_wait() {
            self.child = None;
            let fx = self.core.event(Event::ChildExited { code });
            self.apply(fx);
        }
    }

    fn apply(&mut self, fx: Vec<Effect>) {
        for effect in fx {
            match effect {
                Effect::StartChild(kind) => self.start(kind),
                Effect::StopChild => self.child = None,
                Effect::Request(name, data) => {
                    let sent = self
                        .child
                        .as_ref()
                        .is_some_and(|c| c.requests.send((name, data)).is_ok());
                    if !sent {
                        let fx = self.core.event(Event::Replied {
                            name,
                            result: Err("gpu-screen-recorder is not running".into()),
                        });
                        self.apply(fx);
                    }
                }
                Effect::Sound(kind) => {
                    // Keep the start sound out of the recording.
                    if let Some(len) = sound::play_kind(kind, &self.sound)
                        && kind == SoundKind::RecStart
                    {
                        std::thread::sleep(len);
                    }
                }
                Effect::Move { from, game } => {
                    let moved = move_clip(&self.root, &from, &game);
                    let fx = self.core.event(Event::Moved(moved));
                    self.apply(fx);
                }
                Effect::Persist(st) => {
                    if let Err(e) = state::save(&self.state_path, &st) {
                        tracing::warn!("could not remember the gamebar state: {e:#}");
                    }
                }
                Effect::RetryIn(after) => self.retry_at = Some(Instant::now() + after),
            }
        }
    }

    fn start(&mut self, kind: ChildKind) {
        self.child = None;
        if let Err(e) = self.launch(kind) {
            let fx = self.core.event(Event::ChildFailed {
                error: format!("could not start gpu-screen-recorder: {e}"),
            });
            self.apply(fx);
        }
    }

    fn launch(&mut self, kind: ChildKind) -> Result<(), String> {
        let output = (self.deps.output)().ok_or("niri reports no focused output")?;
        let tmp = clips::tmp_dir(&self.root);
        std::fs::create_dir_all(&tmp)
            .map_err(|e| format!("could not create {}: {e}", tmp.display()))?;
        let socket = self.deps.socket.clone();
        if let Some(dir) = socket.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        }
        // A dead socket goes; a recorder still on it is stopped first.
        gsr::clear_socket(&socket).map_err(|e| format!("{e:#}"))?;
        let settings = self.core.settings();
        let spec = gsr::Spec {
            output: output.clone(),
            replay_seconds: (kind == ChildKind::Replay).then_some(settings.replay_seconds),
            game_audio: settings.game_audio,
            mic: settings.mic,
            tmp,
            socket: socket.clone(),
        };
        let args = gsr::args(&spec, &self.cfg);
        let file = (kind == ChildKind::Plain)
            .then(|| args.iter().position(|a| a == "-o"))
            .flatten()
            .and_then(|i| args.get(i + 1))
            .map(PathBuf::from);
        let proc = self
            .deps
            .launcher
            .launch(&args)
            .map_err(|e| e.root_cause().to_string())?;
        self.generation += 1;
        let (requests, queue) = mpsc::channel();
        let (events, generation) = (self.tx.clone(), self.generation);
        std::thread::Builder::new()
            .name("gamebar-gsr-ipc".into())
            .spawn(move || ipc(&socket, output, file, queue, events, generation))
            .map_err(|e| e.to_string())?;
        self.child = Some(Running { proc, requests });
        Ok(())
    }
}

/// Connects to the child's socket, then sends its requests one at a time,
/// posting each reply back to the driver.
fn ipc(
    socket: &Path,
    output: String,
    file: Option<PathBuf>,
    queue: Receiver<(&'static str, Option<Value>)>,
    events: Sender<Msg>,
    generation: u64,
) {
    let send = |ev| events.send(Msg::Child(generation, ev)).is_ok();
    let mut client = match gsr::Client::connect(socket, CONNECT_TIMEOUT) {
        Ok(client) => client,
        Err(e) => {
            send(Event::ChildFailed {
                error: format!("could not start gpu-screen-recorder: {e:#}"),
            });
            return;
        }
    };
    if !send(Event::ChildUp { output, file }) {
        return;
    }
    for (name, data) in queue {
        let result = client
            .request(name, data, REQUEST_TIMEOUT)
            .map_err(|e| format!("{e:#}"));
        if !send(Event::Replied { name, result }) {
            return;
        }
    }
}

/// Moves a finished clip into its game folder: `Ok(new path)`, or
/// `Err(from)` when the file had to stay where it is.
fn move_clip(root: &Path, from: &Path, game: &str) -> Result<PathBuf, PathBuf> {
    let to = clips::clip_path(root, game, &chrono::Local::now());
    let moved = match to.parent() {
        Some(dir) => std::fs::create_dir_all(dir),
        None => Ok(()),
    }
    .and_then(|()| std::fs::rename(from, &to));
    match moved {
        Ok(()) => Ok(to),
        Err(e) => {
            tracing::warn!("could not move {} to {}: {e}", from.display(), to.display());
            Err(from.to_path_buf())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamebar::state::defaults;

    fn cmd(core: &mut Core, c: Cmd) -> Result<Vec<Effect>, String> {
        core.command(c, Instant::now(), || "G".to_string())
    }

    fn replay_up(seconds: u32) -> Core {
        let mut state = defaults();
        state.replay = true;
        state.replay_seconds = seconds;
        let mut core = Core::new(state);
        assert_eq!(core.boot(), vec![Effect::StartChild(ChildKind::Replay)]);
        assert!(!core.status().replay, "not up before the socket answers");
        core.event(Event::ChildUp {
            output: "HDMI-A-1".into(),
            file: None,
        });
        assert!(core.status().replay);
        core
    }

    fn reply(name: &'static str, result: Result<Option<String>, String>) -> Event {
        Event::Replied { name, result }
    }

    #[test]
    fn record_during_replay_plays_sound_first() {
        let mut core = replay_up(30);
        assert_eq!(
            cmd(&mut core, Cmd::Record).unwrap(),
            vec![
                Effect::Sound(SoundKind::RecStart),
                Effect::Request("start-replay-recording", None)
            ]
        );
    }

    #[test]
    fn stop_moves_then_sounds() {
        let mut core = replay_up(30);
        cmd(&mut core, Cmd::Record).unwrap();
        assert!(
            core.event(reply("start-replay-recording", Ok(None)))
                .is_empty()
        );
        assert!(core.status().recording.is_some());
        assert_eq!(
            cmd(&mut core, Cmd::Record).unwrap(),
            vec![Effect::Request("stop-replay-recording", None)]
        );
        let fx = core.event(reply("stop-replay-recording", Ok(Some("/t/v.mp4".into()))));
        assert_eq!(
            fx,
            vec![
                Effect::Move {
                    from: "/t/v.mp4".into(),
                    game: "G".into()
                },
                Effect::Sound(SoundKind::RecStop)
            ]
        );
        assert!(core.status().recording.is_none());
        assert!(core.status().replay);
    }

    #[test]
    fn save_without_replay_errors() {
        let mut core = Core::new(defaults());
        assert_eq!(cmd(&mut core, Cmd::Save(None)), Err("replay is off".into()));
        assert_eq!(core.status().error.as_deref(), Some("replay is off"));
    }

    #[test]
    fn save_before_socket_errors() {
        let mut state = defaults();
        state.replay = true;
        let mut core = Core::new(state);
        core.boot();
        assert!(cmd(&mut core, Cmd::Save(None)).is_err());
    }

    #[test]
    fn save_uses_replay_seconds() {
        let mut core = replay_up(60);
        assert_eq!(
            cmd(&mut core, Cmd::Save(None)).unwrap(),
            vec![Effect::Request("save-replay", Some(json!({"seconds": 60})))]
        );
        assert_eq!(
            cmd(&mut core, Cmd::Save(Some(10))).unwrap(),
            vec![Effect::Request("save-replay", Some(json!({"seconds": 10})))]
        );
    }

    #[test]
    fn save_reply_moves_then_clicks() {
        let mut core = replay_up(30);
        cmd(&mut core, Cmd::Save(None)).unwrap();
        let fx = core.event(reply("save-replay", Ok(Some("/t/r.mp4".into()))));
        assert_eq!(
            fx,
            vec![
                Effect::Move {
                    from: "/t/r.mp4".into(),
                    game: "G".into()
                },
                Effect::Sound(SoundKind::ClipSaved)
            ]
        );
        core.event(Event::Moved(Ok("/c/G/x.mp4".into())));
        assert_eq!(core.status().last_clip, Some("/c/G/x.mp4".into()));
    }

    #[test]
    fn save_error_reply_sets_error_no_sound() {
        let mut core = replay_up(30);
        cmd(&mut core, Cmd::Save(None)).unwrap();
        let fx = core.event(reply("save-replay", Err("too early".into())));
        assert!(fx.is_empty());
        assert!(core.status().error.unwrap().contains("too early"));
    }

    #[test]
    fn move_failure_reports_path() {
        let mut core = replay_up(30);
        core.event(Event::Moved(Err("/c/.tmp/r.mp4".into())));
        let s = core.status();
        assert_eq!(
            s.error.as_deref(),
            Some("could not move the clip; it is at /c/.tmp/r.mp4")
        );
        assert_eq!(s.last_clip, Some("/c/.tmp/r.mp4".into()));
    }

    #[test]
    fn settings_locked_while_recording() {
        let mut core = replay_up(30);
        cmd(&mut core, Cmd::Record).unwrap();
        let mut s = core.settings().clone();
        s.mic = !s.mic;
        let err = cmd(&mut core, Cmd::Settings(s)).unwrap_err();
        assert!(err.contains("stop the recording first"), "{err}");
    }

    fn spot(x: f32) -> BTreeMap<String, CardPos> {
        BTreeMap::from([(
            "HDMI-A-1/capture".to_string(),
            CardPos {
                x,
                y: 2.0,
                shown: true,
            },
        )])
    }

    #[test]
    fn cards_keep_a_settings_change() {
        let mut core = replay_up(30);
        let mut s = core.settings().clone();
        s.mic = !s.mic;
        cmd(&mut core, Cmd::Settings(s.clone())).unwrap();
        let fx = cmd(&mut core, Cmd::Cards(spot(1.0))).unwrap();
        let mut want = s;
        want.cards.extend(spot(1.0));
        assert_eq!(
            fx,
            vec![Effect::Persist(want.clone())],
            "no capture effects"
        );
        assert_eq!(core.settings(), &want);
        // The same spots again: nothing to write.
        assert_eq!(cmd(&mut core, Cmd::Cards(spot(1.0))).unwrap(), vec![]);
    }

    #[test]
    fn cards_accepted_while_recording() {
        let mut core = replay_up(30);
        cmd(&mut core, Cmd::Record).unwrap();
        let fx = cmd(&mut core, Cmd::Cards(spot(5.0))).unwrap();
        assert!(
            matches!(&fx[..], [Effect::Persist(s)] if s.cards == spot(5.0)),
            "{fx:?}"
        );
    }

    #[test]
    fn card_change_allowed_while_recording() {
        let mut core = replay_up(30);
        cmd(&mut core, Cmd::Record).unwrap();
        let mut s = core.settings().clone();
        s.cards.insert(
            "HDMI-A-1/capture".into(),
            crate::gamebar::state::CardPos {
                x: 1.0,
                y: 2.0,
                shown: true,
            },
        );
        assert_eq!(
            cmd(&mut core, Cmd::Settings(s.clone())).unwrap(),
            vec![Effect::Persist(s)]
        );
    }

    #[test]
    fn audio_change_restarts_replay() {
        let mut core = replay_up(30);
        let mut s = core.settings().clone();
        s.game_audio = !s.game_audio;
        assert_eq!(
            cmd(&mut core, Cmd::Settings(s.clone())).unwrap(),
            vec![
                Effect::Persist(s),
                Effect::StopChild,
                Effect::StartChild(ChildKind::Replay)
            ]
        );
    }

    #[test]
    fn gamma_level_change_does_not_restart_replay() {
        let mut core = replay_up(30);
        let mut s = core.settings().clone();
        s.gamma_level = 18;
        assert_eq!(
            cmd(&mut core, Cmd::Settings(s.clone())).unwrap(),
            vec![Effect::Persist(s)]
        );
    }

    #[test]
    fn gamma_level_change_allowed_while_recording() {
        let mut core = replay_up(30);
        cmd(&mut core, Cmd::Record).unwrap();
        let mut s = core.settings().clone();
        s.gamma_level = 12;
        assert!(cmd(&mut core, Cmd::Settings(s)).is_ok());
    }

    #[test]
    fn replay_on_and_off_persist() {
        let mut core = Core::new(defaults());
        let fx = cmd(&mut core, Cmd::Replay(true)).unwrap();
        let mut on = defaults();
        on.replay = true;
        assert_eq!(
            fx,
            vec![Effect::Persist(on), Effect::StartChild(ChildKind::Replay)]
        );
        core.event(Event::ChildUp {
            output: "DP-1".into(),
            file: None,
        });
        assert_eq!(core.status().output.as_deref(), Some("DP-1"));
        let fx = cmd(&mut core, Cmd::Replay(false)).unwrap();
        assert_eq!(fx, vec![Effect::Persist(defaults()), Effect::StopChild]);
        assert!(!core.status().replay);
    }

    #[test]
    fn replay_toggle_refused_during_plain_recording() {
        let mut core = Core::new(defaults());
        assert_eq!(
            cmd(&mut core, Cmd::Record).unwrap(),
            vec![
                Effect::Sound(SoundKind::RecStart),
                Effect::StartChild(ChildKind::Plain)
            ]
        );
        core.event(Event::ChildUp {
            output: "DP-1".into(),
            file: None,
        });
        assert!(core.status().recording.is_some());
        assert!(!core.status().replay);
        assert_eq!(cmd(&mut core, Cmd::Replay(true)), Err(LOCKED.into()));
        assert_eq!(cmd(&mut core, Cmd::Replay(false)), Err(LOCKED.into()));
    }

    #[test]
    fn plain_stop_expected_exit() {
        let mut core = Core::new(defaults());
        cmd(&mut core, Cmd::Record).unwrap();
        core.event(Event::ChildUp {
            output: "DP-1".into(),
            file: None,
        });
        assert_eq!(
            cmd(&mut core, Cmd::Record).unwrap(),
            vec![Effect::Request("stop", None)]
        );
        // gsr may exit before its reply is read.
        assert!(core.event(Event::ChildExited { code: Some(0) }).is_empty());
        let fx = core.event(reply("stop", Ok(Some("/t/rec.mp4".into()))));
        assert_eq!(
            fx,
            vec![
                Effect::Move {
                    from: "/t/rec.mp4".into(),
                    game: "G".into()
                },
                Effect::Sound(SoundKind::RecStop)
            ]
        );
        let s = core.status();
        assert_eq!(s.error, None);
        assert!(s.recording.is_none());
        // Free again: replay may start.
        assert!(cmd(&mut core, Cmd::Replay(true)).is_ok());
    }

    #[test]
    fn plain_exit_after_stop_reply_is_expected() {
        let mut core = Core::new(defaults());
        cmd(&mut core, Cmd::Record).unwrap();
        core.event(Event::ChildUp {
            output: "DP-1".into(),
            file: None,
        });
        cmd(&mut core, Cmd::Record).unwrap();
        core.event(reply("stop", Ok(Some("/t/rec.mp4".into()))));
        assert!(core.event(Event::ChildExited { code: Some(0) }).is_empty());
        assert_eq!(core.status().error, None);
        assert!(cmd(&mut core, Cmd::Replay(true)).is_ok());
    }

    fn plain_on(file: Option<&str>) -> Core {
        let mut core = Core::new(defaults());
        cmd(&mut core, Cmd::Record).unwrap();
        core.event(Event::ChildUp {
            output: "DP-1".into(),
            file: file.map(PathBuf::from),
        });
        assert_eq!(
            cmd(&mut core, Cmd::Record).unwrap(),
            vec![Effect::Request("stop", None)]
        );
        core
    }

    #[test]
    fn plain_stop_error_moves_the_known_file() {
        let mut core = plain_on(Some("/c/.tmp/rec-1.mp4"));
        // gsr finished the file and closed the socket before replying.
        let fx = core.event(reply("stop", Err("closed the socket".into())));
        assert_eq!(
            fx,
            vec![
                Effect::Move {
                    from: "/c/.tmp/rec-1.mp4".into(),
                    game: "G".into()
                },
                Effect::Sound(SoundKind::RecStop)
            ]
        );
        core.event(Event::ChildExited { code: Some(0) });
        assert_eq!(core.status().error, None);
    }

    #[test]
    fn plain_stop_no_path_uses_the_known_file() {
        let mut core = plain_on(Some("/c/.tmp/rec-1.mp4"));
        let fx = core.event(reply("stop", Ok(None)));
        assert!(
            matches!(&fx[0], Effect::Move { from, .. } if from == Path::new("/c/.tmp/rec-1.mp4"))
        );
    }

    #[test]
    fn shutdown_stops_a_recording() {
        let mut core = plain_on(None);
        core.event(reply("stop", Ok(Some("/t/a.mp4".into()))));
        core.event(Event::ChildExited { code: Some(0) });
        assert!(core.shutdown().is_empty(), "nothing running");
        let mut core = replay_up(30);
        cmd(&mut core, Cmd::Record).unwrap();
        core.event(reply("start-replay-recording", Ok(None)));
        assert_eq!(
            core.shutdown(),
            vec![Effect::Request("stop-replay-recording", None)]
        );
        assert!(core.recording());
        core.event(reply("stop-replay-recording", Ok(Some("/t/v.mp4".into()))));
        assert!(!core.recording());
    }

    #[test]
    fn child_crash_retries_once() {
        let mut core = replay_up(30);
        let fx = core.event(Event::ChildExited { code: Some(1) });
        assert_eq!(fx, vec![Effect::RetryIn(Duration::from_secs(5))]);
        let s = core.status();
        assert_eq!(
            s.error.as_deref(),
            Some("gpu-screen-recorder stopped (exit 1)")
        );
        assert!(!s.replay);
        assert_eq!(
            core.event(Event::Retry),
            vec![Effect::StartChild(ChildKind::Replay)]
        );
        core.event(Event::ChildUp {
            output: "HDMI-A-1".into(),
            file: None,
        });
        assert!(core.status().replay);
        let fx = core.event(Event::ChildExited { code: Some(1) });
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::RetryIn(_))),
            "{fx:?}"
        );
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::Persist(_))),
            "{fx:?}"
        );
        let s = core.status();
        assert!(!s.replay);
        assert!(s.settings.replay, "the remembered setting stays on");
        assert!(core.event(Event::Retry).is_empty());
    }

    #[test]
    fn refused_save_expires() {
        let mut core = Core::new(defaults());
        let t0 = Instant::now();
        assert!(core.command(Cmd::Save(None), t0, || "G".into()).is_err());
        assert_eq!(core.status().error.as_deref(), Some("replay is off"));
        assert!(!core.expire(t0 + NOTICE_TTL - Duration::from_millis(1)));
        assert!(core.status().error.is_some());
        assert!(core.expire(t0 + NOTICE_TTL));
        assert_eq!(core.status().error, None);
    }

    #[test]
    fn refused_save_during_replay_clears_on_next_success() {
        let mut core = replay_up(30);
        cmd(&mut core, Cmd::Save(None)).unwrap();
        core.event(reply("save-replay", Err("too early".into())));
        assert!(core.status().error.is_some());
        assert!(core.status().replay, "replay still runs");
        cmd(&mut core, Cmd::Save(None)).unwrap();
        assert_eq!(core.status().error, None);
    }

    #[test]
    fn faults_stay() {
        let mut core = replay_up(30);
        core.event(Event::Moved(Err("/c/.tmp/r.mp4".into())));
        // A newer command error shows first, then the fault again.
        core.event(Event::ChildExited { code: Some(1) });
        let fault = core.status().error.unwrap();
        assert!(fault.starts_with("gpu-screen-recorder stopped"), "{fault}");
        let t0 = Instant::now();
        assert!(core.command(Cmd::Save(None), t0, || "G".into()).is_err());
        assert!(core.status().error.unwrap().starts_with("replay is"));
        core.expire(t0 + Duration::from_secs(3600));
        assert_eq!(core.status().error, Some(fault), "sticky");
        // Turning replay off clears it.
        cmd(&mut core, Cmd::Replay(false)).unwrap();
        assert_eq!(core.status().error, None);
    }

    #[test]
    fn move_fault_survives_expiry() {
        let mut core = replay_up(30);
        core.event(Event::Moved(Err("/c/.tmp/r.mp4".into())));
        core.expire(Instant::now() + Duration::from_secs(3600));
        assert!(core.status().error.unwrap().contains("/c/.tmp/r.mp4"));
    }

    #[test]
    fn a_retry_that_held_earns_another() {
        let mut core = replay_up(30);
        let t0 = Instant::now();
        let crash = Event::ChildExited { code: Some(1) };
        assert_eq!(
            core.event_at(crash.clone(), t0),
            vec![Effect::RetryIn(RETRY_AFTER)]
        );
        core.event_at(Event::Retry, t0 + RETRY_AFTER);
        let up = t0 + RETRY_AFTER + Duration::from_secs(1);
        let up_ev = || Event::ChildUp {
            output: "HDMI-A-1".into(),
            file: None,
        };
        core.event_at(up_ev(), up);
        // Up for a minute: this crash is a new one.
        assert_eq!(
            core.event_at(crash.clone(), up + STABLE_AFTER),
            vec![Effect::RetryIn(RETRY_AFTER)]
        );
        let t1 = up + STABLE_AFTER + RETRY_AFTER;
        core.event_at(Event::Retry, t1);
        core.event_at(up_ev(), t1);
        // A quick second crash: no more retries.
        assert!(
            core.event_at(crash, t1 + Duration::from_secs(10))
                .is_empty()
        );
    }

    #[test]
    fn spawn_failure_counts_as_crash() {
        let mut state = defaults();
        state.replay = true;
        let mut core = Core::new(state);
        core.boot();
        let fx = core.event(Event::ChildFailed {
            error: "could not start gpu-screen-recorder: not found".into(),
        });
        assert_eq!(fx, vec![Effect::RetryIn(Duration::from_secs(5))]);
        assert!(
            core.status()
                .error
                .unwrap()
                .starts_with("could not start gpu-screen-recorder")
        );
    }

    #[test]
    fn crash_during_replay_recording_drops_it() {
        let mut core = replay_up(30);
        cmd(&mut core, Cmd::Record).unwrap();
        core.event(reply("start-replay-recording", Ok(None)));
        core.event(Event::ChildExited { code: None });
        assert!(core.status().recording.is_none());
        assert!(cmd(&mut core, Cmd::Replay(false)).is_ok());
    }

    // Driver tests: the fake gsr runs on a thread, sounds are off.

    use crate::gamebar::fake_gsr::ThreadLauncher;
    use std::sync::{Arc, Mutex};

    const GAME: &str = "Left 4 Dead 2";

    struct Rig {
        dir: tempfile::TempDir,
        driver: Driver,
        launched: Arc<Mutex<Vec<Vec<String>>>>,
        seen: Arc<Mutex<Vec<Status>>>,
    }

    fn rig(replay: bool) -> Rig {
        let launcher = ThreadLauncher::default();
        let launched = launcher.launched.clone();
        rig_with(replay, Box::new(launcher), launched)
    }

    fn rig_with(
        replay: bool,
        launcher: Box<dyn gsr::Launcher>,
        launched: Arc<Mutex<Vec<Vec<String>>>>,
    ) -> Rig {
        rig_in(tempfile::tempdir().unwrap(), replay, launcher, launched)
    }

    fn rig_in(
        dir: tempfile::TempDir,
        replay: bool,
        launcher: Box<dyn gsr::Launcher>,
        launched: Arc<Mutex<Vec<Vec<String>>>>,
    ) -> Rig {
        let state_path = dir.path().join("gamebar.toml");
        let mut st = defaults();
        st.replay = replay;
        state::save(&state_path, &st).unwrap();
        let cfg = config::Gamebar {
            clip_dir: dir.path().join("clips").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let sound = config::Sound {
            enabled: false,
            ..Default::default()
        };
        let deps = Deps {
            launcher,
            focused: || (Some(GAME.into()), Some("hl2_linux".into())),
            output: || Some("HDMI-A-1".into()),
            socket: dir.path().join("run/gsr.sock"),
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let driver = Driver::spawn_with(cfg, sound, state_path, deps, move |s| {
            sink.lock().unwrap().push(s)
        });
        Rig {
            dir,
            driver,
            launched,
            seen,
        }
    }

    impl Rig {
        fn clips(&self) -> PathBuf {
            self.dir.path().join("clips")
        }

        fn mp4s(&self, dir: &Path) -> Vec<PathBuf> {
            std::fs::read_dir(dir)
                .map(|d| {
                    d.flatten()
                        .map(|e| e.path())
                        .filter(|p| p.extension().is_some_and(|x| x == "mp4"))
                        .collect()
                })
                .unwrap_or_default()
        }

        fn last(&self) -> Status {
            self.seen.lock().unwrap().last().cloned().expect("a status")
        }

        fn wait(&self, what: &str, cond: impl Fn(&Status) -> bool) -> Status {
            self.wait_for(what, Duration::from_secs(10), cond)
        }

        fn wait_for(&self, what: &str, limit: Duration, cond: impl Fn(&Status) -> bool) -> Status {
            wait_long(what, limit, || {
                self.seen.lock().unwrap().last().is_some_and(&cond)
            });
            self.last()
        }
    }

    fn wait_until(what: &str, cond: impl Fn() -> bool) {
        wait_long(what, Duration::from_secs(10), cond)
    }

    fn wait_long(what: &str, limit: Duration, cond: impl Fn() -> bool) {
        let deadline = Instant::now() + limit;
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A recorder left on the rig's socket by an earlier, killed daemon.
    fn orphan(dir: &Path, stubborn: bool) -> Box<dyn gsr::Proc> {
        let sock = dir.join("run/gsr.sock");
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        let l = ThreadLauncher {
            ignore_stop: stubborn,
            ..Default::default()
        };
        let p = gsr::Launcher::launch(
            &l,
            &[
                "-r".into(),
                "30".into(),
                "-ipc".into(),
                sock.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();
        gsr::Client::connect(&sock, Duration::from_secs(5)).unwrap();
        p
    }

    #[test]
    fn driver_stops_an_orphan_before_starting() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = orphan(dir.path(), false);
        let launcher = ThreadLauncher::default();
        let launched = launcher.launched.clone();
        let r = rig_in(dir, true, Box::new(launcher), launched);
        r.wait("replay up", |s| s.replay);
        assert!(old.try_wait().is_some(), "the orphan is gone");
        assert_eq!(r.launched.lock().unwrap().len(), 1);
    }

    #[test]
    fn driver_refuses_next_to_a_stubborn_orphan() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = orphan(dir.path(), true);
        let launcher = ThreadLauncher::default();
        let launched = launcher.launched.clone();
        let r = rig_in(dir, true, Box::new(launcher), launched);
        let s = r.wait("an error", |s| s.error.is_some());
        assert!(s.error.unwrap().contains("still running"));
        assert!(r.launched.lock().unwrap().is_empty(), "no second recorder");
        assert_eq!(old.try_wait(), None);
        old.kill();
    }

    #[test]
    fn replay_off_and_restart_stop_gently() {
        let launcher = ThreadLauncher::default();
        let (launched, signals, overlaps) = (
            launcher.launched.clone(),
            launcher.signals.clone(),
            launcher.overlaps.clone(),
        );
        let r = rig_with(true, Box::new(launcher), launched);
        r.wait("replay up", |s| s.replay);
        let mut s = r.driver.status().unwrap().settings;
        s.mic = !s.mic;
        r.driver.send(Cmd::Settings(s)).unwrap();
        wait_until("a restart", || r.launched.lock().unwrap().len() == 2);
        r.wait("replay up again", |s| s.replay);
        r.driver.send(Cmd::Replay(false)).unwrap();
        r.wait("replay off", |s| !s.replay);
        assert_eq!(*signals.lock().unwrap(), ["int", "int"], "never killed");
        assert_eq!(*overlaps.lock().unwrap(), [0, 0], "never two at once");
    }

    #[test]
    fn a_stubborn_child_is_killed_before_the_next() {
        let launcher = ThreadLauncher {
            ignore_interrupt: true,
            ..Default::default()
        };
        let (launched, signals, overlaps) = (
            launcher.launched.clone(),
            launcher.signals.clone(),
            launcher.overlaps.clone(),
        );
        let r = rig_with(true, Box::new(launcher), launched);
        r.wait("replay up", |s| s.replay);
        let mut s = r.driver.status().unwrap().settings;
        s.game_audio = !s.game_audio;
        r.driver.send(Cmd::Settings(s)).unwrap();
        wait_until("a restart", || r.launched.lock().unwrap().len() == 2);
        assert_eq!(*signals.lock().unwrap(), ["int", "kill"]);
        assert_eq!(*overlaps.lock().unwrap(), [0, 0], "never two at once");
    }

    #[test]
    fn driver_save_lands_in_game_folder() {
        let r = rig(true);
        r.wait("replay up", |s| s.replay);
        r.driver.send(Cmd::Save(None)).unwrap();
        let game = r.clips().join(GAME);
        wait_until("a clip", || r.mp4s(&game).len() == 1);
        let s = r.wait("last clip", |s| s.last_clip.is_some());
        assert_eq!(s.last_clip, Some(r.mp4s(&game)[0].clone()));
        assert_eq!(s.error, None);
        assert!(r.mp4s(&clips::tmp_dir(&r.clips())).is_empty());
    }

    #[test]
    fn driver_refused_save_error_expires() {
        let r = rig(false);
        assert!(r.driver.send(Cmd::Save(None)).is_err());
        r.wait("the error", |s| s.error.is_some());
        let t0 = Instant::now();
        r.wait_for("the error to go", Duration::from_secs(10), |s| {
            s.error.is_none()
        });
        assert!(t0.elapsed() + Duration::from_millis(500) >= NOTICE_TTL);
    }

    #[test]
    fn driver_save_without_replay_errors() {
        let r = rig(false);
        assert_eq!(r.driver.send(Cmd::Save(None)), Err("replay is off".into()));
        assert!(r.launched.lock().unwrap().is_empty());
    }

    #[test]
    fn driver_record_during_replay() {
        let r = rig(true);
        r.wait("replay up", |s| s.replay);
        r.driver.send(Cmd::Record).unwrap();
        r.wait("recording", |s| s.recording.is_some());
        r.driver.send(Cmd::Record).unwrap();
        let game = r.clips().join(GAME);
        wait_until("a clip", || r.mp4s(&game).len() == 1);
        let s = r.wait("recording over", |s| s.recording.is_none());
        assert!(s.replay);
        let seen = r.seen.lock().unwrap();
        let first = seen.iter().position(|s| s.replay).unwrap();
        assert!(seen[first..].iter().all(|s| s.replay), "replay dropped");
        assert_eq!(r.launched.lock().unwrap().len(), 1);
    }

    #[test]
    fn driver_plain_recording() {
        let r = rig(false);
        r.driver.send(Cmd::Record).unwrap();
        r.wait("recording", |s| s.recording.is_some() && !s.replay);
        r.driver.send(Cmd::Record).unwrap();
        let game = r.clips().join(GAME);
        wait_until("a clip", || r.mp4s(&game).len() == 1);
        let s = r.wait("recording over", |s| s.recording.is_none());
        assert_eq!(s.error, None);
        let launched = r.launched.lock().unwrap();
        assert_eq!(launched.len(), 1);
        assert!(!launched[0].contains(&"-r".to_string()));
    }

    #[test]
    fn move_failure_keeps_file_and_reports_path() {
        let r = rig(true);
        r.wait("replay up", |s| s.replay);
        std::fs::write(r.clips().join(GAME), b"not a folder").unwrap();
        r.driver.send(Cmd::Save(None)).unwrap();
        let s = r.wait("an error", |s| s.error.is_some());
        let err = s.error.unwrap();
        let path = err
            .strip_prefix("could not move the clip; it is at ")
            .unwrap_or_else(|| panic!("{err}"));
        assert!(path.contains("/.tmp/"), "{err}");
        assert!(Path::new(path).exists(), "{err}");
    }

    #[test]
    fn remembered_replay_starts() {
        let r = rig(true);
        wait_until("a launch", || !r.launched.lock().unwrap().is_empty());
        r.wait("replay up", |s| s.replay);
        let launched = r.launched.lock().unwrap();
        assert_eq!(launched.len(), 1);
        let argv = &launched[0];
        assert!(argv.contains(&"-r".to_string()), "{argv:?}");
        assert!(argv.contains(&"HDMI-A-1".to_string()), "{argv:?}");
    }

    struct NoGsr;

    impl gsr::Launcher for NoGsr {
        fn launch(&self, _: &[String]) -> anyhow::Result<Box<dyn gsr::Proc>> {
            anyhow::bail!("No such file or directory")
        }
    }

    #[test]
    fn driver_missing_gsr_reports_error() {
        let r = rig_with(true, Box::new(NoGsr), Default::default());
        let s = r.wait("an error", |s| s.error.is_some());
        let err = s.error.unwrap();
        assert!(
            err.starts_with("could not start gpu-screen-recorder: "),
            "{err}"
        );
        assert!(!s.replay);
    }

    #[test]
    fn driver_crash_retries_once() {
        let launcher = ThreadLauncher {
            die_after: Some(Duration::from_millis(300)),
            ..Default::default()
        };
        let launched = launcher.launched.clone();
        let r = rig_with(true, Box::new(launcher), launched);
        let long = Duration::from_secs(15);
        r.wait_for("first crash", long, |s| s.error.is_some() && !s.replay);
        assert_eq!(r.launched.lock().unwrap().len(), 1);
        let crashed_at = r.seen.lock().unwrap().len();
        // The retry comes after 5 s, comes up, then dies too. Look at the
        // history: the up window is short.
        let up_again = || {
            let seen = r.seen.lock().unwrap();
            seen[crashed_at..].iter().position(|s| s.replay)
        };
        wait_long("retry up", long, || up_again().is_some());
        assert_eq!(r.launched.lock().unwrap().len(), 2);
        let up = crashed_at + up_again().unwrap();
        wait_long("second crash", long, || {
            let seen = r.seen.lock().unwrap();
            seen[up..].iter().any(|s| s.error.is_some() && !s.replay)
        });
        let s = r.last();
        assert!(s.error.unwrap().starts_with("gpu-screen-recorder stopped"));
        // No third try, even after the retry delay has passed again.
        std::thread::sleep(Duration::from_secs(6));
        assert_eq!(r.launched.lock().unwrap().len(), 2, "retried twice");
        assert!(!r.last().replay);
    }

    #[test]
    fn driver_plain_stop_without_reply_keeps_the_clip() {
        let launcher = ThreadLauncher {
            stop_without_reply: true,
            ..Default::default()
        };
        let launched = launcher.launched.clone();
        let r = rig_with(false, Box::new(launcher), launched);
        r.driver.send(Cmd::Record).unwrap();
        r.wait("recording", |s| s.recording.is_some());
        r.driver.send(Cmd::Record).unwrap();
        let game = r.clips().join(GAME);
        wait_until("a clip", || r.mp4s(&game).len() == 1);
        let s = r.wait("last clip", |s| s.last_clip.is_some());
        assert_eq!(s.error, None);
        assert!(s.recording.is_none());
    }

    fn dropped_mid_recording(replay: bool) {
        let r = rig(replay);
        if replay {
            r.wait("replay up", |s| s.replay);
        }
        r.driver.send(Cmd::Record).unwrap();
        r.wait("recording", |s| s.recording.is_some());
        let Rig { dir, driver, .. } = r;
        drop(driver);
        let game = dir.path().join("clips").join(GAME);
        let n = std::fs::read_dir(&game).map_or(0, |d| d.count());
        assert_eq!(n, 1, "no clip in {}", game.display());
    }

    #[test]
    fn drop_finishes_a_plain_recording() {
        dropped_mid_recording(false);
    }

    #[test]
    fn drop_finishes_a_replay_recording() {
        dropped_mid_recording(true);
    }
}
