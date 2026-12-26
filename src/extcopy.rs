//! Capture through ext-image-copy-capture-v1, for compositors without
//! wlr-screencopy. It also captures single windows, by their
//! ext-foreign-toplevel identifier.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use image::RgbaImage;
use smithay_client_toolkit::shm::raw::RawPool;
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, event_created_child,
    globals::GlobalList,
    protocol::{wl_buffer::WlBuffer, wl_output::Transform, wl_shm::Format},
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self as handle, ExtForeignToplevelHandleV1},
        ext_foreign_toplevel_list_v1::{self as list, ExtForeignToplevelListV1},
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
        ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1},
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
        ext_image_copy_capture_session_v1::{self as session, ExtImageCopyCaptureSessionV1},
    },
};

use crate::frame::{self as pixels, Frame, SUPPORTED};
use crate::wayland::{Output, State, Wayland};

/// Long, because the compositor may be asking the user for permission.
const TIMEOUT: Duration = Duration::from_secs(60);

pub struct Globals {
    copy: ExtImageCopyCaptureManagerV1,
    outputs: ExtOutputImageCaptureSourceManagerV1,
}

impl Globals {
    pub fn bind(globals: &GlobalList, qh: &QueueHandle<State>) -> Option<Globals> {
        Some(Globals {
            copy: globals.bind(qh, 1..=1, ()).ok()?,
            outputs: globals.bind(qh, 1..=1, ()).ok()?,
        })
    }
}

/// One capture in flight.
pub struct Pending {
    size: (u32, u32),
    format: Option<Format>,
    // Kept until the pixels are read.
    pool: Option<RawPool>,
    buffer: Option<WlBuffer>,
    transform: Transform,
    result: Option<Result<()>>,
}

impl Pending {
    fn new() -> Pending {
        Pending {
            size: (0, 0),
            format: None,
            pool: None,
            buffer: None,
            transform: Transform::Normal,
            result: None,
        }
    }

    /// The pixels, B, G, R, X.
    fn finish(&mut self) -> Result<RgbaImage> {
        self.result.take().context("capture did not finish")??;
        let (w, h) = self.size;
        let format = self.format.context("ready without a format")?;
        let pool = self.pool.as_mut().context("ready without a buffer")?;
        let data = &pool.mmap()[..];
        let image = pixels::to_bgrx(format, w, h, w * 4, data, false)?;
        Ok(pixels::apply_transform(image, self.transform))
    }
}

impl Wayland {
    fn capture_sources(
        &mut self,
        sources: Vec<ExtImageCaptureSourceV1>,
        cursor: bool,
    ) -> Result<Vec<RgbaImage>> {
        let qh = self.queue.handle();
        let copy = &self
            .state
            .extcopy
            .as_ref()
            .context("no capture protocol")?
            .copy;
        let options = match cursor {
            true => Options::PaintCursors,
            false => Options::empty(),
        };
        let sessions: Vec<_> = sources
            .iter()
            .enumerate()
            .map(|(i, s)| copy.create_session(s, options, &qh, i))
            .collect();
        self.state.ext_captures = sources.iter().map(|_| Pending::new()).collect();
        let waited = self
            .dispatch_until(Instant::now() + TIMEOUT, |s| {
                s.ext_captures.iter().all(|c| c.result.is_some())
            })
            .context("screen capture failed");
        for session in sessions {
            session.destroy();
        }
        for source in sources {
            source.destroy();
        }
        waited?;
        let mut all = std::mem::take(&mut self.state.ext_captures);
        all.iter_mut().map(Pending::finish).collect()
    }

    /// `Capturer::capture` over this protocol.
    pub fn capture_outputs_ext(&mut self, outputs: &[Output], cursor: bool) -> Result<Vec<Frame>> {
        let qh = self.queue.handle();
        let ext = self.state.extcopy.as_ref().context("no capture protocol")?;
        let sources = outputs
            .iter()
            .map(|o| ext.outputs.create_source(&o.wl, &qh, ()))
            .collect();
        let images = self.capture_sources(sources, cursor)?;
        Ok(outputs
            .iter()
            .zip(images)
            .map(|(o, pixels)| Frame {
                output: o.geom.clone(),
                pixels: Arc::new(pixels),
            })
            .collect())
    }

    /// Whether single windows can only be captured this way.
    pub fn windows_need_ext(&self) -> bool {
        self.state.screencopy.is_none() && self.state.extcopy.is_some()
    }

