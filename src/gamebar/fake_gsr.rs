//! In-process stand-in for gpu-screen-recorder's `-ipc` behaviour (tests only).

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::gsr::{Launcher, Proc};

struct Opts {
    socket: PathBuf,
    out: Option<PathBuf>,
    ro: Option<PathBuf>,
    replay: bool,
}

fn parse(args: &[String]) -> Opts {
    let val = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(PathBuf::from)
    };
    Opts {
        socket: val("-ipc").unwrap_or_default(),
        out: val("-o"),
        ro: val("-ro"),
        replay: args.iter().any(|a| a == "-r"),
    }
}

fn write_clip(dir: &Path, prefix: &str, n: u32) -> Result<String, String> {
    let path = dir.join(format!("{prefix}_{n}.mp4"));
    std::fs::write(&path, b"fake mp4")
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path.to_string_lossy().into_owned())
}

/// Handles one request. `Ok(data)` replies ok; `Err(msg)` replies error.
/// The bool says whether the fake should exit afterwards.
fn handle(
    o: &Opts,
    name: &str,
    recording: &mut bool,
    n: &mut u32,
) -> (Result<Option<String>, String>, bool) {
    *n += 1;
    match name {
        "save-replay" => {
            if !o.replay {
                return (Err("replay is not enabled".into()), false);
            }
            let Some(dir) = &o.out else {
                return (Err("no output directory".into()), false);
            };
            (write_clip(dir, "Replay", *n).map(Some), false)
        }
        "start-replay-recording" => {
            if o.ro.is_none() {
                return (Err("-ro is required for replay recording".into()), false);
            }
            *recording = true;
            (Ok(None), false)
        }
        "stop-replay-recording" => {
            let Some(dir) = &o.ro else {
                return (Err("-ro is required for replay recording".into()), false);
            };
            if !*recording {
                return (Err("no recording is running".into()), false);
            }
            *recording = false;
            (write_clip(dir, "Video", *n).map(Some), false)
        }
        "stop" if o.replay => (Ok(None), true),
        "stop" => match &o.out {
            Some(file) => (
                std::fs::write(file, b"fake mp4")
                    .map(|_| Some(file.to_string_lossy().into_owned()))
                    .map_err(|e| e.to_string()),
                true,
            ),
            None => (Err("no output file".into()), true),
        },
        other => (Err(format!("unknown request: {other}")), false),
    }
}

struct Conn {
    stream: UnixStream,
    buf: Vec<u8>,
}

/// Misbehaviour for tests.
#[derive(Clone, Copy, Default)]
struct Quirks {
    /// Exit with code 1 after this delay.
    die_after: Option<Duration>,
    /// A plain `stop` writes the file and exits without replying.
    stop_without_reply: bool,
    /// `stop` is answered but the fake keeps running.
    ignore_stop: bool,
    /// Stopping a recording takes this long.
    stop_delay: Option<Duration>,
}

