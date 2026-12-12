//! Linux side of `align`: decoding footage frame by frame through GStreamer
//! (see `footage`), in the decoder's own NV12 (no colour conversion: only a
//! few pixels per frame are looked at).

use std::cell::RefCell;
use std::path::Path;

use anyhow::Result;

use super::FrameView;
use crate::footage::Decoder;

pub(crate) struct Reader {
    dec: Decoder,
    // Upstream's reader has them too; only tests read them here.
    #[allow(dead_code)]
    pub w: usize,
    #[allow(dead_code)]
    pub h: usize,
    /// The frame's planes copied back to back (they may sit in GPU memory or
    /// apart), reused for every frame.
    buf: RefCell<Vec<u8>>,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self> {
        let dec = Decoder::open(path)?;
        let (w, h) = (dec.width as usize, dec.height as usize);
        Ok(Self { dec, w, h, buf: RefCell::new(Vec::new()) })
    }

    /// The next frame read is the first one at or after `pos_ms`.
    pub fn seek(&self, pos_ms: i64) -> Result<()> {
        self.dec.seek(pos_ms.max(0))
    }

    /// Next frame: (time in the file in ms, what `look` made of it; None for
    /// an empty sample), or None at the end of the file.
    pub fn next_with<R>(&self, look: impl FnOnce(&FrameView) -> R) -> Result<Option<(i64, Option<R>)>> {
        let Some(sample) = self.dec.next()? else { return Ok(None) };
        let t = Decoder::ms(&sample).unwrap_or(0);
        let mut buf = self.buf.borrow_mut();
        let r = Decoder::with_nv12(&sample, |p| {
            buf.clear();
            buf.extend_from_slice(p.y);
            buf.extend_from_slice(p.uv);
            (p.y.len(), p.stride, p.width, p.height)
        })?;
        let (uv, pitch, w, h) = r;
        let view = FrameView { w, h, data: &buf, pitch, uv };
        Ok(Some((t, Some(look(&view)))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testmedia::{self, Spec};

    #[test]
    fn reads_frames_in_order_and_seeks() {
        if !testmedia::available() {
            eprintln!("skipped: no H.264/AAC encoder");
            return;
        }
        let d = testmedia::dir("reader");
        let p = d.join("a.mp4");
        testmedia::write(&p, &Spec { fragment_ms: Some(1000), ..Spec::default() }).unwrap();
        let r = Reader::open(&p).unwrap();
        assert_eq!((r.w, r.h), (320, 240));
        // Every frame, in order, each 1000/30 ms after the last; the view
        // reads the picture (luma follows the frame number).
        let mut last = -1;
        let mut n = 0;
        while let Some((t, v)) = r.next_with(|f| (f.w, f.h, f.rgb(160, 120).map(|c| c.1))).unwrap() {
            assert!(t > last, "{t} after {last}");
            last = t;
            let (w, h, g) = v.unwrap();
            assert_eq!((w, h), (320, 240));
            let want = (20 + (n * 3) % 200) as f32;
            assert!((g.unwrap() - want).abs() < 8.0, "frame {n}: {g:?} vs {want}");
            n += 1;
        }
        assert_eq!(n, 150);
        // Back to 2 s: the next frame is the one at 2000 ms (frame 60, 2000 ms).
        r.seek(2000).unwrap();
        let (t, _) = r.next_with(|_| ()).unwrap().unwrap();
        assert!((2000..=2034).contains(&t), "{t}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
