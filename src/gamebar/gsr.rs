//! gpu-screen-recorder: argv, launching and the `-ipc` socket client.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::config::{self, Codec, Quality, Storage};

/// Env var naming the program to run instead of `gpu-screen-recorder`.
pub const PROGRAM_ENV: &str = "VALW_GSR";

#[derive(Debug, Clone)]
pub struct Spec {
    pub output: String,
    /// `None` = plain recording.
    pub replay_seconds: Option<u32>,
    pub game_audio: bool,
    pub mic: bool,
    pub tmp: PathBuf,
    pub socket: PathBuf,
}

pub fn args(spec: &Spec, cfg: &config::Gamebar) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));
    let codec = match cfg.codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
        Codec::Av1 => "av1",
    };
    let quality = match cfg.quality {
        Quality::Medium => "medium",
        Quality::High => "high",
        Quality::VeryHigh => "very_high",
        Quality::Ultra => "ultra",
    };
    push(&["-w", &spec.output, "-c", "mp4"]);
    push(&["-f", &cfg.fps.to_string(), "-k", codec]);
    push(&["-encoder", "gpu", "-q", quality]);
    push(&["-cursor", if cfg.cursor { "yes" } else { "no" }, "-v", "no"]);
    let tmp = spec.tmp.to_string_lossy();
    match spec.replay_seconds {
        Some(secs) => {
            let storage = match cfg.replay_storage {
                Storage::Ram => "ram",
                Storage::Disk => "disk",
            };
            push(&["-r", &secs.to_string(), "-replay-storage", storage]);
            push(&["-o", &tmp, "-ro", &tmp]);
        }
        None => {
            let ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            push(&["-o", &format!("{tmp}/rec-{ms}.mp4")]);
        }
    }
    match (spec.game_audio, spec.mic) {
        (true, true) => push(&["-a", "default_output|default_input"]),
        (true, false) => push(&["-a", "default_output"]),
        (false, true) => push(&["-a", "default_input"]),
        (false, false) => {}
    }
    push(&["-ipc", &spec.socket.to_string_lossy()]);
    a
}

/// A running recorder.
pub trait Proc: Send {
    /// `None` = still running; `Some(code)` = exited (`code` is `None` when
    /// killed by a signal).
    fn try_wait(&mut self) -> Option<Option<i32>>;
    /// Asks it to finish (SIGINT): gsr closes its files and exits.
    fn interrupt(&mut self);
    fn kill(&mut self);
}

/// Stops `proc` the gentle way, so its files stay playable (and a disk
/// replay buffer is cleaned up): SIGINT, then SIGKILL if it is still
/// running after `grace`. Returns once it is gone.
pub fn stop(proc: &mut dyn Proc, grace: Duration) {
    if proc.try_wait().is_some() {
        return;
    }
    proc.interrupt();
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if proc.try_wait().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    tracing::warn!("gpu-screen-recorder did not stop in time; killing it");
    proc.kill();
}

pub trait Launcher: Send + Sync {
    fn launch(&self, args: &[String]) -> Result<Box<dyn Proc>>;
}

/// Runs the real program.
pub struct CommandLauncher;

struct ChildProc(Child);

impl Proc for ChildProc {
    fn try_wait(&mut self) -> Option<Option<i32>> {
        match self.0.try_wait() {
            Ok(Some(status)) => Some(status.code()),
            Ok(None) => None,
            Err(_) => Some(None),
        }
    }

    fn interrupt(&mut self) {
        if let Ok(pid) = libc::pid_t::try_from(self.0.id()) {
            // SAFETY: plain kill(2); the child is not reaped yet, so the pid
            // is still ours.
            unsafe { libc::kill(pid, libc::SIGINT) };
        }
    }

    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for ChildProc {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            self.kill();
        }
    }
}

