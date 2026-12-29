// SPDX-License-Identifier: GPL-3.0-only

//! Live pictures of workspaces and windows, over the screencopy protocol and
//! shared memory.
//!
//! The compositor answers a capture after the first only once the source has
//! changed, so a session per source costs nothing while nothing moves.

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::time::Duration;

use cctk::screencopy::{
    CaptureFrame, CaptureOptions, CaptureSession, CaptureSource, FailureReason, Formats, Frame,
    Rect, ScreencopyFrameData, ScreencopyFrameDataExt, ScreencopyHandler, ScreencopySessionData,
    ScreencopySessionDataExt, ScreencopyState,
};
use cctk::sctk::reexports::calloop::timer::{TimeoutAction, Timer};
use cctk::wayland_client::protocol::wl_output::Transform;
use cctk::wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};
use cctk::wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};

use super::Event;
use super::wayland::AppData;

/// The longer side of a workspace's picture, in pixels.
const WORKSPACE_SIZE: u32 = 512;
/// The longer side of a window's picture, in pixels.
const TOPLEVEL_SIZE: u32 = 1280;
/// No source is this large. A buffer size beyond it is not to be trusted.
const MAX_SIDE: u32 = 16384;
/// The pixels are copied by the CPU, so a source which keeps changing is not
/// read more often than this.
const INTERVAL: Duration = Duration::from_millis(100);

/// A source which can be captured, whether or not it is being captured.
#[derive(Default)]
pub struct Capture {
    session: Option<Session>,
    /// Counts sessions, so that an answer meant for an old one is ignored.
    serial: u64,
}

struct Session {
    session: CaptureSession,
    buffer: Option<Buffer>,
}

struct Buffer {
    buffer: wl_buffer::WlBuffer,
    memory: File,
    size: (u32, u32),
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

struct SessionData {
    source: CaptureSource,
    serial: u64,
    data: ScreencopySessionData,
}

impl ScreencopySessionDataExt for SessionData {
    fn screencopy_session_data(&self) -> &ScreencopySessionData {
        &self.data
    }
}

struct FrameData {
    source: CaptureSource,
    serial: u64,
    data: ScreencopyFrameData,
}

impl ScreencopyFrameDataExt for FrameData {
    fn screencopy_frame_data(&self) -> &ScreencopyFrameData {
        &self.data
    }
}

impl AppData {
    pub(super) fn add_capture(&mut self, source: CaptureSource) {
        self.captures.entry(source.clone()).or_default();
        self.update_capture(&source);
    }

    pub(super) fn update_captures(&mut self) {
        let sources: Vec<_> = self.captures.keys().cloned().collect();
        for source in sources {
            self.update_capture(&source);
        }
    }

    /// Starts or stops capturing `source`, as the filter has it.
    fn update_capture(&mut self, source: &CaptureSource) {
        let wanted = self.wanted(source);
        let Some(capture) = self.captures.get_mut(source) else {
            return;
        };
        if !wanted {
            capture.session = None;
        } else if capture.session.is_none() {
            capture.serial += 1;
            let data = SessionData {
                source: source.clone(),
                serial: capture.serial,
                data: ScreencopySessionData::default(),
            };
            match self.screencopy_state.capturer().create_session(
                source,
                CaptureOptions::empty(),
                &self.queue_handle,
                data,
            ) {
                Ok(session) => {
                    capture.session = Some(Session {
                        session,
                        buffer: None,
                    });
                }
                Err(error) => log::error!("could not capture: {error}"),
            }
        }
    }

    fn session(&mut self, source: &CaptureSource, serial: u64) -> Option<&mut Session> {
        let capture = self.captures.get_mut(source)?;
        if capture.serial != serial {
            return None;
        }
        capture.session.as_mut()
    }

    /// Asks for the next picture of `source`.
    fn request_frame(&mut self, source: &CaptureSource, serial: u64) {
        let qh = self.queue_handle.clone();
        let Some(session) = self.session(source, serial) else {
            return;
        };
        let Some(buffer) = &session.buffer else {
            return;
        };
        let damage = [Rect {
            x: 0,
            y: 0,
            width: buffer.size.0 as i32,
            height: buffer.size.1 as i32,
        }];
        session.session.capture(
            &buffer.buffer,
            &damage,
            &qh,
            FrameData {
                source: source.clone(),
                serial,
                data: ScreencopyFrameData::default(),
            },
        );
        if let Err(error) = self.conn.flush() {
            log::error!("could not ask for a capture: {error}");
        }
    }

    fn allocate(&mut self, formats: &Formats) -> Option<Buffer> {
        let (width, height) = formats.buffer_size;
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return None;
        }
        if !formats.shm_formats.contains(&wl_shm::Format::Abgr8888) {
            log::error!("no suitable buffer format: {formats:?}");
            return None;
        }
        let length = i32::try_from(u64::from(width) * u64::from(height) * 4).ok()?;
        let memory =
            rustix::fs::memfd_create(c"cosmic-workspaces-shm", rustix::fs::MemfdFlags::CLOEXEC)
                .ok()?;
        rustix::fs::ftruncate(&memory, length as u64).ok()?;
        let qh = &self.queue_handle;
        let pool = self
            .shm_state
            .wl_shm()
            .create_pool(memory.as_fd(), length, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            width as i32 * 4,
            wl_shm::Format::Abgr8888,
            qh,
            (),
        );
        pool.destroy();
        Some(Buffer {
            buffer,
            memory: File::from(memory),
            size: (width, height),
        })
    }
}

