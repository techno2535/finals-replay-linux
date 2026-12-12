//! Frame source: one window, captured by the compositor itself.
//!
//! Hyprland advertises `ext_image_copy_capture_manager_v1` with
//! `ext_foreign_toplevel_image_capture_source_manager_v1` (the standard
//! window capture protocol), and `hyprland_toplevel_mapping_manager_v1`, which
//! turns a foreign-toplevel handle into the window address `game.rs` already
//! gives us. So the game's window is captured directly: no portal, no picker
//! and no permission dialog, the window does not have to be on a visible
//! workspace, and the cursor and any border are never part of the picture.
//!
//! The compositor renders the window into a DMA-BUF we allocate (GBM, on the
//! GPU the compositor names), and the same buffer goes on to `vapostproc` and
//! the encoder, so frames stay in video memory. A capture is only requested
//! when the sink wants a frame (about the recording frame rate; the OCR rate
//! while paused), which also bounds the compositor's work.
//!
//! The frame's time is the compositor's `presentation_time`, on
//! `CLOCK_MONOTONIC` like `clock`.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer_allocators::{DmaBufAllocator, prelude::*};
use gstreamer_video as gst_video;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1};
use wayland_protocols::ext::image_capture_source::v1::client::ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1;
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;

use super::source::{End, Frame, FrameSink, FrameSource, TICK_MS};
use super::va;
use crate::clock;
use crate::game::WindowId;

/// Hyprland's window-address mapping (see the protocol file for the source).
mod mapping {
    #![allow(clippy::all, non_upper_case_globals, non_camel_case_types, unused)]
    pub mod client {
        use wayland_client;
        use wayland_client::protocol::*;
        pub mod __interfaces {
            use wayland_client::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("src/linux/capture/protocols/hyprland-toplevel-mapping-v1.xml");
        }
        use self::__interfaces::*;
        wayland_scanner::generate_client_code!("src/linux/capture/protocols/hyprland-toplevel-mapping-v1.xml");
    }
}
use mapping::client::hyprland_toplevel_mapping_manager_v1::HyprlandToplevelMappingManagerV1;
use mapping::client::hyprland_toplevel_window_mapping_handle_v1::{self, HyprlandToplevelWindowMappingHandleV1};

/// Buffers in the pool: a few in flight in the compositor and the encoder,
/// one held as "the last picture" for repeats.
const POOL: usize = 8;
/// After this many failed captures in a row the source gives up (the
/// recorder restarts it).
const MAX_FAILURES: u32 = 40;

/// Where the early margin of requests starts (see `Pacer`).
const INITIAL_MARGIN_NS: i64 = 3_000_000;
/// How fast the margin follows the pictures' spacing error (per picture).
const PACER_GAIN: f64 = 0.03;

pub(super) const FOURCC_XR24: u32 = u32::from_le_bytes(*b"XR24");
const FOURCC_AR24: u32 = u32::from_le_bytes(*b"AR24");

pub struct HyprSource {
    window: WindowId,
}

impl HyprSource {
    pub fn new(window: WindowId) -> Self {
        Self { window }
    }
}

struct Toplevel {
    handle: ExtForeignToplevelHandleV1,
    address: Option<u64>,
    answered: bool,
}

/// What the session says the buffers must look like.
#[derive(Default)]
pub(super) struct Constraints {
    pub size: (u32, u32),
    pub device: Option<u64>,
    pub formats: Vec<(u32, Vec<u64>)>,
    /// A `done` has arrived since the last change: the set is complete.
    pub done: bool,
}

/// One DMA-BUF the compositor renders into and the encoder reads from.
struct Slot {
    /// The compositor's handle on the buffer (none for buffers made without one).
    wl_buffer: Option<WlBuffer>,
    /// Kept alive here; each frame's GstBuffer holds another reference, so
    /// the memory is not writable while the pipeline still uses the slot.
    memory: gst::Memory,
    _bo: gbm::BufferObject<()>,
    caps: gst::Caps,
    stride: u32,
    offset: u32,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(b) = &self.wl_buffer {
            b.destroy();
        }
    }
}

impl Slot {
    /// No frame handed to the pipeline still refers to this buffer.
    fn free(&self) -> bool {
        self.memory.is_writable()
    }
}

