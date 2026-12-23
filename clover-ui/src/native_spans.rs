//! An exact scanline shortcut for large, compressible textures (such as the four
//! antialiased petal masks). It never resamples a previously rendered frame.
//! Consecutive texels of the same original RGBA have one bilinear result for
//! the whole covered destination span; crossings keep the ordinary sampler.
use std::ops::Range;

#[derive(Clone, Copy)]
pub(super) struct Axis {
    pub(super) a: usize,
    pub(super) b: usize,
    pub(super) f: u32,
}
struct Run {
    until: u16,
    pixel: u32,
}
pub(super) struct Index {
    rows: Vec<usize>,
    runs: Vec<Run>,
}
impl Index {
    pub(super) fn new(w: usize, h: usize, pixels: &[u32]) -> Option<Self> {
        // Bound both construction and retained memory. Small glyph quads and
        // noisy/photographic textures stay on the original sampling path.
        if !(64..=4096).contains(&w)
            || !(32..=4096).contains(&h)
            || w.checked_mul(h) != Some(pixels.len())
        {
            return None;
        }
        let budget = (pixels.len() / 16).min(65_536);
        let mut rows = Vec::with_capacity(h + 1);
        let mut runs = Vec::new();
        for row in pixels.chunks_exact(w) {
            rows.push(runs.len());
            let mut start = 0;
            while start < w {
                let c = row[start];
                let n = row[start..]
                    .iter()
                    .position(|v| *v != c)
                    .unwrap_or(w - start);
                start += n;
                runs.push(Run {
                    until: start as u16,
                    pixel: c,
                });
                if runs.len() > budget {
                    return None;
                }
            }
        }
        rows.push(runs.len());
        Some(Self { rows, runs })
    }
    fn row(&self, y: usize) -> &[Run] {
        &self.runs[self.rows[y]..self.rows[y + 1]]
    }
    /// `xs` comes from a forward, clamp-to-edge quad and both column
    /// coordinates are nondecreasing. `None` requests the unchanged sampler.
    pub(super) fn visit(
        &self,
        xs: &[Axis],
        y: Axis,
        mut emit: impl FnMut(Range<usize>, Option<(u32, u32)>),
    ) {
        let top = self.row(y.a);
        let bottom = if y.f == 0 { top } else { self.row(y.b) };
        if xs.is_empty() || top.len() + bottom.len() > xs.len() / 2 {
            emit(0..xs.len(), None);
            return;
        }
        let mut a = top.partition_point(|r| usize::from(r.until) <= xs[0].a);
        let mut b = bottom.partition_point(|r| usize::from(r.until) <= xs[0].a);
        let mut i = 0;
        while i < xs.len() {
            let x = xs[i];
            while usize::from(top[a].until) <= x.a {
                a += 1;
            }
            while usize::from(bottom[b].until) <= x.a {
                b += 1;
            }
            let end = usize::from(top[a].until.min(bottom[b].until));
            let tail = &xs[i + 1..];
            let (n, color) = if x.b < end {
                (
                    tail.partition_point(|x| x.b < end),
                    Some((top[a].pixel, bottom[b].pixel)),
                )
            } else {
                (tail.partition_point(|x| x.a < end), None)
            };
            let next = i + n + 1;
            emit(i..next, color);
            i = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_and_fractional_forward_spans_match_every_original_texel_pair() {
        const W: usize = 196;
        const H: usize = 57;
        let pixels: Vec<u32> = (0..W * H)
            .map(|p| {
                let (x, y) = (p % W, p / W);
                match (x + y % 9) / 17 % 4 {
                    0 => 0,
                    1 => 0x53401227,
                    2 => 0xff225511,
                    _ => 0xb2b2b2b2,
                }
            })
            .collect();
        let idx = Index::new(W, H, &pixels).unwrap();
        for (start, step) in [(-2.2, 0.41f32), (0., 1.), (18.2, 1.79), (50.5, 3.13)] {
            let xs: Vec<_> = (0..320)
                .map(|i| {
                    let at = start + i as f32 * step;
                    let a = at.floor() as i32;
                    Axis {
                        a: a.clamp(0, W as i32 - 1) as usize,
                        b: (a + 1).clamp(0, W as i32 - 1) as usize,
                        f: ((at - at.floor()) * 256.).round() as u32,
                    }
                })
                .collect();
            for y in [
                Axis { a: 0, b: 1, f: 0 },
                Axis {
                    a: 12,
                    b: 13,
                    f: 137,
                },
                Axis {
                    a: H - 1,
                    b: H - 1,
                    f: 256,
                },
            ] {
                let mut next = 0;
                let mut solid = 0;
                idx.visit(&xs, y, |range, colors| {
                    assert_eq!(next, range.start);
                    next = range.end;
                    if let Some((a, b)) = colors {
                        solid += range.len();
                        for x in &xs[range] {
                            assert_eq!(a, pixels[y.a * W + x.a]);
                            assert_eq!(a, pixels[y.a * W + x.b]);
                            let ry = if y.f == 0 { y.a } else { y.b };
                            assert_eq!(b, pixels[ry * W + x.a]);
                            assert_eq!(b, pixels[ry * W + x.b]);
                        }
                    }
                });
                assert_eq!(next, xs.len());
                assert!(solid > 150);
            }
        }
    }
    #[test]
    fn tiny_or_incompressible_images_do_not_acquire_an_index() {
        assert!(Index::new(8, 8, &[0; 64]).is_none());
        assert!(Index::new(128, 64, &(0..128 * 64).collect::<Vec<_>>()).is_none());
        assert!(Index::new(128, 64, &[0; 64]).is_none());
    }
}
