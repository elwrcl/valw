use std::io;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use niri_ipc::{Action, Event, Request, Response, Window, Workspace, socket::Socket};

/// The niri release the pinned `niri-ipc` crate belongs to. Keep in sync
/// with the `niri-ipc = "=X.Y.0"` line in Cargo.toml (a test checks this).
pub const IPC_VERSION: (u32, u32) = (26, 4);

fn connect() -> Result<Socket> {
    Socket::connect().context("could not connect to niri (is NIRI_SOCKET set?)")
}

fn request(request: Request) -> Result<Response> {
    connect()?
        .send(request)
        .context("niri IPC request failed")?
        .map_err(|e| anyhow!("niri replied with an error: {e}"))
}

/// Name of the output niri has focused, if any.
pub fn focused_output() -> Result<Option<String>> {
    match request(Request::FocusedOutput)? {
        Response::FocusedOutput(output) => Ok(output.map(|o| o.name)),
        other => Err(anyhow!("unexpected niri reply: {other:?}")),
    }
}

/// The window niri has focused, if any.
#[allow(dead_code)] // used once the daemon lands
pub fn focused_window() -> Result<Option<Window>> {
    match request(Request::FocusedWindow)? {
        Response::FocusedWindow(window) => Ok(window),
        other => Err(anyhow!("unexpected niri reply: {other:?}")),
    }
}

/// Lets the user click a window; niri shows its own pick cursor.
/// `None` if they pressed Esc.
pub fn pick_window() -> Result<Option<Window>> {
    match request(Request::PickWindow)? {
        Response::PickedWindow(window) => Ok(window),
        other => Err(anyhow!("unexpected niri reply: {other:?}")),
    }
}

pub fn workspaces() -> Result<Vec<Workspace>> {
    match request(Request::Workspaces)? {
        Response::Workspaces(workspaces) => Ok(workspaces),
        other => Err(anyhow!("unexpected niri reply: {other:?}")),
    }
}

/// Has niri render window `id` into `path` (absolute) and waits until the
/// file is written.
pub fn screenshot_window(id: u64, path: &Path, cursor: bool, timeout: Duration) -> Result<()> {
    // Listen before asking, so the event can't come and go unseen.
    let mut events = connect()?;
    events
        .send(Request::EventStream)
        .context("niri IPC request failed")?
        .map_err(|e| anyhow!("niri replied with an error: {e}"))?;
    let read = events.read_events();
    let (tx, rx) = mpsc::channel();
    let wanted = path.to_path_buf();
    std::thread::spawn(move || {
        if wait_for_capture(read, &wanted) {
            let _ = tx.send(());
        }
    });

    let path = path
        .to_str()
        .context("the temporary screenshot path is not valid UTF-8")?;
    match request(Request::Action(Action::ScreenshotWindow {
        id: Some(id),
        write_to_disk: true,
        show_pointer: cursor,
        path: Some(path.to_owned()),
    }))? {
        Response::Handled => {}
        other => bail!("unexpected niri reply: {other:?}"),
    }
    rx.recv_timeout(timeout).map_err(|e| match e {
        mpsc::RecvTimeoutError::Timeout => anyhow!(
            "niri did not deliver the window screenshot within {}s",
            timeout.as_secs()
        ),
        mpsc::RecvTimeoutError::Disconnected => {
            anyhow!("niri's event stream ended before the window screenshot arrived")
        }
    })
}

/// Reads events until the one for `path`. Events this niri-ipc can't parse
/// (a newer niri) are skipped; `false` when the stream ends.
fn wait_for_capture(mut read: impl FnMut() -> io::Result<Event>, path: &Path) -> bool {
    loop {
        match read() {
            Ok(event) if is_our_capture(&event, path) => return true,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                tracing::debug!("skipping a niri event: {e}");
            }
            Err(_) => return false,
        }
    }
}

/// Whether `event` reports the screenshot written to `path`. niri reports
/// every screenshot on the stream, including its own bindings'.
pub fn is_our_capture(event: &Event, path: &Path) -> bool {
    matches!(event, Event::ScreenshotCaptured { path: Some(p) } if Path::new(p) == path)
}

/// Every window niri has.
pub fn windows() -> Result<Vec<Window>> {
    match request(Request::Windows)? {
        Response::Windows(windows) => Ok(windows),
        other => Err(anyhow!("unexpected niri reply: {other:?}")),
    }
}

/// `windows` most recently used first: the focused one, then by focus
/// time, then those never focused, by id.
pub fn mru(mut windows: Vec<Window>) -> Vec<Window> {
    windows.sort_by_key(|w| {
        let at = w.focus_timestamp.map(|t| (t.secs, t.nanos));
        (!w.is_focused, std::cmp::Reverse(at), w.id)
    });
    windows
}

