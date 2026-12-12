//! Hardware H.264/AAC MP4 encoder built on Windows.Media.Transcoding.
//!
//! Frames arrive as D3D11 surfaces at the *source* size; the transcoder scales
//! them to the target size on the GPU (the windows-capture crate's encoder only
//! crops, hence this module). Audio arrives as interleaved 16-bit PCM.

#[cfg(windows)]
use std::path::Path;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(windows)]
use std::sync::mpsc;
#[cfg(windows)]
use std::thread::JoinHandle;
#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
use anyhow::{Context, Result, anyhow};
#[cfg(windows)]
use parking_lot::Mutex;
#[cfg(windows)]
use windows::Foundation::{TimeSpan, TypedEventHandler};
#[cfg(windows)]
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
#[cfg(windows)]
use windows::Media::Core::{
    AudioStreamDescriptor, IMediaStreamDescriptor, MediaStreamSample, MediaStreamSource,
    MediaStreamSourceSampleRequestedEventArgs, MediaStreamSourceStartingEventArgs, VideoStreamDescriptor,
};
#[cfg(windows)]
use windows::Media::MediaProperties::{
    AudioEncodingProperties, ContainerEncodingProperties, MediaEncodingProfile, MediaEncodingSubtypes,
    VideoEncodingProperties,
};
#[cfg(windows)]
use windows::Media::Transcoding::MediaTranscoder;
#[cfg(windows)]
use windows::Security::Cryptography::CryptographicBuffer;
#[cfg(windows)]
use windows::Storage::{FileAccessMode, StorageFile};
#[cfg(windows)]
use windows::System::Threading::{ThreadPool, WorkItemHandler, WorkItemOptions, WorkItemPriority};
#[cfg(windows)]
use windows::core::{HSTRING, Interface};

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_BLOCK: u32 = AUDIO_CHANNELS * 2;

#[cfg(windows)]
pub struct SendSurface(pub IDirect3DSurface);
#[cfg(windows)]
unsafe impl Send for SendSurface {}

/// Ring-slot state shared with capture: 0 = free, > 0 = queued at that QPC
/// time (100 ns), < 0 = handed to the encoder at minus that time. The encoder
/// reads the texture shortly after it's handed over (MediaStreamSample's
/// Processed event never fires under MediaTranscoder), so capture treats a
/// slot as reusable a few frames after hand-over; see `slot_free`.
pub type SlotFlag = Arc<std::sync::atomic::AtomicI64>;

/// How long after hand-over a slot may be overwritten.
pub const SLOT_HANDOVER_GRACE_100NS: i64 = 2_000_000;
/// A slot queued this long is assumed abandoned (encoder gone).
pub const SLOT_STALE_100NS: i64 = 50_000_000;

pub fn slot_free(v: i64, now: i64) -> bool {
    v == 0 || (v < 0 && now + v > SLOT_HANDOVER_GRACE_100NS) || (v > 0 && now - v > SLOT_STALE_100NS)
}
#[cfg(windows)]
type VideoItem = Option<(SendSurface, TimeSpan, SlotFlag)>;
#[cfg(windows)]
type AudioItem = Option<(Vec<u8>, TimeSpan)>;

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub src_width: u32,
    pub src_height: u32,
    pub out_width: u32,
    pub out_height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub audio: bool,
}

#[cfg(windows)]
pub struct ChunkEncoder {
    frame_tx: mpsc::Sender<VideoItem>,
    audio_tx: mpsc::Sender<AudioItem>,
    thread: Option<JoinHandle<Result<()>>>,
    failed: Arc<AtomicBool>,
    consumed: Arc<AtomicU64>,
    _mss: SendMss,
    pub cfg: EncoderConfig,
    audio_samples_sent: u64,
    pub frames_sent: u64,
}