/// Turns captured pixels into the picture GPUI draws: upright, no longer than
/// `limit` on either side, and in BGRA order.
fn picture(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    transform: Transform,
    limit: u32,
) -> Option<gpui::RenderImage> {
    use image::imageops;

    let mut image = image::RgbaImage::from_raw(width, height, rgba)?;
    let ratio = width.max(height) as f32 / limit as f32;
    if ratio > 1.0 {
        let side = |side: u32| ((side as f32 / ratio).round() as u32).max(1);
        image = imageops::thumbnail(&image, side(width), side(height));
    }
    // The transform is how the buffer was turned and flipped from upright.
    image = match transform {
        Transform::_90 => imageops::rotate90(&image),
        Transform::_180 => imageops::rotate180(&image),
        Transform::_270 => imageops::rotate270(&image),
        Transform::Flipped => imageops::flip_horizontal(&image),
        Transform::Flipped90 => imageops::rotate90(&imageops::flip_horizontal(&image)),
        Transform::Flipped180 => imageops::flip_vertical(&image),
        Transform::Flipped270 => imageops::rotate270(&imageops::flip_horizontal(&image)),
        _ => image,
    };
    for pixel in image.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(gpui::RenderImage::new(vec![image::Frame::new(image)]))
}

impl ScreencopyHandler for AppData {
    fn screencopy_state(&mut self) -> &mut ScreencopyState {
        &mut self.screencopy_state
    }

    fn init_done(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        session: &CaptureSession,
        formats: &Formats,
    ) {
        let Some(data) = session.data::<SessionData>() else {
            return;
        };
        let (source, serial) = (data.source.clone(), data.serial);
        let first = self
            .session(&source, serial)
            .is_some_and(|s| s.buffer.is_none());
        let buffer = self.allocate(formats);
        if let Some(session) = self.session(&source, serial) {
            // A new size needs a new buffer; a capture under way then fails and
            // is asked for again.
            session.buffer = buffer;
            if first {
                self.request_frame(&source, serial);
            }
        }
    }

    fn ready(&mut self, _: &Connection, _: &QueueHandle<Self>, frame: &CaptureFrame, info: Frame) {
        let Some(data) = frame.data::<FrameData>() else {
            return;
        };
        let (source, serial) = (data.source.clone(), data.serial);
        let Some(buffer) = self
            .session(&source, serial)
            .and_then(|s| s.buffer.as_ref())
        else {
            return;
        };
        let (width, height) = buffer.size;
        // Read rather than map the memory: the compositor shares it.
        let mut pixels = vec![0; width as usize * height as usize * 4];
        if let Err(error) = buffer.memory.read_exact_at(&mut pixels, 0) {
            log::error!("could not read a capture: {error}");
            return;
        }
        let transform = match info.transform {
            WEnum::Value(transform) => transform,
            WEnum::Unknown(_) => Transform::Normal,
        };
        let limit = match source {
            CaptureSource::Workspace(_) => WORKSPACE_SIZE,
            _ => TOPLEVEL_SIZE,
        };
        if let Some(image) = picture(width, height, pixels, transform, limit) {
            let image = Arc::new(image);
            match &source {
                CaptureSource::Workspace(handle) => {
                    self.emit(Event::WorkspaceImage(handle.clone(), image));
                }
                CaptureSource::Toplevel(handle) => {
                    self.emit(Event::ToplevelImage(handle.clone(), image));
                }
                CaptureSource::Output(_) => {}
            }
        }
        let timer = Timer::from_duration(INTERVAL);
        let inserted = self.loop_handle.insert_source(timer, move |_, (), state| {
            state.request_frame(&source, serial);
            TimeoutAction::Drop
        });
        if let Err(error) = inserted {
            log::error!("could not wait to capture again: {}", error.error);
        }
    }

    fn failed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        frame: &CaptureFrame,
        reason: WEnum<FailureReason>,
    ) {
        let Some(data) = frame.data::<FrameData>() else {
            return;
        };
        let (source, serial) = (data.source.clone(), data.serial);
        if reason == WEnum::Value(FailureReason::BufferConstraints) {
            // The new constraints have come with `init_done`.
            self.request_frame(&source, serial);
        } else if let Some(capture) = self.captures.get_mut(&source)
            && capture.serial == serial
        {
            log::warn!("capture failed: {reason:?}");
            capture.session = None;
        }
    }

    fn stopped(&mut self, _: &Connection, _: &QueueHandle<Self>, session: &CaptureSession) {
        let Some(data) = session.data::<SessionData>() else {
            return;
        };
        let (source, serial) = (data.source.clone(), data.serial);
        if let Some(capture) = self.captures.get_mut(&source)
            && capture.serial == serial
        {
            capture.session = None;
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for AppData {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

cctk::delegate_screencopy!(AppData);
delegate_noop!(AppData: ignore wl_buffer::WlBuffer);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_are_shrunk_turned_and_bgra() {
        let red = [255, 0, 0, 255].repeat(1024 * 512);
        let image = picture(1024, 512, red.clone(), Transform::Normal, 512).unwrap();
        let size = image.size(0);
        assert_eq!((size.width.0, size.height.0), (512, 256));
        assert_eq!(&image.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
        let image = picture(1024, 512, red, Transform::_90, 512).unwrap();
        let size = image.size(0);
        assert_eq!((size.width.0, size.height.0), (256, 512));
    }
}