/// The output showing the workspace a window is on, if niri knows it.
pub fn output_of(workspace_id: Option<u64>, workspaces: &[Workspace]) -> Option<String> {
    let id = workspace_id?;
    workspaces.iter().find(|w| w.id == id)?.output.clone()
}

/// niri's version string, e.g. "26.04 (Nixpkgs)".
pub fn version() -> Result<String> {
    match request(Request::Version)? {
        Response::Version(v) => Ok(v),
        other => Err(anyhow!("unexpected niri reply: {other:?}")),
    }
}

/// `(year, month)` from a niri version string like "26.04 (Nixpkgs)".
pub fn parse_version(v: &str) -> Option<(u32, u32)> {
    let (year, rest) = v.split_once('.')?;
    let month: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some((year.parse().ok()?, month.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, focused: bool, at: Option<u64>) -> Window {
        Window {
            id,
            title: None,
            app_id: None,
            pid: None,
            workspace_id: None,
            is_focused: focused,
            is_floating: false,
            is_urgent: false,
            layout: niri_ipc::WindowLayout {
                pos_in_scrolling_layout: None,
                tile_size: (0.0, 0.0),
                window_size: (0, 0),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: at.map(|secs| niri_ipc::Timestamp { secs, nanos: 0 }),
        }
    }

    #[test]
    fn most_recently_used_first() {
        let order: Vec<u64> = mru(vec![
            window(1, false, Some(10)),
            window(2, false, None),
            window(3, true, Some(5)),
            window(4, false, Some(20)),
            window(5, false, None),
        ])
        .iter()
        .map(|w| w.id)
        .collect();
        assert_eq!(order, [3, 4, 1, 2, 5]);
    }

    fn ws(id: u64, output: Option<&str>) -> Workspace {
        Workspace {
            id,
            idx: 1,
            name: None,
            output: output.map(str::to_owned),
            is_urgent: false,
            is_active: true,
            is_focused: false,
            active_window_id: None,
        }
    }

    #[test]
    fn only_our_capture_counts() {
        let ours = Path::new("/run/user/1000/valw-window-7.png");
        let captured = |p: Option<&str>| Event::ScreenshotCaptured {
            path: p.map(str::to_owned),
        };
        assert!(is_our_capture(
            &captured(Some("/run/user/1000/valw-window-7.png")),
            ours
        ));
        assert!(
            !is_our_capture(&captured(None), ours),
            "clipboard-only shot"
        );
        assert!(
            !is_our_capture(&captured(Some("/home/u/Pictures/Screenshot.png")), ours),
            "niri's own binding"
        );
        assert!(!is_our_capture(&Event::WindowClosed { id: 3 }, ours));
    }

    #[test]
    fn waiting_skips_events_it_cannot_parse() {
        let ours = Path::new("/run/user/1000/valw-window-7.png");
        let mut events = vec![
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown variant",
            )),
            Ok(Event::WindowClosed { id: 3 }),
            Ok(Event::ScreenshotCaptured {
                path: Some(ours.to_string_lossy().into_owned()),
            }),
        ]
        .into_iter();
        assert!(wait_for_capture(|| events.next().unwrap(), ours));
    }

    #[test]
    fn waiting_stops_when_the_stream_ends() {
        let ours = Path::new("/run/user/1000/valw-window-7.png");
        let eof = || Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        assert!(!wait_for_capture(eof, ours));
    }

    #[test]
    fn output_of_follows_the_workspace() {
        let all = [ws(1, Some("DP-1")), ws(2, Some("HDMI-A-1")), ws(3, None)];
        assert_eq!(output_of(Some(2), &all), Some("HDMI-A-1".to_owned()));
        assert_eq!(output_of(None, &all), None, "no workspace");
        assert_eq!(output_of(Some(9), &all), None, "unknown workspace");
        assert_eq!(output_of(Some(3), &all), None, "workspace without output");
    }

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("26.04 (Nixpkgs)"), Some((26, 4)));
        assert_eq!(parse_version("25.11"), Some((25, 11)));
        assert_eq!(parse_version("26.04.1-dev"), Some((26, 4)));
        assert_eq!(parse_version("unknown"), None);
    }

    #[test]
    fn ipc_version_matches_cargo_toml() {
        let (y, m) = IPC_VERSION;
        let pin = format!("niri-ipc = \"={y}.{m}.0\"");
        assert!(
            include_str!("../Cargo.toml").contains(&pin),
            "Cargo.toml should pin {pin}"
        );
    }
}
