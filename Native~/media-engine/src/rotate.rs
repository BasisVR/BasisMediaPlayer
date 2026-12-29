//! Quarter turns of a packed NV12 frame, for containers that state one.

use media_decode::Nv12Frame;

const BLOCK: usize = 32;

/// `frame` cropped to `width`x`height` (even sizes, inside the frame) and
/// turned `quarters` quarter turns clockwise.
pub fn turned(frame: Nv12Frame, width: u32, height: u32, quarters: u8) -> Nv12Frame {
    let w = (width.min(frame.width) & !1) as usize;
    let h = (height.min(frame.height) & !1) as usize;
    let (fw, fh) = (frame.width as usize, frame.height as usize);
    if quarters == 0 || w == 0 || h == 0 || frame.data.len() < fw * fh + fw * fh.div_ceil(2) {
        return frame;
    }
    let mut data = vec![0u8; w * h * 3 / 2];
    let (luma, chroma) = data.split_at_mut(w * h);
    let (y, uv) = frame.data.split_at(fw * fh);
    turn::<1>(y, fw, w, h, quarters, luma);
    turn::<2>(uv, fw, w / 2, h / 2, quarters, chroma);
    let (out_w, out_h) = if quarters % 2 == 1 { (h, w) } else { (w, h) };
    Nv12Frame {
        width: out_w as u32,
        height: out_h as u32,
        pts_us: frame.pts_us,
        color: frame.color,
        data,
    }
}

/// `w`x`h` samples of `N` bytes, rows `stride` bytes apart, into a tightly
/// packed plane. In blocks, so a quarter turn does not miss the cache on
/// every sample.
fn turn<const N: usize>(
    src: &[u8],
    stride: usize,
    w: usize,
    h: usize,
    quarters: u8,
    out: &mut [u8],
) {
    let (out_w, out_h) = if quarters % 2 == 1 { (h, w) } else { (w, h) };
    for by in (0..out_h).step_by(BLOCK) {
        for bx in (0..out_w).step_by(BLOCK) {
            for oy in by..(by + BLOCK).min(out_h) {
                for ox in bx..(bx + BLOCK).min(out_w) {
                    let (x, y) = match quarters {
                        1 => (oy, h - 1 - ox),
                        2 => (w - 1 - ox, h - 1 - oy),
                        _ => (w - 1 - oy, ox),
                    };
                    let from = y * stride + x * N;
                    let to = (oy * out_w + ox) * N;
                    out[to..to + N].copy_from_slice(&src[from..from + N]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::turned;
    use media_decode::{ColorInfo, Nv12Frame};

    /// Luma 0..23 over 6x4 (two padding columns, two padding rows).
    fn frame() -> Nv12Frame {
        let mut data = vec![255u8; 8 * 6];
        for y in 0..4 {
            for x in 0..6 {
                data[y * 8 + x] = (y * 6 + x) as u8;
            }
        }
        let mut uv = vec![255u8; 8 * 3];
        for y in 0..2 {
            for x in 0..3 {
                uv[y * 8 + x * 2] = (y * 3 + x) as u8;
                uv[y * 8 + x * 2 + 1] = 100 + (y * 3 + x) as u8;
            }
        }
        data.extend(uv);
        Nv12Frame {
            width: 8,
            height: 6,
            pts_us: 7,
            color: ColorInfo::default(),
            data,
        }
    }

    #[test]
    fn a_quarter_turn_clockwise_brings_the_lower_left_corner_to_the_top_left() {
        let f = turned(frame(), 6, 4, 1);
        assert_eq!((f.width, f.height, f.pts_us), (4, 6, 7));
        assert_eq!(&f.data[..4], &[18, 12, 6, 0]);
        assert_eq!(&f.data[20..24], &[23, 17, 11, 5]);
        assert_eq!(&f.data[24..28], &[3, 103, 0, 100]);
    }

    #[test]
    fn a_half_turn_and_three_quarters() {
        let f = turned(frame(), 6, 4, 2);
        assert_eq!((f.width, f.height), (6, 4));
        assert_eq!(&f.data[..6], &[23, 22, 21, 20, 19, 18]);
        let f = turned(frame(), 6, 4, 3);
        assert_eq!((f.width, f.height), (4, 6));
        assert_eq!(&f.data[..4], &[5, 11, 17, 23]);
        assert_eq!(&f.data[24..28], &[2, 102, 5, 105]);
    }

    #[test]
    fn four_quarter_turns_give_the_picture_back() {
        let once = turned(frame(), 6, 4, 2);
        let mut f = turned(frame(), 6, 4, 1);
        f = turned(f, 4, 6, 1);
        assert_eq!(f.data, once.data);
        f = turned(f, 6, 4, 3);
        f = turned(f, 4, 6, 3);
        assert_eq!(&f.data[..6], &[0, 1, 2, 3, 4, 5]);
    }
}