pub(super) struct Pool {
    size: (u32, u32),
    slots: Vec<Slot>,
    next: usize,
}

struct Pending {
    slot: usize,
    ts: Option<i64>,
}

#[derive(Default)]
pub(super) struct State {
    toplevels: Vec<Toplevel>,
    cons: Constraints,
    stopped: bool,
    pending: Option<Pending>,
    /// A frame that finished: (slot, presentation time).
    ready: Option<(usize, Option<i64>)>,
    /// The last capture failed with this reason.
    failed: Option<FailureReason>,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: <WlRegistry as wayland_client::Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(state: &mut Self, _: &ExtForeignToplevelListV1, event: ext_foreign_toplevel_list_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            state.toplevels.push(Toplevel { handle: toplevel, address: None, answered: false });
        }
    }
    event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(_: &mut Self, _: &ExtForeignToplevelHandleV1, _: ext_foreign_toplevel_handle_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<HyprlandToplevelWindowMappingHandleV1, usize> for State {
    fn event(state: &mut Self, _: &HyprlandToplevelWindowMappingHandleV1, event: hyprland_toplevel_window_mapping_handle_v1::Event, index: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(t) = state.toplevels.get_mut(*index) else { return };
        t.answered = true;
        if let hyprland_toplevel_window_mapping_handle_v1::Event::WindowAddress { address_hi, address_lo } = event {
            t.address = Some((address_hi as u64) << 32 | address_lo as u64);
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(state: &mut Self, _: &ExtImageCopyCaptureSessionV1, event: ext_image_copy_capture_session_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use ext_image_copy_capture_session_v1::Event as E;
        let c = &mut state.cons;
        // A new constraint set starts with the first event after a `done`.
        if c.done && !matches!(event, E::Stopped) {
            *c = Constraints::default();
        }
        match event {
            E::BufferSize { width, height } => c.size = (width, height),
            E::DmabufDevice { device } => c.device = device.try_into().ok().map(u64::from_ne_bytes),
            E::DmabufFormat { format, modifiers } => {
                let mods = modifiers.as_chunks::<8>().0.iter().map(|m| u64::from_ne_bytes(*m)).collect();
                c.formats.push((format, mods));
            }
            E::Done => c.done = true,
            E::Stopped => state.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(state: &mut Self, frame: &ExtImageCopyCaptureFrameV1, event: ext_image_copy_capture_frame_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use ext_image_copy_capture_frame_v1::Event as E;
        match event {
            E::PresentationTime { tv_sec_hi, tv_sec_lo, tv_nsec } => {
                let secs = (tv_sec_hi as i64) << 32 | tv_sec_lo as i64;
                if let Some(p) = state.pending.as_mut() {
                    p.ts = Some(secs * 10_000_000 + (tv_nsec / 100) as i64);
                }
            }
            E::Ready => {
                if let Some(p) = state.pending.take() {
                    state.ready = Some((p.slot, p.ts));
                }
                frame.destroy();
            }
            E::Failed { reason } => {
                state.pending = None;
                state.failed = Some(match reason {
                    WEnum::Value(r) => r,
                    WEnum::Unknown(_) => FailureReason::Unknown,
                });
                frame.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for State {
    fn event(_: &mut Self, _: &ZwpLinuxBufferParamsV1, _: zwp_linux_buffer_params_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

delegate_noop!(State: ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(State: ExtImageCaptureSourceV1);
delegate_noop!(State: ExtImageCopyCaptureManagerV1);
delegate_noop!(State: HyprlandToplevelMappingManagerV1);
delegate_noop!(State: ignore ZwpLinuxDmabufV1);
delegate_noop!(State: ignore WlBuffer);

/// The render node (`/dev/dri/renderD*`) of the GPU the compositor named by
/// device number: it may name the card node instead.
fn render_node(dev: u64) -> Option<PathBuf> {
    let (major, minor) = (libc::major(dev), libc::minor(dev));
    let want = std::fs::canonicalize(format!("/sys/dev/char/{major}:{minor}/device")).ok()?;
    std::fs::read_dir("/dev/dri").ok()?.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("renderD"))).find(|p| {
        let Ok(m) = std::fs::metadata(p) else { return false };
        use std::os::unix::fs::MetadataExt;
        let rdev = m.rdev();
        std::fs::canonicalize(format!("/sys/dev/char/{}:{}/device", libc::major(rdev), libc::minor(rdev))).ok().as_ref() == Some(&want)
    })
}

/// Picks the buffer format and modifiers: XRGB/ARGB with a single plane that
/// the compositor can render and the video processor can import.
fn choose_format(cons: &Constraints, node: &std::path::Path, device: &gbm::Device<File>) -> Result<(u32, gbm::Format, Vec<u64>)> {
    let va_mods = va::import_modifiers(node);
    for (fourcc, format) in [(FOURCC_XR24, gbm::Format::Xrgb8888), (FOURCC_AR24, gbm::Format::Argb8888)] {
        let Some((_, mods)) = cons.formats.iter().find(|(f, _)| *f == fourcc) else { continue };
        let usable: Vec<u64> = mods
            .iter()
            .copied()
            .filter(|m| va_mods.as_ref().is_none_or(|v| v.contains(m)))
            .filter(|m| device.format_modifier_plane_count(format, gbm::Modifier::from(*m)) == Some(1))
            .collect();
        if !usable.is_empty() {
            return Ok((fourcc, format, usable));
        }
    }
    bail!("no window buffer format both the compositor and the video processor support (compositor offers {:?}, video processor {:?})", cons.formats, va_mods)
}

impl Pool {
    pub(super) fn new(cons: &Constraints, node: &std::path::Path, wl: Option<(&ZwpLinuxDmabufV1, &QueueHandle<State>)>) -> Result<Self> {
        let (w, h) = cons.size;
        let file = std::fs::OpenOptions::new().read(true).write(true).open(node).with_context(|| format!("open {}", node.display()))?;
        let device = gbm::Device::new(file).context("gbm device")?;
        let (fourcc, format, mods) = choose_format(cons, node, &device)?;
        let mods: Vec<gbm::Modifier> = mods.into_iter().map(gbm::Modifier::from).collect();
        let video_info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Bgrx, w, h).build().context("video info")?;
        let allocator = DmaBufAllocator::new();
        let mut slots = Vec::with_capacity(POOL);
        for _ in 0..POOL {
            let bo = device
                .create_buffer_object_with_modifiers2::<()>(w, h, format, mods.iter().copied(), gbm::BufferObjectFlags::RENDERING)
                .context("allocate a window buffer")?;
            let modifier: u64 = bo.modifier().into();
            let (stride, offset) = (bo.stride_for_plane(0), bo.offset(0));
            let fd = bo.fd_for_plane(0).context("export window buffer")?;
            let size = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
            if size <= 0 {
                bail!("window buffer has no size");
            }
            let wl_buffer = wl.map(|(dmabuf, qh)| {
                let params = dmabuf.create_params(qh, ());
                params.add(fd.as_fd(), 0, offset, stride, (modifier >> 32) as u32, modifier as u32);
                let b = params.create_immed(w as i32, h as i32, fourcc, zwp_linux_buffer_params_v1::Flags::empty(), qh, ());
                params.destroy();
                b
            });
            // SAFETY: `fd` is a fresh dma-buf descriptor; the memory takes it over.
            let memory = unsafe { allocator.alloc_dmabuf(fd, size as usize) }.map_err(|e| anyhow!("wrap window buffer: {e}"))?;
            let caps = gst_video::VideoInfoDmaDrm::new(video_info.clone(), fourcc, modifier).to_caps().context("dma-buf caps")?;
            slots.push(Slot { wl_buffer, memory, _bo: bo, caps, stride, offset });
        }
        log::info!("capture buffers: {w}x{h} {} x{POOL} on {}", fourcc_name(fourcc), node.display());
        Ok(Pool { size: (w, h), slots, next: 0 })
    }

    /// Fills a buffer with noise through the allocator's own mapping (a
    /// stand-in for a window that is hard to encode, for tests).
    #[cfg(test)]
    pub(super) fn fill_noise(&mut self, slot: usize, seed: u64) -> Result<()> {
        let (w, h) = self.size;
        let mut x = 0x9e37_79b9_7f4a_7c15u64 ^ (seed + 1);
        self.slots[slot]
            ._bo
            .map_mut(0, 0, w, h, |m| {
                for c in m.buffer_mut().chunks_mut(8) {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let n = x.to_le_bytes();
                    c.copy_from_slice(&n[..c.len()]);
                }
            })
            .map_err(|e| anyhow!("map window buffer: {e}"))
    }

    /// The next buffer nothing is using, round robin so a buffer is reused as
    /// late as possible.
    pub(super) fn take(&mut self) -> Option<usize> {
        let n = self.slots.len();
        let i = (0..n).map(|k| (self.next + k) % n).find(|&i| self.slots[i].free())?;
        self.next = (i + 1) % n;
        Some(i)
    }

    pub(super) fn frame(&self, slot: usize, ts_100ns: i64) -> Result<Frame> {
        let s = &self.slots[slot];
        let mut buffer = gst::Buffer::new();
        {
            let b = buffer.get_mut().ok_or_else(|| anyhow!("buffer not writable"))?;
            b.append_memory(s.memory.clone());
            gst_video::VideoMeta::add_full(b, gst_video::VideoFrameFlags::empty(), gst_video::VideoFormat::Bgrx, self.size.0, self.size.1, &[s.offset as usize], &[s.stride as i32]).map_err(|e| anyhow!("video meta: {e}"))?;
        }
        Ok(Frame { buffer, caps: s.caps.clone(), width: self.size.0, height: self.size.1, ts_100ns })
    }
}

/// Times the requests so the pictures come about one frame time apart.
///
/// The compositor answers a request with the window's next picture, which is
/// whenever the window next produces one (a game's frames are irregular), so a
/// request made exactly one frame after the last picture would come back
/// later than that, on average, and the rate would be low. Requests are made
/// `margin` early instead, and the margin follows the error of the measured
/// spacing, which also absorbs the compositor's and our own latency.
struct Pacer {
    margin: i64,
}

impl Pacer {
    fn new() -> Self {
        Self { margin: INITIAL_MARGIN_NS }
    }

    /// A picture presented `gap` (ns) after the previous one, wanted `frame` apart.
    fn picture(&mut self, gap: i64, frame: i64) {
        // A long gap is a still window or a stall, not a timing error.
        let err = (gap - frame).clamp(-frame / 2, frame / 2);
        self.margin = (self.margin + (err as f64 * PACER_GAIN) as i64).clamp(0, frame);
    }

    /// When to ask for the picture after the one presented at `last`.
    fn next_request(&self, last: i64, frame: i64) -> i64 {
        last + frame - self.margin.min(frame)
    }
}

fn fourcc_name(f: u32) -> String {
    f.to_le_bytes().iter().map(|&b| b as char).collect()
}

fn mono_ns() -> i64 {
    clock::qpc_100ns() * 100
}

impl FrameSource for HyprSource {
    fn run(&mut self, stop: &AtomicBool, sink: &mut dyn FrameSink) -> Result<End> {
        let conn = Connection::connect_to_env().context("connect to the Wayland compositor")?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn).context("Wayland registry")?;
        let qh = queue.handle();
        let bind_err = |name: &str| format!("the compositor lacks {name}, so windows can't be captured directly");
        let list: ExtForeignToplevelListV1 = globals.bind(&qh, 1..=1, ()).with_context(|| bind_err("ext_foreign_toplevel_list_v1"))?;
        let map_mgr: HyprlandToplevelMappingManagerV1 = globals.bind(&qh, 1..=1, ()).with_context(|| bind_err("hyprland_toplevel_mapping_manager_v1"))?;
        let source_mgr: ExtForeignToplevelImageCaptureSourceManagerV1 = globals.bind(&qh, 1..=1, ()).with_context(|| bind_err("ext_foreign_toplevel_image_capture_source_manager_v1"))?;
        let copy_mgr: ExtImageCopyCaptureManagerV1 = globals.bind(&qh, 1..=1, ()).with_context(|| bind_err("ext_image_copy_capture_manager_v1"))?;
        let dmabuf: ZwpLinuxDmabufV1 = globals.bind(&qh, 4..=5, ()).with_context(|| bind_err("zwp_linux_dmabuf_v1"))?;

        let mut state = State::default();
        // The list announces every toplevel at once; then ask for each one's address.
        queue.roundtrip(&mut state)?;
        for (i, t) in state.toplevels.iter().enumerate() {
            // The protocol takes the handle as an object id (see the xml).
            map_mgr.get_window_for_toplevel(t.handle.id().protocol_id(), &qh, i);
        }
        queue.roundtrip(&mut state)?;
        let target = state.toplevels.iter().find(|t| t.address == Some(self.window.0)).map(|t| t.handle.clone());
        let Some(target) = target else {
            let known: Vec<String> = state.toplevels.iter().map(|t| t.address.map_or("?".into(), |a| format!("{a:#x}"))).collect();
            bail!("the compositor has no capturable window {:#x} (it knows {})", self.window.0, known.join(", "));
        };
        // The list is no longer needed; the session keeps its own view of the window.
        list.stop();
        let source = source_mgr.create_source(&target, &qh, ());
        let session = copy_mgr.create_session(&source, Options::empty(), &qh, ());
        // The constraints arrive in one batch ending in `done`.
        for _ in 0..5 {
            queue.roundtrip(&mut state)?;
            if state.cons.done {
                break;
            }
        }
        let mut pool: Option<Pool> = None;
        let mut node: Option<PathBuf> = state.cons.device.and_then(render_node);
        sink.started(node.as_deref());
        let mut failures = 0u32;
        let mut retry_at = 0i64;
        let mut last_tick = 0i64;
        let mut pacer = Pacer::new();
        // Round trip of a request (ask to picture ready), for the log.
        let (mut requested_at, mut trip_sum, mut trip_max, mut trips, mut slow_trips) = (0i64, 0i64, 0i64, 0u64, 0u64);
        let mut last_pres = 0i64;
        loop {
            if stop.load(Ordering::Relaxed) {
                log::info!("window pictures: {trips} received, request round trip {} us avg / {} us max, {slow_trips} over 30 ms, pacing margin {} us", trip_sum / 1000 / trips.max(1) as i64, trip_max / 1000, pacer.margin / 1000);
                return Ok(End::Stopped);
            }
            queue.dispatch_pending(&mut state)?;
            if state.stopped {
                return Ok(End::Closed);
            }

            // (Re)build the buffers when the constraints are new or changed.
            if state.cons.done && pool.as_ref().is_none_or(|p| p.size != state.cons.size) && state.pending.is_none() {
                pool = None;
                let (w, h) = state.cons.size;
                if w == 0 || h == 0 {
                    bail!("the window has no size");
                }
                if node.is_none() {
                    let dev = state.cons.device.ok_or_else(|| anyhow!("the compositor didn't name a GPU for window buffers"))?;
                    node = Some(render_node(dev).ok_or_else(|| anyhow!("no render node for GPU device {dev:#x}"))?);
                }
                if let Some(n) = &node {
                    pool = Some(Pool::new(&state.cons, n, Some((&dmabuf, &qh)))?);
                }
            }

            if let Some((slot, ts)) = state.ready.take() {
                failures = 0;
                last_tick = mono_ns();
                let trip = last_tick - requested_at;
                trip_sum += trip;
                trip_max = trip_max.max(trip);
                trips += 1;
                slow_trips += (trip > 30_000_000) as u64;
                if let Some(p) = &pool {
                    let ts = ts.unwrap_or_else(clock::qpc_100ns);
                    if last_pres > 0 {
                        pacer.picture(ts * 100 - last_pres, sink.interval_100ns() * 100);
                    }
                    last_pres = ts * 100;
                    sink.frame(p.frame(slot, ts)?);
                }
            }
            if let Some(reason) = state.failed.take() {
                // A size change makes the pending capture fail until the new
                // constraints arrive; anything else is counted.
                if reason != FailureReason::BufferConstraints {
                    failures += 1;
                    if failures >= MAX_FAILURES {
                        bail!("the compositor keeps failing to capture the window");
                    }
                    retry_at = mono_ns() + 50_000_000;
                }
            }

            // Ask for the next picture once the sink wants one.
            let now = mono_ns();
            let frame = sink.interval_100ns() * 100;
            let due = if last_pres > 0 { pacer.next_request(last_pres, frame) } else { 0 };
            let mut wait_ms = TICK_MS as i64;
            if let Some(p) = pool.as_mut().filter(|_| state.pending.is_none() && state.cons.done) {
                let at = due.max(retry_at);
                if now >= at {
                    requested_at = now;
                    if let Some(slot) = p.take() {
                        let frame = session.create_frame(&qh, ());
                        if let Some(b) = &p.slots[slot].wl_buffer {
                            frame.attach_buffer(b);
                        }
                        frame.damage_buffer(0, 0, p.size.0 as i32, p.size.1 as i32);
                        frame.capture();
                        state.pending = Some(Pending { slot, ts: None });
                    } else {
                        sink.dropped();
                    }
                } else {
                    wait_ms = wait_ms.min((at - now) / 1_000_000 + 1);
                }
            }
            if now - last_tick >= TICK_MS as i64 * 1_000_000 {
                last_tick = now;
                sink.tick();
            }

            conn.flush().ok();
            if let Some(guard) = queue.prepare_read() {
                let mut pfd = libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: one valid pollfd.
                let n = unsafe { libc::poll(&mut pfd, 1, wait_ms as i32) };
                if n > 0 {
                    guard.read().map_err(|e| anyhow!("Wayland connection: {e}"))?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_settles_where_the_spacing_is_right() {
        let frame = 16_666_667;
        let mut p = Pacer::new();
        // Pictures come 1.7 ms after the time asked for: the margin becomes that.
        for _ in 0..400 {
            let asked = p.next_request(0, frame);
            p.picture(asked + 1_700_000, frame);
        }
        assert!((p.margin - 1_700_000).abs() < 100_000, "{}", p.margin);
        // Pictures arriving early (a fast window) shrink it again, never below none.
        for _ in 0..1000 {
            p.picture(frame / 2, frame);
        }
        assert_eq!(p.margin, 0);
        // A still window (long gaps) cannot run the margin away.
        let mut p = Pacer::new();
        for _ in 0..1000 {
            p.picture(5 * frame, frame);
        }
        assert_eq!(p.margin, frame);
        assert_eq!(p.next_request(100, frame), 100);
    }

    struct Count {
        frames: Vec<(i64, i64)>,
        interval: i64,
    }

    impl FrameSink for Count {
        fn frame(&mut self, f: Frame) {
            self.frames.push((f.ts_100ns, clock::qpc_100ns()));
        }
        fn started(&mut self, _: Option<&std::path::Path>) {}
        fn dropped(&mut self) {}
        fn tick(&mut self) {}
        fn interval_100ns(&self) -> i64 {
            self.interval
        }
    }

    /// Needs a running compositor and a window to capture: set
    /// `FRL_TEST_WINDOW` to its Hyprland address (`0x...`).
    /// `cargo test --lib hypr_capture -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn hypr_capture_delivers_frames() {
        crate::gst::init().unwrap();
        let addr = std::env::var("FRL_TEST_WINDOW").expect("FRL_TEST_WINDOW");
        let window = WindowId(u64::from_str_radix(addr.trim_start_matches("0x"), 16).unwrap());
        let stop = AtomicBool::new(false);
        let mut sink = Count { frames: Vec::new(), interval: std::env::var("FRL_TEST_INTERVAL_US").ok().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0) * 10 };
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(5));
                stop.store(true, Ordering::Relaxed);
            });
            let end = HyprSource::new(window).run(&stop, &mut sink);
            println!("end: {end:?}");
        });
        let n = sink.frames.len();
        println!("{n} frames in 5 s");
        let lag: Vec<i64> = sink.frames.iter().map(|(t, now)| (now - t) / 10_000).collect();
        println!("capture-to-delivery lag ms (first 10): {:?}", &lag[..lag.len().min(10)]);
        let gaps: Vec<i64> = sink.frames.windows(2).map(|w| (w[1].0 - w[0].0) / 10_000).collect();
        println!("frame gaps ms (first 20): {:?}", &gaps[..gaps.len().min(20)]);
        let mut sorted = gaps.clone();
        sorted.sort();
        if let (Some(p50), Some(p95), Some(max)) = (sorted.get(sorted.len() / 2), sorted.get(sorted.len() * 95 / 100), sorted.last()) {
            println!("gap ms: median {p50}, p95 {p95}, max {max}");
        }
        assert!(n > 10);
    }
}