impl Launcher for CommandLauncher {
    fn launch(&self, args: &[String]) -> Result<Box<dyn Proc>> {
        let program = std::env::var(PROGRAM_ENV).unwrap_or_else(|_| "gpu-screen-recorder".into());
        spawn(&program, args)
    }
}

/// Starts `program` so that it gets SIGINT when the spawning thread (the
/// long-lived engine thread) dies, even without unwinding: a killed daemon
/// never leaves a recorder capturing on its own.
fn spawn(program: &str, args: &[String]) -> Result<Box<dyn Proc>> {
    use std::os::unix::process::CommandExt;
    let parent = std::process::id() as libc::pid_t;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: prctl(2) and getppid(2) are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGINT) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent died before prctl: no signal will come.
            if libc::getppid() != parent {
                return Err(std::io::Error::other("valw exited"));
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .with_context(|| format!("failed to start {program}"))?;
    Ok(Box::new(ChildProc(child)))
}

/// How long an old recorder found on the socket gets to stop.
const ORPHAN_GRACE: Duration = Duration::from_secs(3);

/// Makes `socket` free for a new recorder. A dead socket file is removed;
/// a recorder still answering on it (left by a daemon that was killed) is
/// asked to stop, and if it doesn't, this fails: two recorders must never
/// capture at once.
pub fn clear_socket(socket: &Path) -> Result<()> {
    if UnixStream::connect(socket).is_err() {
        match std::fs::remove_file(socket) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("could not remove {}", socket.display()));
            }
            _ => return Ok(()),
        }
    }
    tracing::warn!(
        "an old gpu-screen-recorder answers on {}; stopping it",
        socket.display()
    );
    if let Ok(mut client) = Client::connect(socket, Duration::from_millis(500))
        && let Err(e) = client.request("stop", None, ORPHAN_GRACE)
    {
        tracing::warn!("the old gpu-screen-recorder did not take stop: {e:#}");
    }
    let deadline = Instant::now() + ORPHAN_GRACE;
    while UnixStream::connect(socket).is_ok() {
        if Instant::now() >= deadline {
            bail!(
                "an old gpu-screen-recorder is still running on {}; stop it first",
                socket.display()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_file(socket);
    Ok(())
}

/// Line-JSON client for gsr's `-ipc` socket.
pub struct Client {
    stream: UnixStream,
    buf: Vec<u8>,
    next_id: u64,
}

impl Client {
    /// Connects, retrying until the socket exists or `timeout` passes.
    pub fn connect(socket: &Path, timeout: Duration) -> Result<Client> {
        let deadline = Instant::now() + timeout;
        loop {
            match UnixStream::connect(socket) {
                Ok(stream) => {
                    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
                    return Ok(Client {
                        stream,
                        buf: Vec::new(),
                        next_id: 1,
                    });
                }
                Err(e) if Instant::now() >= deadline => {
                    bail!("cannot connect to {}: {e}", socket.display());
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// Sends one request and waits for the reply with the same id.
    pub fn request(
        &mut self,
        name: &str,
        data: Option<Value>,
        timeout: Duration,
    ) -> Result<Option<String>> {
        let id = self.next_id;
        self.next_id += 1;
        let mut req = json!({ "id": id, "name": name });
        if let Some(d) = data {
            req["data"] = d;
        }
        let mut line = req.to_string();
        line.push('\n');
        self.stream
            .write_all(line.as_bytes())
            .context("write to gpu-screen-recorder")?;

        let deadline = Instant::now() + timeout;
        loop {
            while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let raw: Vec<u8> = self.buf.drain(..=pos).collect();
                let Ok(reply) = serde_json::from_slice::<Value>(&raw) else {
                    continue;
                };
                if reply["id"].as_u64() != Some(id) {
                    continue;
                }
                let data = match &reply["data"] {
                    Value::Null => None,
                    Value::String(s) => Some(s.clone()),
                    other => Some(other.to_string()),
                };
                return match reply["result"].as_str() {
                    Some("ok") => Ok(data),
                    _ => Err(anyhow!(data.unwrap_or_else(|| "unknown error".into()))),
                };
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("gpu-screen-recorder did not answer {name} in time");
            }
            self.stream.set_read_timeout(Some(left))?;
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => bail!("gpu-screen-recorder closed the socket"),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => return Err(e).context("read from gpu-screen-recorder"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamebar::fake_gsr::ThreadLauncher;

    fn spec(game_audio: bool, mic: bool, replay: Option<u32>) -> Spec {
        Spec {
            output: "HDMI-A-1".into(),
            replay_seconds: replay,
            game_audio,
            mic,
            tmp: "/clips/.tmp".into(),
            socket: "/run/valw/gsr.sock".into(),
        }
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn replay_argv_pinned() {
        let got = args(&spec(true, false, Some(30)), &config::Gamebar::default());
        let want = s(&[
            "-w",
            "HDMI-A-1",
            "-c",
            "mp4",
            "-f",
            "60",
            "-k",
            "h264",
            "-encoder",
            "gpu",
            "-q",
            "high",
            "-cursor",
            "no",
            "-v",
            "no",
            "-r",
            "30",
            "-replay-storage",
            "ram",
            "-o",
            "/clips/.tmp",
            "-ro",
            "/clips/.tmp",
            "-a",
            "default_output",
            "-ipc",
            "/run/valw/gsr.sock",
        ]);
        assert_eq!(got, want);
    }

    #[test]
    fn plain_argv_has_output_file() {
        let got = args(&spec(true, false, None), &config::Gamebar::default());
        assert!(!got.contains(&"-r".to_string()));
        assert!(!got.contains(&"-ro".to_string()));
        let o = got.iter().position(|x| x == "-o").unwrap();
        assert!(got[o + 1].starts_with("/clips/.tmp/rec-"));
        assert!(got[o + 1].ends_with(".mp4"));
    }

    #[test]
    fn audio_variants() {
        let cfg = config::Gamebar::default();
        let audio = |g, m| {
            let a = args(&spec(g, m, Some(30)), &cfg);
            a.iter().position(|x| x == "-a").map(|i| a[i + 1].clone())
        };
        assert_eq!(
            audio(true, true).as_deref(),
            Some("default_output|default_input")
        );
        assert_eq!(audio(false, true).as_deref(), Some("default_input"));
        assert_eq!(audio(false, false), None);
    }

    fn launch(dir: &Path, extra: &[&str]) -> (Box<dyn Proc>, PathBuf) {
        let sock = dir.join("gsr.sock");
        let mut a = s(extra);
        a.extend(s(&["-ipc", sock.to_str().unwrap()]));
        let proc = ThreadLauncher::default().launch(&a).unwrap();
        (proc, sock)
    }

    #[test]
    fn client_save_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().to_str().unwrap().to_string();
        let (mut proc, sock) = launch(dir.path(), &["-r", "30", "-o", &t, "-ro", &t]);
        let mut c = Client::connect(&sock, Duration::from_secs(5)).unwrap();
        let t5 = Duration::from_secs(5);
        let path = c
            .request("save-replay", Some(json!({"seconds": 30})), t5)
            .unwrap()
            .unwrap();
        assert!(Path::new(&path).exists());
        c.request("stop", None, t5).unwrap();
        let deadline = Instant::now() + t5;
        let code = loop {
            if let Some(code) = proc.try_wait() {
                break code;
            }
            assert!(Instant::now() < deadline, "fake did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(code, Some(0));
    }

    #[test]
    fn client_error_reply() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().to_str().unwrap().to_string();
        let (mut proc, sock) = launch(dir.path(), &["-r", "30", "-o", &t]);
        let mut c = Client::connect(&sock, Duration::from_secs(5)).unwrap();
        let err = c
            .request("start-replay-recording", None, Duration::from_secs(5))
            .unwrap_err();
        assert!(err.to_string().contains("-ro"), "{err}");
        proc.kill();
    }

    fn wait_exit(proc: &mut Box<dyn Proc>, limit: Duration) -> Option<Option<i32>> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(code) = proc.try_wait() {
                return Some(code);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn clear_socket_removes_a_dead_one() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("gsr.sock");
        clear_socket(&sock).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        assert!(sock.exists());
        clear_socket(&sock).unwrap();
        assert!(!sock.exists());
    }

    #[test]
    fn clear_socket_stops_an_orphan() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().to_str().unwrap().to_string();
        let (mut orphan, sock) = launch(dir.path(), &["-r", "30", "-o", &t, "-ro", &t]);
        Client::connect(&sock, Duration::from_secs(5)).unwrap();
        clear_socket(&sock).unwrap();
        assert_eq!(
            wait_exit(&mut orphan, Duration::from_secs(5)),
            Some(Some(0))
        );
        assert!(UnixStream::connect(&sock).is_err());
    }

    #[test]
    fn clear_socket_refuses_a_stubborn_orphan() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("gsr.sock");
        let l = ThreadLauncher {
            ignore_stop: true,
            ..Default::default()
        };
        let a = s(&["-r", "30", "-ipc", sock.to_str().unwrap()]);
        let mut orphan = l.launch(&a).unwrap();
        Client::connect(&sock, Duration::from_secs(5)).unwrap();
        let err = clear_socket(&sock).unwrap_err().to_string();
        assert!(err.contains("still running"), "{err}");
        assert_eq!(orphan.try_wait(), None, "left alone");
        assert!(UnixStream::connect(&sock).is_ok(), "its socket kept");
        orphan.kill();
    }

    #[test]
    fn stop_interrupts_first() {
        let mut child = spawn("sleep", &s(&["30"])).unwrap();
        let t0 = Instant::now();
        stop(&mut *child, Duration::from_secs(5));
        assert!(t0.elapsed() < Duration::from_secs(2), "SIGINT was enough");
        assert_eq!(child.try_wait(), Some(None));
    }

    #[test]
    fn stop_kills_after_the_grace() {
        let script = "trap '' INT; while :; do sleep 0.05; done";
        let mut child = spawn("sh", &s(&["-c", script])).unwrap();
        // Let the shell set its trap.
        std::thread::sleep(Duration::from_millis(200));
        let t0 = Instant::now();
        stop(&mut *child, Duration::from_millis(300));
        assert!(t0.elapsed() >= Duration::from_millis(300));
        assert!(child.try_wait().is_some(), "gone");
    }

    #[test]
    fn stop_fake_gently() {
        let dir = tempfile::tempdir().unwrap();
        for stubborn in [false, true] {
            let l = ThreadLauncher {
                ignore_interrupt: stubborn,
                ..Default::default()
            };
            let sock = dir.path().join("g.sock");
            let mut p = l.launch(&s(&["-ipc", sock.to_str().unwrap()])).unwrap();
            stop(&mut *p, Duration::from_millis(200));
            assert!(p.try_wait().is_some());
            let want: &[&str] = if stubborn { &["int", "kill"] } else { &["int"] };
            assert_eq!(*l.signals.lock().unwrap(), want);
        }
    }

    #[test]
    fn child_gets_sigint_when_its_thread_dies() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(spawn("sleep", &s(&["30"])).unwrap());
        })
        .join()
        .unwrap();
        let mut child = rx.recv().unwrap();
        // Killed by a signal: no exit code.
        assert_eq!(wait_exit(&mut child, Duration::from_secs(5)), Some(None));
    }

    #[test]
    fn connect_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = Instant::now();
        let r = Client::connect(&dir.path().join("none.sock"), Duration::from_millis(200));
        assert!(r.is_err());
        assert!(t0.elapsed() < Duration::from_millis(600));
    }
}
