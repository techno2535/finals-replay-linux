//! A pass-through media sink that sees what the encoder hands Media
//! Foundation's MP4 sink, before the MP4 sink takes it apart.
//!
//! The MP4 sink writes the sequence header from the encoder's media type into
//! avcC and drops any SPS/PPS inside the frames (MF_MPEG4SINK_SPSPPS_PASSTHROUGH
//! doesn't change that). If an encoder's reported header isn't what it encodes
//! with (issue #2), the file ends up with parameter sets that don't match its
//! frames and the right ones are gone. This proxy records the NAL units of the
//! first frames and the SPS/PPS in the first keyframe, so the avcC can be
//! checked against them and rewritten afterwards. Everything is forwarded to
//! the real sink unchanged.

#[cfg(windows)]
use std::sync::Arc;

#[cfg(windows)]
use parking_lot::Mutex;
#[cfg(windows)]
use windows::Win32::Media::MediaFoundation::*;
#[cfg(windows)]
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
#[cfg(windows)]
use windows::core::{GUID, HRESULT, IUnknown, Interface, Ref, Result, implement};

/// Frames whose NAL types are recorded.
const LOOK: usize = 3;

/// What the encoder's first frames held.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Tapped {
    /// NAL unit types of the first few frames.
    pub nals: Vec<Vec<u8>>,
    /// SPS and PPS NAL units of the first frame that carried any.
    pub params: Vec<Vec<u8>>,
    /// Frames seen.
    pub frames: usize,
}

impl Tapped {
    /// Records one encoded frame: Annex B (as encoders hand frames to the
    /// sink), or 4-byte length-prefixed.
    pub fn record(&mut self, frame: &[u8]) {
        self.frames += 1;
        if self.nals.len() >= LOOK && !self.params.is_empty() {
            return;
        }
        let units = if frame.starts_with(&[0, 0, 1]) || frame.starts_with(&[0, 0, 0, 1]) {
            crate::mp4info::annexb_units(frame)
        } else {
            crate::mp4info::nal_units(frame, 4)
        };
        if self.nals.len() < LOOK {
            self.nals.push(units.iter().map(|u| u[0] & 0x1f).collect());
        }
        if self.params.is_empty() {
            self.params = units.iter().filter(|u| matches!(u[0] & 0x1f, 7 | 8)).map(|u| u.to_vec()).collect();
        }
    }
}

#[cfg(windows)]
/// Wraps `inner` (an MP4 sink): returns the sink to hand the sink writer and
/// what it will have seen.
pub fn tap(inner: IMFMediaSink) -> Result<(IMFMediaSink, Arc<Mutex<Tapped>>)> {
    let fin: IMFFinalizableMediaSink = inner.cast()?;
    let seen = Arc::new(Mutex::new(Tapped::default()));
    let sink: IMFMediaSink = TapSink { inner, fin, streams: Mutex::new(Vec::new()), seen: seen.clone() }.into();
    Ok((sink, seen))
}

#[cfg(windows)]
#[implement(IMFFinalizableMediaSink, IMFMediaSink, IMFClockStateSink)]
struct TapSink {
    inner: IMFMediaSink,
    fin: IMFFinalizableMediaSink,
    /// Wrappers handed out, by the inner stream's identifier.
    streams: Mutex<Vec<(u32, IMFStreamSink)>>,
    seen: Arc<Mutex<Tapped>>,
}

#[cfg(windows)]
impl TapSink {
    /// The wrapper for an inner stream; only the first video stream is tapped.
    fn wrap(&self, s: IMFStreamSink) -> Result<IMFStreamSink> {
        let id = unsafe { s.GetIdentifier()? };
        let mut v = self.streams.lock();
        if let Some((_, w)) = v.iter().find(|(i, _)| *i == id) {
            return Ok(w.clone());
        }
        let video = unsafe { s.GetMediaTypeHandler().and_then(|h| h.GetMajorType()).is_ok_and(|m| m == MFMediaType_Video) };
        let w: IMFStreamSink = TapStream { inner: s, seen: if video { Some(self.seen.clone()) } else { None } }.into();
        v.push((id, w.clone()));
        Ok(w)
    }
}

#[cfg(windows)]
impl IMFMediaSink_Impl for TapSink_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        unsafe { self.inner.GetCharacteristics() }
    }
    fn AddStreamSink(&self, id: u32, t: Ref<IMFMediaType>) -> Result<IMFStreamSink> {
        let s = unsafe { self.inner.AddStreamSink(id, t.as_ref())? };
        self.wrap(s)
    }
    fn RemoveStreamSink(&self, id: u32) -> Result<()> {
        self.streams.lock().retain(|(i, _)| *i != id);
        unsafe { self.inner.RemoveStreamSink(id) }
    }
    fn GetStreamSinkCount(&self) -> Result<u32> {
        unsafe { self.inner.GetStreamSinkCount() }
    }
    fn GetStreamSinkByIndex(&self, i: u32) -> Result<IMFStreamSink> {
        let s = unsafe { self.inner.GetStreamSinkByIndex(i)? };
        self.wrap(s)
    }
    fn GetStreamSinkById(&self, id: u32) -> Result<IMFStreamSink> {
        let s = unsafe { self.inner.GetStreamSinkById(id)? };
        self.wrap(s)
    }
    fn SetPresentationClock(&self, c: Ref<IMFPresentationClock>) -> Result<()> {
        unsafe { self.inner.SetPresentationClock(c.as_ref()) }
    }
    fn GetPresentationClock(&self) -> Result<IMFPresentationClock> {
        unsafe { self.inner.GetPresentationClock() }
    }
    fn Shutdown(&self) -> Result<()> {
        self.streams.lock().clear();
        unsafe { self.inner.Shutdown() }
    }
}