    /// One window as RGBA. `id` is niri's window id, which is also the
    /// toplevel's identifier.
    pub fn capture_window_ext(&mut self, id: u64, cursor: bool) -> Result<RgbaImage> {
        let qh = self.queue.handle();
        let windows: ExtForeignToplevelImageCaptureSourceManagerV1 = self
            .globals
            .bind(&qh, 1..=1, ())
            .context("compositor can't capture single windows")?;
        let list: ExtForeignToplevelListV1 = self
            .globals
            .bind(&qh, 1..=1, ())
            .context("compositor has no window list")?;
        self.queue
            .roundtrip(&mut self.state)
            .context("Wayland round trip failed")?;
        let wanted = id.to_string();
        let found = self.state.toplevels.iter().find(|t| t.1 == wanted);
        let Some((handle, _)) = found else {
            bail!("window {id} is gone");
        };
        let source = windows.create_source(handle, &qh, ());
        let image = self.capture_sources(vec![source], cursor);
        list.stop();
        for (handle, _) in self.state.toplevels.drain(..) {
            handle.destroy();
        }
        let mut image = image?.pop().context("nothing captured")?;
        for px in image.pixels_mut() {
            let [b, g, r, _] = px.0;
            px.0 = [r, g, b, 255];
        }
        Ok(image)
    }
}

fn start(state: &mut State, s: &ExtImageCopyCaptureSessionV1, i: usize, qh: &QueueHandle<State>) {
    let Some(c) = state.ext_captures.get_mut(i) else {
        return;
    };
    // Constraints can be sent again; one frame is all that is needed.
    if c.buffer.is_some() || c.result.is_some() {
        return;
    }
    let (w, h) = c.size;
    let Some(format) = c.format else {
        c.result = Some(Err(anyhow!("compositor offered no format valw can read")));
        return;
    };
    match RawPool::new((w * h * 4) as usize, &state.shm) {
        Ok(mut pool) => {
            let buffer = pool.create_buffer(0, w as i32, h as i32, w as i32 * 4, format, (), qh);
            let frame = s.create_frame(qh, i);
            frame.attach_buffer(&buffer);
            frame.damage_buffer(0, 0, w as i32, h as i32);
            frame.capture();
            (c.pool, c.buffer) = (Some(pool), Some(buffer));
        }
        Err(e) => c.result = Some(Err(e).context("could not allocate a capture buffer")),
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, usize> for State {
    fn event(
        state: &mut Self,
        s: &ExtImageCopyCaptureSessionV1,
        event: session::Event,
        &i: &usize,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use session::Event;
        let Some(c) = state.ext_captures.get_mut(i) else {
            return;
        };
        match event {
            Event::BufferSize { width, height } => c.size = (width, height),
            Event::ShmFormat {
                format: WEnum::Value(format),
            } => {
                let rank = |f| SUPPORTED.iter().position(|&s| s == f);
                let better = c.format.is_none_or(|old| rank(format) < rank(old));
                if rank(format).is_some() && better {
                    c.format = Some(format);
                }
            }
            Event::Done => start(state, s, i, qh),
            Event::Stopped if c.result.is_none() => {
                c.result = Some(Err(anyhow!("the compositor refused the capture")));
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, usize> for State {
    fn event(
        state: &mut Self,
        f: &ExtImageCopyCaptureFrameV1,
        event: frame::Event,
        &i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use frame::Event;
        let Some(c) = state.ext_captures.get_mut(i) else {
            return;
        };
        match event {
            Event::Transform {
                transform: WEnum::Value(t),
            } => c.transform = t,
            Event::Ready => {
                c.result = Some(Ok(()));
                f.destroy();
            }
            Event::Failed { .. } => {
                c.result = Some(Err(anyhow!("the compositor refused the capture")));
                f.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let list::Event::Toplevel { toplevel } = event {
            state.toplevels.push((toplevel, String::new()));
        }
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        list::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let handle::Event::Identifier { identifier } = event
            && let Some(t) = state.toplevels.iter_mut().find(|t| &t.0 == handle)
        {
            t.1 = identifier;
        }
    }
}

wayland_client::delegate_noop!(State: ExtImageCopyCaptureManagerV1);
wayland_client::delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(State: ExtForeignToplevelImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(State: ExtImageCaptureSourceV1);
