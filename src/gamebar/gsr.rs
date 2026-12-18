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
    fn kill(&mut self);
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
        let child = Command::new(&program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to start {program}"))?;
        Ok(Box::new(ChildProc(child)))
    }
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

    #[test]
    fn connect_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = Instant::now();
        let r = Client::connect(&dir.path().join("none.sock"), Duration::from_millis(200));
        assert!(r.is_err());
        assert!(t0.elapsed() < Duration::from_millis(600));
    }
}