#[cfg(windows)]
impl IMFFinalizableMediaSink_Impl for TapSink_Impl {
    fn BeginFinalize(&self, cb: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        unsafe { self.fin.BeginFinalize(cb.as_ref(), state.as_ref()) }
    }
    fn EndFinalize(&self, r: Ref<IMFAsyncResult>) -> Result<()> {
        unsafe { self.fin.EndFinalize(r.as_ref()) }
    }
}

#[cfg(windows)]
impl IMFClockStateSink_Impl for TapSink_Impl {
    fn OnClockStart(&self, t: i64, off: i64) -> Result<()> {
        unsafe { self.inner.cast::<IMFClockStateSink>()?.OnClockStart(t, off) }
    }
    fn OnClockStop(&self, t: i64) -> Result<()> {
        unsafe { self.inner.cast::<IMFClockStateSink>()?.OnClockStop(t) }
    }
    fn OnClockPause(&self, t: i64) -> Result<()> {
        unsafe { self.inner.cast::<IMFClockStateSink>()?.OnClockPause(t) }
    }
    fn OnClockRestart(&self, t: i64) -> Result<()> {
        unsafe { self.inner.cast::<IMFClockStateSink>()?.OnClockRestart(t) }
    }
    fn OnClockSetRate(&self, t: i64, r: f32) -> Result<()> {
        unsafe { self.inner.cast::<IMFClockStateSink>()?.OnClockSetRate(t, r) }
    }
}

#[cfg(windows)]
#[implement(IMFStreamSink, IMFMediaEventGenerator)]
struct TapStream {
    inner: IMFStreamSink,
    seen: Option<Arc<Mutex<Tapped>>>,
}

#[cfg(windows)]
impl IMFMediaEventGenerator_Impl for TapStream_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        unsafe { self.inner.GetEvent(flags) }
    }
    fn BeginGetEvent(&self, cb: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        unsafe { self.inner.BeginGetEvent(cb.as_ref(), state.as_ref()) }
    }
    fn EndGetEvent(&self, r: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        unsafe { self.inner.EndGetEvent(r.as_ref()) }
    }
    fn QueueEvent(&self, met: u32, ext: *const GUID, hr: HRESULT, v: *const PROPVARIANT) -> Result<()> {
        unsafe { self.inner.QueueEvent(met, ext, hr, v) }
    }
}

#[cfg(windows)]
impl IMFStreamSink_Impl for TapStream_Impl {
    fn GetMediaSink(&self) -> Result<IMFMediaSink> {
        unsafe { self.inner.GetMediaSink() }
    }
    fn GetIdentifier(&self) -> Result<u32> {
        unsafe { self.inner.GetIdentifier() }
    }
    fn GetMediaTypeHandler(&self) -> Result<IMFMediaTypeHandler> {
        unsafe { self.inner.GetMediaTypeHandler() }
    }
    fn ProcessSample(&self, s: Ref<IMFSample>) -> Result<()> {
        if let (Some(seen), Some(smp)) = (&self.seen, s.as_ref()) {
            let mut t = seen.lock();
            if t.nals.len() < LOOK || t.params.is_empty() {
                // Reading a sample's bytes doesn't change it.
                unsafe {
                    if let Ok(buf) = smp.ConvertToContiguousBuffer() {
                        let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                        if buf.Lock(&mut p, None, Some(&mut len)).is_ok() {
                            t.record(std::slice::from_raw_parts(p, len as usize));
                            let _ = buf.Unlock();
                        }
                    }
                }
            } else {
                t.frames += 1;
            }
        }
        unsafe { self.inner.ProcessSample(s.as_ref()) }
    }
    fn PlaceMarker(&self, kind: MFSTREAMSINK_MARKER_TYPE, value: *const PROPVARIANT, ctx: *const PROPVARIANT) -> Result<()> {
        unsafe { self.inner.PlaceMarker(kind, value, ctx) }
    }
    fn Flush(&self) -> Result<()> {
        unsafe { self.inner.Flush() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_first_frames() {
        let mut t = Tapped::default();
        // Annex B keyframe with SPS/PPS, then two P frames, the last length-prefixed.
        t.record(&[0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 4, 5, 0, 0, 1, 0x0c, 0xff]);
        t.record(&[0, 0, 0, 1, 0x09, 0x30, 0, 0, 1, 0x41, 7]);
        t.record(&[0, 0, 0, 2, 0x09, 0x30, 0, 0, 0, 2, 0x41, 8]);
        t.record(&[0, 0, 0, 1, 0x41, 9]);
        assert_eq!(t.nals, vec![vec![9, 7, 8, 5, 12], vec![9, 1], vec![9, 1]]);
        assert_eq!(t.params, vec![vec![0x67, 1, 2], vec![0x68, 3]]);
        assert_eq!(t.frames, 4);
        // Without in-band parameter sets nothing is taken.
        let mut t = Tapped::default();
        t.record(&[0, 0, 0, 1, 0x09, 0x10, 0, 0, 1, 0x65, 4]);
        assert!(t.params.is_empty());
        assert_eq!(t.nals, vec![vec![9, 5]]);
    }
}