/// Speaks gsr's `-ipc` protocol until `stop` or a `stop` request.
fn serve(args: &[String], stop: &AtomicBool, quirks: Quirks) -> i32 {
    let die_after = quirks.die_after;
    let o = parse(args);
    let _ = std::fs::remove_file(&o.socket);
    let Ok(listener) = UnixListener::bind(&o.socket) else {
        return 2;
    };
    listener.set_nonblocking(true).ok();
    let start = Instant::now();
    let (mut recording, mut n) = (false, 0u32);
    let mut conns: Vec<Conn> = Vec::new();
    let mut code = 0;
    'main: loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if die_after.is_some_and(|d| start.elapsed() >= d) {
            code = 1;
            break;
        }
        while let Ok((stream, _)) = listener.accept() {
            stream.set_nonblocking(true).ok();
            conns.push(Conn {
                stream,
                buf: Vec::new(),
            });
        }
        let mut i = 0;
        while i < conns.len() {
            let mut chunk = [0u8; 1024];
            let alive = match conns[i].stream.read(&mut chunk) {
                Ok(0) => false,
                Ok(k) => {
                    conns[i].buf.extend_from_slice(&chunk[..k]);
                    true
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => true,
                Err(_) => false,
            };
            while let Some(pos) = conns[i].buf.iter().position(|&b| b == b'\n') {
                let raw: Vec<u8> = conns[i].buf.drain(..=pos).collect();
                let req: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
                let id = req["id"].as_u64().unwrap_or(0);
                if let Some(d) = quirks.stop_delay
                    && matches!(req["name"].as_str(), Some("stop" | "stop-replay-recording"))
                {
                    std::thread::sleep(d);
                }
                if quirks.stop_without_reply && !o.replay && req["name"] == "stop" {
                    if let Some(file) = &o.out {
                        let _ = std::fs::write(file, b"fake mp4");
                    }
                    break 'main;
                }
                let (res, mut exit) = match req["name"].as_str() {
                    Some(name) => handle(&o, name, &mut recording, &mut n),
                    None => (Err("invalid request".into()), false),
                };
                if quirks.ignore_stop && req["name"] == "stop" {
                    exit = false;
                }
                let reply = match res {
                    Ok(data) => json!({"id": id, "result": "ok", "data": data}),
                    Err(msg) => json!({"id": id, "result": "error", "data": msg}),
                };
                let mut line = reply.to_string();
                line.push('\n');
                // The stream is non-blocking; replies are tiny.
                let _ = conns[i].stream.write_all(line.as_bytes());
                if exit {
                    break 'main;
                }
            }
            if alive {
                i += 1;
            } else {
                conns.swap_remove(i);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = std::fs::remove_file(&o.socket);
    code
}

#[derive(Default)]
pub struct ThreadLauncher {
    /// Exit with code 1 after this delay (crash tests).
    pub die_after: Option<Duration>,
    /// A plain `stop` writes the file and exits without replying.
    pub stop_without_reply: bool,
    /// `stop` is answered but the fake keeps running.
    pub ignore_stop: bool,
    /// Stopping a recording takes this long.
    pub stop_delay: Option<Duration>,
    /// SIGINT does nothing; only a kill stops it.
    pub ignore_interrupt: bool,
    pub launched: Arc<Mutex<Vec<Vec<String>>>>,
    /// "int" and "kill", in the order the fakes got them.
    pub signals: Arc<Mutex<Vec<&'static str>>>,
    /// Per launch: how many fakes from this launcher were still running.
    pub overlaps: Arc<Mutex<Vec<usize>>>,
    /// Fakes from this launcher still running (shared by its clones).
    pub alive: Arc<AtomicUsize>,
}

struct ThreadProc {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<i32>>,
    code: Option<i32>,
    ignore_interrupt: bool,
    signals: Arc<Mutex<Vec<&'static str>>>,
}

impl Proc for ThreadProc {
    fn try_wait(&mut self) -> Option<Option<i32>> {
        if let Some(h) = &self.handle
            && h.is_finished()
        {
            self.code = self.handle.take().and_then(|h| h.join().ok());
        }
        if self.handle.is_none() {
            return Some(self.code);
        }
        None
    }

    fn interrupt(&mut self) {
        self.signals.lock().unwrap().push("int");
        if !self.ignore_interrupt {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn kill(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            if !h.is_finished() {
                self.signals.lock().unwrap().push("kill");
            }
            self.code = h.join().ok();
        }
    }
}

impl Drop for ThreadProc {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Launcher for ThreadLauncher {
    fn launch(&self, args: &[String]) -> anyhow::Result<Box<dyn Proc>> {
        self.launched.lock().unwrap().push(args.to_vec());
        let alive = self.alive.clone();
        self.overlaps
            .lock()
            .unwrap()
            .push(alive.load(Ordering::SeqCst));
        let stop = Arc::new(AtomicBool::new(false));
        let quirks = Quirks {
            die_after: self.die_after,
            stop_without_reply: self.stop_without_reply,
            ignore_stop: self.ignore_stop,
            stop_delay: self.stop_delay,
        };
        let (a, s) = (args.to_vec(), stop.clone());
        alive.fetch_add(1, Ordering::SeqCst);
        let handle = std::thread::spawn(move || {
            let code = serve(&a, &s, quirks);
            alive.fetch_sub(1, Ordering::SeqCst);
            code
        });
        Ok(Box::new(ThreadProc {
            stop,
            handle: Some(handle),
            code: None,
            ignore_interrupt: self.ignore_interrupt,
            signals: self.signals.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn die_after_exits_with_1() {
        let dir = tempfile::tempdir().unwrap();
        let l = ThreadLauncher {
            die_after: Some(Duration::from_millis(50)),
            ..Default::default()
        };
        let sock = dir.path().join("g.sock");
        let mut p = l
            .launch(&["-ipc".into(), sock.to_string_lossy().into_owned()])
            .unwrap();
        assert_eq!(p.try_wait(), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        let code = loop {
            if let Some(code) = p.try_wait() {
                break code;
            }
            assert!(Instant::now() < deadline, "fake did not die");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(code, Some(1));
        assert_eq!(l.launched.lock().unwrap().len(), 1);
    }
}