#[cfg(windows)]
struct SendMss(#[allow(dead_code)] MediaStreamSource);
#[cfg(windows)]
unsafe impl Send for SendMss {}

#[cfg(windows)]
impl ChunkEncoder {
    pub fn new(path: &Path, cfg: EncoderConfig) -> Result<Self> {
        let profile = MediaEncodingProfile::new()?;
        let vp = VideoEncodingProperties::new()?;
        vp.SetSubtype(&MediaEncodingSubtypes::H264()?)?;
        // No B-frames: the hardware encoder sometimes switches them on, and
        // the resulting reordered chunks play back jittery (frames out of
        // order, seeking stuck on keyframes). Constrained Baseline has none.
        let _ = vp.SetProfileId(windows::Media::MediaProperties::H264ProfileIds::ConstrainedBaseline()?);
        vp.SetBitrate(cfg.bitrate)?;
        vp.SetWidth(cfg.out_width)?;
        vp.SetHeight(cfg.out_height)?;
        vp.FrameRate()?.SetNumerator(cfg.fps)?;
        vp.FrameRate()?.SetDenominator(1)?;
        vp.PixelAspectRatio()?.SetNumerator(1)?;
        vp.PixelAspectRatio()?.SetDenominator(1)?;
        profile.SetVideo(&vp)?;
        if cfg.audio {
            let ap = AudioEncodingProperties::new()?;
            ap.SetSubtype(&MediaEncodingSubtypes::Aac()?)?;
            ap.SetBitrate(160_000)?;
            ap.SetChannelCount(AUDIO_CHANNELS)?;
            ap.SetSampleRate(AUDIO_RATE)?;
            ap.SetBitsPerSample(16)?;
            profile.SetAudio(&ap)?;
        } else {
            profile.SetAudio(None)?;
        }
        let cp = ContainerEncodingProperties::new()?;
        cp.SetSubtype(&MediaEncodingSubtypes::Mpeg4()?)?;
        profile.SetContainer(&cp)?;

        // Input descriptors: uncompressed BGRA at the source size, PCM audio.
        let vin = VideoEncodingProperties::CreateUncompressed(&MediaEncodingSubtypes::Bgra8()?, cfg.src_width, cfg.src_height)?;
        vin.FrameRate()?.SetNumerator(cfg.fps)?;
        vin.FrameRate()?.SetDenominator(1)?;
        let vdesc = VideoStreamDescriptor::Create(&vin)?;
        let mss = if cfg.audio {
            let ain = AudioEncodingProperties::CreatePcm(AUDIO_RATE, AUDIO_CHANNELS, 16)?;
            let adesc = AudioStreamDescriptor::Create(&ain)?;
            MediaStreamSource::CreateFromDescriptors(&vdesc, &adesc)?
        } else {
            MediaStreamSource::CreateFromDescriptor(&vdesc.cast::<IMediaStreamDescriptor>()?)?
        };
        mss.SetBufferTime(Duration::from_millis(0).into())?;
        mss.SetCanSeek(false)?;

        mss.Starting(&TypedEventHandler::<MediaStreamSource, MediaStreamSourceStartingEventArgs>::new(|_, a| {
            if let Some(a) = a.as_ref() {
                a.Request()?.SetActualStartPosition(TimeSpan { Duration: 0 })?;
            }
            Ok(())
        }))?;

        let (frame_tx, frame_rx) = mpsc::channel::<VideoItem>();
        let (audio_tx, audio_rx) = mpsc::channel::<AudioItem>();
        let frame_rx = Arc::new(Mutex::new(frame_rx));
        let consumed = Arc::new(AtomicU64::new(0));
        let consumed_cb = consumed.clone();
        let audio_rx = Arc::new(Mutex::new(audio_rx));

        mss.SampleRequested(&TypedEventHandler::<MediaStreamSource, MediaStreamSourceSampleRequestedEventArgs>::new(
            move |_, args| {
                let Some(args) = args.as_ref() else { return Ok(()) };
                let request = args.Request()?;
                let is_audio = request.StreamDescriptor()?.cast::<AudioStreamDescriptor>().is_ok();
                let deferral = request.GetDeferral()?;
                let frame_rx = frame_rx.clone();
                let audio_rx = audio_rx.clone();
                let consumed = consumed_cb.clone();
                ThreadPool::RunWithPriorityAndOptionsAsync(
                    &WorkItemHandler::new(move |_| {
                        if is_audio {
                            match audio_rx.lock().recv() {
                                Ok(Some((bytes, ts))) => {
                                    let buf = CryptographicBuffer::CreateFromByteArray(&bytes)?;
                                    let s = MediaStreamSample::CreateFromBuffer(&buf, ts)?;
                                    let frames = bytes.len() as i64 / AUDIO_BLOCK as i64;
                                    s.SetDuration(TimeSpan { Duration: frames * 10_000_000 / AUDIO_RATE as i64 })?;
                                    request.SetSample(&s)?;
                                }
                                _ => request.SetSample(None)?,
                            }
                        } else {
                            match frame_rx.lock().recv() {
                                Ok(Some((surf, ts, slot))) => {
                                    // The texture belongs to a reused ring slot:
                                    // capture keeps it until shortly after this.
                                    let s = MediaStreamSample::CreateFromDirect3D11Surface(&surf.0, ts)?;
                                    let r = request.SetSample(&s);
                                    slot.store(-crate::clock::qpc_100ns().max(1), Ordering::Release);
                                    consumed.fetch_add(1, Ordering::Relaxed);
                                    r?;
                                }
                                _ => request.SetSample(None)?,
                            }
                        }
                        deferral.Complete()?;
                        Ok(())
                    }),
                    WorkItemPriority::Normal,
                    WorkItemOptions::TimeSliced,
                )?;
                Ok(())
            },
        ))?;

        let transcoder = MediaTranscoder::new()?;
        transcoder.SetHardwareAccelerationEnabled(true)?;

        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
        let abs = std::path::absolute(path)?;
        let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(abs.as_os_str()))?.join()?;
        let stream = file.OpenAsync(FileAccessMode::ReadWrite)?.join()?;
        let prepared = transcoder.PrepareMediaStreamSourceTranscodeAsync(&mss, &stream, &profile)?.join()?;
        if !prepared.CanTranscode()? {
            return Err(anyhow!("transcoder refused profile: {:?}", prepared.FailureReason()?));
        }

        let failed = Arc::new(AtomicBool::new(false));
        let f2 = failed.clone();
        #[allow(dead_code)]
        struct Keep(MediaTranscoder, windows::Storage::Streams::IRandomAccessStream, windows::Media::Transcoding::PrepareTranscodeResult);
        // SAFETY: these WinRT objects are agile (free-threaded).
        unsafe impl Send for Keep {}
        let keep = Keep(transcoder, stream, prepared);
        let thread = std::thread::Builder::new().name("transcode".into()).spawn(move || -> Result<()> {
            let keep = keep;
            let r = keep.2.TranscodeAsync().and_then(|op| op.join());
            if let Err(e) = &r {
                f2.store(true, Ordering::Relaxed);
                log::error!("transcode failed: {e}");
            }
            r.map_err(|e| anyhow!("transcode: {e}"))
        })?;

        Ok(Self {
            frame_tx,
            audio_tx,
            thread: Some(thread),
            failed,
            consumed,
            _mss: SendMss(mss),
            cfg,
            audio_samples_sent: 0,
            frames_sent: 0,
        })
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    /// Frames handed over but not yet requested by the transcoder.
    pub fn queued(&self) -> u64 {
        self.frames_sent.saturating_sub(self.consumed.load(Ordering::Relaxed))
    }

    /// `ts_100ns` is relative to the chunk start.
    pub fn send_frame(&mut self, surface: IDirect3DSurface, ts_100ns: i64, slot: SlotFlag) -> Result<()> {
        self.frame_tx
            .send(Some((SendSurface(surface), TimeSpan { Duration: ts_100ns.max(0) }, slot)))
            .map_err(|_| anyhow!("encoder closed"))?;
        self.frames_sent += 1;
        Ok(())
    }

    /// Interleaved s16 stereo @ 48 kHz. Timestamps are derived from the sample
    /// count, so callers must keep the stream continuous (pad gaps with silence).
    pub fn send_audio(&mut self, pcm: Vec<u8>) -> Result<()> {
        if !self.cfg.audio || pcm.is_empty() {
            return Ok(());
        }
        let ts = (self.audio_samples_sent as i128 * 10_000_000 / AUDIO_RATE as i128) as i64;
        self.audio_samples_sent += (pcm.len() / AUDIO_BLOCK as usize) as u64;
        self.audio_tx.send(Some((pcm, TimeSpan { Duration: ts }))).map_err(|_| anyhow!("encoder closed"))?;
        Ok(())
    }

    pub fn audio_position_100ns(&self) -> i64 {
        (self.audio_samples_sent as i128 * 10_000_000 / AUDIO_RATE as i128) as i64
    }

    /// Signal end of stream and wait for the MP4 to be finalised.
    pub fn finish(mut self) -> Result<()> {
        let _ = self.frame_tx.send(None);
        let _ = self.audio_tx.send(None);
        // Replace senders so later recv() calls see a closed channel.
        let (a, _) = mpsc::channel();
        let (b, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.frame_tx, a));
        drop(std::mem::replace(&mut self.audio_tx, b));
        if let Some(t) = self.thread.take() {
            t.join().map_err(|_| anyhow!("transcode thread panicked"))??;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for ChunkEncoder {
    fn drop(&mut self) {
        let _ = self.frame_tx.send(None);
        let _ = self.audio_tx.send(None);
    }
}
