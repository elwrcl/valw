//! The `valw gamebar` daemon and its client side.
//!
//! The daemon owns the recording engine and answers line-JSON requests on
//! `$XDG_RUNTIME_DIR/valw/gamebar.sock`. `watch` connections get a
//! `StatusJson` line now and whenever it changes, including once a second
//! while recording (`recording_secs` ticks), so clients never compute time.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use smithay_client_toolkit::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction,
    channel::{self, Channel, Event as ChannelEvent},
    generic::Generic,
    timer::{TimeoutAction, Timer},
};

use super::engine::{Cmd, Deps, Driver, Status};
use super::proto::{self, Reply, Request, StatusJson};
use super::state;
use crate::config;
use crate::lock::Lock;

/// How long a client tries to reach the daemon.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
/// How long a client waits for an answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const NOT_RUNNING: &str = "valw gamebar is not running";
const ENGINE_GONE: &str = "the recording engine stopped";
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
        },
        quit,
    )
}

struct Daemon {
    driver: Driver,
    /// The latest status the engine sent.
    status: Status,
    /// Task 8 opens the real panel from this.
    panel_open: bool,
    watchers: Vec<(u64, UnixStream)>,
    /// The last line the watchers got.
    sent: Option<StatusJson>,
    handle: LoopHandle<'static, Daemon>,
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

    let mut event_loop: EventLoop<'static, Daemon> =
        EventLoop::try_new().context("could not create the event loop")?;
    let handle = event_loop.handle();
    let signal = event_loop.get_signal();
    let fail = |e: &dyn std::fmt::Display| anyhow!("could not set up the gamebar loop: {e}");

    let (status_tx, status_rx) = channel::channel::<Status>();
    let notify = move |s: Status| {
        let _ = status_tx.send(s);
    };
    let driver = match opts.deps {
        Some(deps) => Driver::spawn_with(opts.cfg, opts.sound, opts.state_path, deps, notify),
        None => Driver::spawn(opts.cfg, opts.sound, opts.state_path, notify),
    };
    let status = driver.status().map_err(|e| anyhow!(e))?;
    let mut daemon = Daemon {
        driver,
        status,
        panel_open: false,
        watchers: Vec::new(),
        sent: None,
        handle: handle.clone(),
    };

    handle
        .insert_source(status_rx, |event, _, d| {
            if let ChannelEvent::Msg(status) = event {
                d.status = status;
                d.broadcast();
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
        .run(None, &mut daemon, |_| {})
        .context("gamebar event loop failed");
    let _ = std::fs::remove_file(&socket);
    // Closes every client (watchers see the end), then lets the engine
    // finish a running recording.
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

    fn handle(&mut self, request: Request) -> Reply {
        let result = match request {
            Request::Toggle => {
                self.panel_open = !self.panel_open;
                Ok(())
            }
            Request::Record => self.driver.send(Cmd::Record),
            Request::Save { seconds } => self.driver.send(Cmd::Save(seconds)),
            Request::Replay { on } => self.replay(on),
            Request::Set { pairs } => self.set(&pairs),
            Request::State | Request::Watch => Ok(()),
        };
        self.broadcast();
        // Asked after the command, so the reply already shows its effect.
        let status = self
            .driver
            .status()
            .ok()
            .map(|s| StatusJson::new(&s, self.panel_open, Instant::now()));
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

    fn current(&self) -> StatusJson {
        StatusJson::new(&self.status, self.panel_open, Instant::now())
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
        }
    }

    fn start(dir: tempfile::TempDir) -> Rig {
        std::fs::create_dir_all(dir.path().join("run")).unwrap();
        let o = opts(dir.path());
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
