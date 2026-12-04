//! Turning and mirroring frames as they're read (`rotate`, `flip`), so the
//! graph, the live view and recordings all see them upright.

use super::config::{Flip, Orientation, Rotate};
use super::{Captured, FrameSource, IngestError};
use crate::frame::Frame;
use std::time::{Duration, Instant};

/// `frame` turned clockwise, then mirrored. The identity gives the frame
/// back without copying it.
pub fn orient(frame: &Frame, o: Orientation) -> Frame {
    if o.is_identity() {
        return frame.clone();
    }
    let (w, h) = (frame.width() as usize, frame.height() as usize);
    let (ow, oh) = match o.rotate {
        Rotate::Deg90 | Rotate::Deg270 => (h, w),
        Rotate::Deg0 | Rotate::Deg180 => (w, h),
    };
    // The source pixel of output pixel (x, y): undo the mirror, then the turn.
    let source = |x: usize, y: usize| {
        let (x, y) = match o.flip {
            Flip::None => (x, y),
            Flip::Horizontal => (ow - 1 - x, y),
            Flip::Vertical => (x, oh - 1 - y),
        };
        let (sx, sy) = match o.rotate {
            Rotate::Deg0 => (x, y),
            Rotate::Deg90 => (y, h - 1 - x),
            Rotate::Deg180 => (w - 1 - x, h - 1 - y),
            Rotate::Deg270 => (w - 1 - y, x),
        };
        (sy * w + sx) as isize
    };
    let src = frame.rgb().as_chunks::<3>().0;
    let mut out = vec![0u8; ow * oh * 3];
    for (y, row) in out.as_chunks_mut::<3>().0.chunks_exact_mut(ow).enumerate() {
        // Along an output row the source moves by a fixed step.
        let mut at = source(0, y);
        let step = if ow > 1 { source(1, y) - at } else { 0 };
        for px in row {
            *px = src[at as usize];
            at += step;
        }
    }
    Frame::new(ow as u32, oh as u32, out).expect("the same pixels, sides perhaps swapped")
}

/// A source whose frames are turned and mirrored.
pub struct Oriented {
    inner: Box<dyn FrameSource>,
    orientation: Orientation,
}

impl Oriented {
    pub fn new(inner: Box<dyn FrameSource>, orientation: Orientation) -> Self {
        Self { inner, orientation }
    }
}

impl FrameSource for Oriented {
    fn next_frame(&mut self) -> Result<Option<Captured>, IngestError> {
        Ok(self.inner.next_frame()?.map(|c| Captured {
            frame: orient(&c.frame, self.orientation),
            ..c
        }))
    }

    fn due(&self) -> Option<Instant> {
        self.inner.due()
    }

    fn lossless(&self) -> bool {
        self.inner.lossless()
    }

    fn frame_interval(&self) -> Option<Duration> {
        self.inner.frame_interval()
    }

    fn describe(&self) -> String {
        format!("{}, {}", self.inner.describe(), self.orientation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3x2, each pixel's red value its letter:
    /// ```text
    /// a b c
    /// d e f
    /// ```
    fn letters() -> Frame {
        let rgb: Vec<u8> = b"abcdef".iter().flat_map(|&v| [v, 0, 0]).collect();
        Frame::new(3, 2, rgb).unwrap()
    }

    /// The frame's rows as text.
    fn rows(f: &Frame) -> Vec<String> {
        f.rgb()
            .chunks_exact(f.width() as usize * 3)
            .map(|row| {
                row.as_chunks::<3>()
                    .0
                    .iter()
                    .map(|p| p[0] as char)
                    .collect()
            })
            .collect()
    }

    fn turned(rotate: Rotate, flip: Flip) -> Vec<String> {
        rows(&orient(&letters(), Orientation { rotate, flip }))
    }

    #[test]
    fn quarter_turns_are_clockwise() {
        assert_eq!(turned(Rotate::Deg0, Flip::None), ["abc", "def"]);
        assert_eq!(turned(Rotate::Deg90, Flip::None), ["da", "eb", "fc"]);
        assert_eq!(turned(Rotate::Deg180, Flip::None), ["fed", "cba"]);
        assert_eq!(turned(Rotate::Deg270, Flip::None), ["cf", "be", "ad"]);
    }

    #[test]
    fn mirrors_come_after_the_turn() {
        assert_eq!(turned(Rotate::Deg0, Flip::Horizontal), ["cba", "fed"]);
        assert_eq!(turned(Rotate::Deg0, Flip::Vertical), ["def", "abc"]);
        assert_eq!(turned(Rotate::Deg90, Flip::Horizontal), ["ad", "be", "cf"]);
        assert_eq!(turned(Rotate::Deg90, Flip::Vertical), ["fc", "eb", "da"]);
        // Half a turn is both mirrors.
        assert_eq!(
            turned(Rotate::Deg180, Flip::Horizontal),
            turned(Rotate::Deg0, Flip::Vertical)
        );
    }

    #[test]
    fn sides_swap_on_a_quarter_turn() {
        let f = Frame::filled(640, 480, [1, 2, 3]).unwrap();
        let o = |rotate| Orientation {
            rotate,
            flip: Flip::None,
        };
        let q = orient(&f, o(Rotate::Deg270));
        assert_eq!((q.width(), q.height()), (480, 640));
        assert_eq!(&q.rgb()[..3], &[1, 2, 3]);
        let h = orient(&f, o(Rotate::Deg180));
        assert_eq!((h.width(), h.height()), (640, 480));
        // Single rows and columns too.
        let line = Frame::filled(1, 5, [9, 9, 9]).unwrap();
        assert_eq!(orient(&line, o(Rotate::Deg90)).width(), 5);
    }

    #[test]
    fn four_quarter_turns_give_the_frame_back() {
        let f = letters();
        let quarter = Orientation {
            rotate: Rotate::Deg90,
            flip: Flip::None,
        };
        let mut g = f.clone();
        for _ in 0..4 {
            g = orient(&g, quarter);
        }
        assert_eq!(g, f);
    }
}
