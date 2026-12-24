//! Small software painter for Clover's egui meshes. No device, thread, timer or
//! OS handle; output is a top-down premultiplied BGRA DIB (0xAARRGGBB).
use std::collections::HashMap;

#[path = "native_spans.rs"]
mod spans;
use eframe::egui::{
    self, ClippedPrimitive, Color32, TextureFilter, TextureId, TextureOptions, TextureWrapMode,
    TexturesDelta,
};
use egui::epaint::{ImageDelta, Mesh, Primitive, Vertex};
use spans::{Axis, Index};

const LIMIT: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Raster {
    pixels: Vec<u32>,
    textures: HashMap<TextureId, Tex>,
    xspan: Vec<Axis>,
}
struct Tex {
    w: usize,
    h: usize,
    opt: TextureOptions,
    pixels: Vec<u32>,
    index: Option<Index>,
}
#[derive(Clone, Copy)]
struct Box2 {
    l: usize,
    t: usize,
    r: usize,
    b: usize,
}
impl Box2 {
    fn intersects(self) -> bool {
        self.l < self.r && self.t < self.b
    }
    fn intersect(self, b: Self) -> Self {
        Self {
            l: self.l.max(b.l),
            t: self.t.max(b.t),
            r: self.r.min(b.r),
            b: self.b.min(b.b),
        }
    }
}

fn extent(w: usize, h: usize) -> Result<usize, String> {
    w.checked_mul(h)
        .filter(|n| *n <= LIMIT)
        .ok_or_else(|| "native texture/surface is too large".into())
}
#[inline]
fn pack(c: Color32) -> u32 {
    let [r, g, b, a] = c.to_array();
    u32::from_be_bytes([a, r, g, b])
}
#[inline]
fn unpack(c: u32) -> [f32; 4] {
    c.to_le_bytes().map(f32::from)
}
#[inline]
fn mul8(x: u32, y: u32) -> u32 {
    (x * y + 127) / 255
}
#[inline]
fn tint(a: u32, b: u32) -> u32 {
    if a == u32::MAX {
        return b;
    }
    if b == u32::MAX {
        return a;
    }
    let aa = a.to_le_bytes();
    let bb = b.to_le_bytes();
    u32::from_le_bytes(std::array::from_fn(|i| {
        mul8(aa[i] as u32, bb[i] as u32) as u8
    }))
}
#[inline]
fn lerp(a: u32, b: u32, f: u32) -> u32 {
    if a == b || f == 0 {
        return a;
    }
    if f == 256 {
        return b;
    }
    let g = 256 - f;
    const PAIR: u32 = 0x00ff00ff;
    let rb = (((a & PAIR) * g + (b & PAIR) * f + 0x800080) >> 8) & PAIR;
    let ag = ((((a >> 8) & PAIR) * g + ((b >> 8) & PAIR) * f + 0x800080) >> 8) & PAIR;
    rb | (ag << 8)
}
#[inline]
fn over(dst: &mut u32, src: u32) {
    let sa = src >> 24;
    if src == 0 {
        return;
    }
    if sa == 255 || *dst == 0 {
        *dst = src;
        return;
    }
    let inv = 255 - sa;
    let a = src.to_le_bytes();
    let d = dst.to_le_bytes();
    *dst = u32::from_le_bytes(std::array::from_fn(|i| {
        a[i].saturating_add(mul8(d[i] as u32, inv) as u8)
    }));
}
fn coordinate(i: i32, n: usize, wrap: TextureWrapMode) -> usize {
    let n = n as i32;
    (match wrap {
        TextureWrapMode::ClampToEdge => i.clamp(0, n - 1),
        TextureWrapMode::Repeat => i.rem_euclid(n),
        TextureWrapMode::MirroredRepeat => {
            let j = i.rem_euclid(2 * n);
            if j < n { j } else { 2 * n - 1 - j }
        }
    }) as usize
}
#[inline]
fn axis(u: f32, n: usize, linear: bool, wrap: TextureWrapMode) -> Axis {
    let q = u * n as f32 - if linear { 0.5 } else { 0. };
    let lo = q.floor();
    let i = lo as i32;
    if !linear {
        let a = coordinate(i, n, wrap);
        return Axis { a, b: a, f: 0 };
    }
    if i >= 0 && i < (n - 1) as i32 {
        return Axis {
            a: i as usize,
            b: i as usize + 1,
            f: ((q - lo) * 256.).round() as u32,
        };
    }
    Axis {
        a: coordinate(i, n, wrap),
        b: coordinate(i.saturating_add(1), n, wrap),
        f: ((q - lo) * 256.).round() as u32,
    }
}
impl Tex {
    #[inline]
    fn sample(&self, x: Axis, y: Axis) -> u32 {
        let r = y.a * self.w;
        let a = lerp(self.pixels[r + x.a], self.pixels[r + x.b], x.f);
        if y.f == 0 || y.a == y.b {
            return a;
        }
        let s = y.b * self.w;
        lerp(
            a,
            lerp(self.pixels[s + x.a], self.pixels[s + x.b], x.f),
            y.f,
        )
    }
    #[inline]
    fn uv(&self, u: f32, v: f32, linear: bool) -> u32 {
        self.sample(
            axis(u, self.w, linear, self.opt.wrap_mode),
            axis(v, self.h, linear, self.opt.wrap_mode),
        )
    }
    fn linear(&self, minifying: bool) -> bool {
        (if minifying {
            self.opt.minification
        } else {
            self.opt.magnification
        }) == TextureFilter::Linear
    }
}
impl Raster {
    pub(crate) fn render(
        &mut self,
        w: u32,
        h: u32,
        ppp: f32,
        items: &[ClippedPrimitive],
        delta: &mut TexturesDelta,
    ) -> Result<&[u32], String> {
        let result = self.paint_frame(w, h, ppp, items, delta);
        delta.clear(); // egui 0.37 asserts that the integration acknowledges all deltas.
        result
    }
    /// Repaint only the given half-open pixel rectangles `[l, t, r, b)` of the
    /// retained frame. Pixels outside them keep the previous frame; inside them
    /// the result is identical to a full render, because every primitive is
    /// replayed in the same order with its clip narrowed to the rectangle.
    pub(crate) fn render_rects(
        &mut self,
        w: u32,
        h: u32,
        ppp: f32,
        items: &[ClippedPrimitive],
        delta: &mut TexturesDelta,
        rects: &[[usize; 4]],
    ) -> Result<&[u32], String> {
        let result = self.paint_rects(w, h, ppp, items, delta, rects);
        delta.clear(); // egui 0.37 asserts that the integration acknowledges all deltas.
        result
    }
    fn paint_rects(
        &mut self,
        w: u32,
        h: u32,
        ppp: f32,
        items: &[ClippedPrimitive],
        delta: &TexturesDelta,
        rects: &[[usize; 4]],
    ) -> Result<&[u32], String> {
        if !(ppp > 0. && ppp.is_finite()) {
            return Err("invalid native raster scale".into());
        }
        let (w, h) = (w as usize, h as usize);
        let n = extent(w, h)?;
        for (&id, patches) in &delta.set {
            for patch in patches {
                self.update(id, patch)?
            }
        }
        if self.pixels.len() != n {
            return Err("partial native frame requires a retained surface".into());
        }
        let resolved = resolve(&self.textures, items, w, h, ppp)?;
        let workers = raster_workers();
        for rect in rects {
            let area = Box2 {
                l: rect[0].min(w),
                t: rect[1].min(h),
                r: rect[2].min(w),
                b: rect[3].min(h),
            };
            if !area.intersects() {
                continue;
            }
            for y in area.t..area.b {
                self.pixels[y * w + area.l..y * w + area.r].fill(0);
            }
            let rows = area.b - area.t;
            let bands = if rows * (area.r - area.l) >= 96 * 1024 {
                workers.min(rows / 32).max(1)
            } else {
                1
            };
            if bands <= 1 || resolved.is_empty() {
                let mut scratch = std::mem::take(&mut self.xspan);
                for &(tex, mesh, clip) in &resolved {
                    let c = clip.intersect(area);
                    if !c.intersects() {
                        continue;
                    }
                    paint(&mut self.pixels, w, c, ppp, tex, mesh, &mut scratch, 0)?;
                }
                self.xspan = scratch;
            } else {
                let band_h = rows.div_ceil(bands);
                let pixels = &mut self.pixels[..];
                let resolved = &resolved;
                let result = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(bands);
                    for (bi, chunk) in pixels[area.t * w..area.b * w]
                        .chunks_mut(band_h * w)
                        .enumerate()
                    {
                        let y_off = area.t + bi * band_h;
                        let bh = chunk.len() / w;
                        let band = Box2 {
                            l: area.l,
                            t: y_off,
                            r: area.r,
                            b: y_off + bh,
                        };
                        handles.push(scope.spawn(move || -> Result<(), String> {
                            let mut scratch = Vec::new();
                            for &(tex, mesh, clip) in resolved.iter() {
                                let c = clip.intersect(band);
                                if !c.intersects() {
                                    continue;
                                }
                                paint(chunk, w, c, ppp, tex, mesh, &mut scratch, y_off)?;
                            }
                            Ok(())
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("raster band panicked"))
                        .collect::<Result<Vec<_>, String>>()
                });
                result?;
            }
        }
        for id in &delta.free {
            self.textures.remove(id);
        }
        Ok(&self.pixels)
    }
    /// The most recent rendered frame, kept between paints for partial updates.
    pub(crate) fn frame(&self) -> &[u32] {
        &self.pixels
    }
    fn paint_frame(
        &mut self,
        w: u32,
        h: u32,
        ppp: f32,
        items: &[ClippedPrimitive],
        delta: &TexturesDelta,
    ) -> Result<&[u32], String> {
        if !(ppp > 0. && ppp.is_finite()) {
            return Err("invalid native raster scale".into());
        }
        let (w, h) = (w as usize, h as usize);
        let n = extent(w, h)?;
        for (&id, patches) in &delta.set {
            for patch in patches {
                self.update(id, patch)?
            }
        }
        self.pixels.resize(n, 0);
        self.pixels.fill(0);
        // Resolve and validate every primitive up front so worker threads
        // cannot fail halfway through a frame.
        let resolved = resolve(&self.textures, items, w, h, ppp)?;
        // Software rasterization dominates zoomed frames on large windows, so
        // paint independent row bands concurrently. Every pixel still sees the
        // primitives in the same order, so the result is bit-identical.
        let workers = raster_workers();
        let bands = workers.min(h / 32).max(1);
        if bands <= 1 || resolved.is_empty() {
            let mut scratch = std::mem::take(&mut self.xspan);
            for &(tex, mesh, clip) in &resolved {
                paint(&mut self.pixels, w, clip, ppp, tex, mesh, &mut scratch, 0)?;
            }
            self.xspan = scratch;
        } else {
            let band_h = h.div_ceil(bands);
            let pixels = &mut self.pixels[..];
            let resolved = &resolved;
            let result = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(bands);
                for (bi, chunk) in pixels.chunks_mut(band_h * w).enumerate() {
                    let y_off = bi * band_h;
                    let bh = chunk.len() / w;
                    let band = Box2 {
                        l: 0,
                        t: y_off,
                        r: w,
                        b: y_off + bh,
                    };
                    handles.push(scope.spawn(move || -> Result<(), String> {
                        let mut scratch = Vec::new();
                        for &(tex, mesh, clip) in resolved.iter() {
                            let c = clip.intersect(band);
                            if !c.intersects() {
                                continue;
                            }
                            paint(chunk, w, c, ppp, tex, mesh, &mut scratch, y_off)?;
                        }
                        Ok(())
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("raster band panicked"))
                    .collect::<Result<Vec<_>, String>>()
            });
            result?;
        }
        for id in &delta.free {
            self.textures.remove(id);
        }
        Ok(&self.pixels)
    }
    fn update(&mut self, id: TextureId, p: &ImageDelta) -> Result<(), String> {
        let egui::ImageData::Color(img) = &p.image;
        let [w, h] = img.size;
        if w == 0
            || h == 0
            || w > i32::MAX as usize / 2
            || h > i32::MAX as usize / 2
            || extent(w, h)? != img.pixels.len()
        {
            return Err("invalid native texture extent".into());
        }
        if let Some([x, y]) = p.pos {
            let t = self
                .textures
                .get_mut(&id)
                .ok_or("native texture patch has no base")?;
            if w > t.w || h > t.h || x > t.w - w || y > t.h - h {
                return Err("native texture patch out of bounds".into());
            }
            for (j, row) in img.pixels.chunks_exact(w).enumerate() {
                let at = (y + j) * t.w + x;
                for (d, &s) in t.pixels[at..at + w].iter_mut().zip(row) {
                    *d = pack(s)
                }
            }
            // A mutable atlas need not compress, and any old index is stale.
            t.index = None;
            t.opt = p.options;
        } else {
            let pixels: Vec<u32> = img.pixels.iter().copied().map(pack).collect();
            let index = Index::new(w, h, &pixels);
            self.textures.insert(
                id,
                Tex {
                    w,
                    h,
                    opt: p.options,
                    pixels,
                    index,
                },
            );
        }
        Ok(())
    }
}
/// Threads used to paint independent row bands of one frame.
fn raster_workers() -> usize {
    #[cfg(test)]
    {
        if let Ok(v) = std::env::var("CLOVER_RASTER_THREADS") {
            return match v.parse::<usize>() {
                Ok(n) if n > 0 => n,
                _ => 1,
            };
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 16)
}
/// Validate the primitive list once and resolve textures + pixel clip boxes.
fn resolve<'a>(
    textures: &'a HashMap<TextureId, Tex>,
    items: &'a [ClippedPrimitive],
    w: usize,
    h: usize,
    ppp: f32,
) -> Result<Vec<(&'a Tex, &'a Mesh, Box2)>, String> {
    let mut resolved: Vec<(&Tex, &Mesh, Box2)> = Vec::with_capacity(items.len());
    for item in items {
        let Primitive::Mesh(mesh) = &item.primitive else {
            return Err("unsupported native paint callback".into());
        };
        let r = item.clip_rect;
        let clip = Box2 {
            l: (r.left() * ppp).round().max(0.) as usize,
            t: (r.top() * ppp).round().max(0.) as usize,
            r: ((r.right() * ppp).round().max(0.) as usize).min(w),
            b: ((r.bottom() * ppp).round().max(0.) as usize).min(h),
        };
        if !clip.intersects() || mesh.indices.is_empty() {
            continue;
        }
        if !mesh.is_valid() || !mesh.indices.len().is_multiple_of(3) {
            return Err("invalid native triangle indices".into());
        }
        let Some(tex) = textures.get(&mesh.texture_id) else {
            return Err("missing native texture".into());
        };
        resolved.push((tex, mesh, clip));
    }
    Ok(resolved)
}
#[allow(clippy::too_many_arguments)]
fn paint(
    dst: &mut [u32],
    stride: usize,
    clip: Box2,
    ppp: f32,
    tex: &Tex,
    mesh: &Mesh,
    scratch: &mut Vec<Axis>,
    y_off: usize,
) -> Result<(), String> {
    if !mesh.is_valid() || !mesh.indices.len().is_multiple_of(3) {
        return Err("invalid native triangle indices".into());
    }
    let vs = &mesh.vertices;
    let mut ix = mesh.indices.as_slice();
    while ix.len() >= 3 {
        if ix.len() >= 6 && ix[3] == ix[2] && ix[4] == ix[1] {
            let (a, b, c, d) = (
                &vs[ix[0] as usize],
                &vs[ix[1] as usize],
                &vs[ix[2] as usize],
                &vs[ix[5] as usize],
            );
            if a.pos.y == b.pos.y
                && c.pos.y == d.pos.y
                && a.pos.x == c.pos.x
                && b.pos.x == d.pos.x
                && a.pos.x < b.pos.x
                && a.pos.y < c.pos.y
                && a.uv.y == b.uv.y
                && c.uv.y == d.uv.y
                && a.uv.x == c.uv.x
                && b.uv.x == d.uv.x
                && a.color == b.color
                && a.color == c.color
                && a.color == d.color
            {
                quad(dst, stride, clip, ppp, tex, a, d, scratch, y_off);
                ix = &ix[6..];
                continue;
            }
        }
        triangle(
            dst,
            stride,
            clip,
            ppp,
            tex,
            [vs[ix[0] as usize], vs[ix[1] as usize], vs[ix[2] as usize]],
            y_off,
        );
        ix = &ix[3..];
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)]
fn quad(
    dst: &mut [u32],
    stride: usize,
    clip: Box2,
    ppp: f32,
    tex: &Tex,
    a: &Vertex,
    d: &Vertex,
    scratch: &mut Vec<Axis>,
    y_off: usize,
) {
    let (x0, y0, x1, y1) = (a.pos.x * ppp, a.pos.y * ppp, d.pos.x * ppp, d.pos.y * ppp);
    let b = clip.intersect(Box2 {
        l: (x0 - 0.5).ceil() as usize,
        t: (y0 - 0.5).ceil() as usize,
        r: (x1 - 0.5).ceil() as usize,
        b: (y1 - 0.5).ceil() as usize,
    });
    if !b.intersects() {
        return;
    }
    let col = pack(a.color);
    let du = (d.uv.x - a.uv.x) / (x1 - x0);
    let dv = (d.uv.y - a.uv.y) / (y1 - y0);
    let linear = tex.linear((du.abs() * tex.w as f32).max(dv.abs() * tex.h as f32) > 1.);
    if du == 0. && dv == 0. {
        let c = tint(col, tex.uv(a.uv.x, a.uv.y, linear));
        if c == 0 {
            return;
        }
        for y in b.t..b.b {
            let row = &mut dst[(y - y_off) * stride + b.l..(y - y_off) * stride + b.r];
            if c >> 24 == 255 {
                row.fill(c)
            } else {
                for d in row {
                    over(d, c)
                }
            }
        }
        return;
    }
    scratch.clear();
    scratch.extend((b.l..b.r).map(|x| {
        axis(
            a.uv.x + (x as f32 + 0.5 - x0) * du,
            tex.w,
            linear,
            tex.opt.wrap_mode,
        )
    }));
    for y in b.t..b.b {
        let ay = axis(
            a.uv.y + (y as f32 + 0.5 - y0) * dv,
            tex.h,
            linear,
            tex.opt.wrap_mode,
        );
        let row = &mut dst[(y - y_off) * stride + b.l..(y - y_off) * stride + b.r];
        if du > 0.
            && tex.opt.wrap_mode == TextureWrapMode::ClampToEdge
            && row.len() >= 64
            && let Some(index) = &tex.index
        {
            index.visit(scratch, ay, |range, colors| {
                if let Some((top, bottom)) = colors {
                    let color = tint(col, lerp(top, bottom, ay.f));
                    solid_span(&mut row[range], color);
                } else {
                    for (d, &ax) in row[range.clone()].iter_mut().zip(&scratch[range]) {
                        over(d, tint(col, tex.sample(ax, ay)));
                    }
                }
            });
        } else {
            for (d, &ax) in row.iter_mut().zip(scratch.iter()) {
                over(d, tint(col, tex.sample(ax, ay)));
            }
        }
    }
}
#[inline]
fn solid_span(dst: &mut [u32], src: u32) {
    if src == 0 {
        return;
    }
    if src >> 24 == 255 || (dst.len() >= 12 && dst.iter().all(|d| *d == 0)) {
        dst.fill(src);
    } else {
        for d in dst {
            over(d, src);
        }
    }
}
// 8-bit subpixel integer edge equations give the shared diagonal to exactly
// one triangle, including at fractional scales. Interpolate UV/color in gamma
// space, like egui_glow's fragment shader.
fn triangle(
    dst: &mut [u32],
    stride: usize,
    clip: Box2,
    ppp: f32,
    tex: &Tex,
    mut v: [Vertex; 3],
    y_off: usize,
) {
    type P = (i64, i64);
    #[inline]
    fn edge(a: P, b: P, c: P) -> i64 {
        (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
    }
    #[inline]
    fn top(a: P, b: P) -> bool {
        b.1 < a.1 || (a.1 == b.1 && b.0 > a.0)
    }
    let mut p = v.map(|v| {
        let q = |x: f32| ((x * ppp * 256.).round() as i64).clamp(-(1 << 28), 1 << 28);
        (q(v.pos.x), q(v.pos.y))
    });
    let mut area = edge(p[0], p[1], p[2]);
    if area == 0 {
        return;
    }
    if area < 0 {
        v.swap(1, 2);
        p.swap(1, 2);
        area = -area
    }
    let bound = |i: i64| i.div_euclid(256).max(0) as usize;
    let b = clip.intersect(Box2 {
        l: bound(p[0].0.min(p[1].0).min(p[2].0)),
        t: bound(p[0].1.min(p[1].1).min(p[2].1)),
        r: bound(p[0].0.max(p[1].0).max(p[2].0) + 255),
        b: bound(p[0].1.max(p[1].1).max(p[2].1) + 255),
    });
    if !b.intersects() {
        return;
    }
    let x = b.l as i64 * 256 + 128;
    let y = b.t as i64 * 256 + 128;
    let pairs = [(p[1], p[2]), (p[2], p[0]), (p[0], p[1])];
    let mut row = pairs.map(|(a, b)| edge(a, b, (x, y)));
    let dx = pairs.map(|(a, b)| -(b.1 - a.1) * 256);
    let dy = pairs.map(|(a, b)| (b.0 - a.0) * 256);
    let cut = pairs.map(|(a, b)| i64::from(!top(a, b)));
    let inv = 1.0 / area as f32;
    let cols = v.map(|v| unpack(pack(v.color)));
    let flat = v[0].color == v[1].color && v[0].color == v[2].color;
    let uniform = v[0].uv == v[1].uv && v[0].uv == v[2].uv;
    let texture_area =
        ((v[1].uv - v[0].uv).rot90().dot(v[2].uv - v[0].uv)).abs() * tex.w as f32 * tex.h as f32;
    let linear = tex.linear(texture_area * 65536. > area as f32);
    let single = if uniform {
        tex.uv(v[0].uv.x, v[0].uv.y, linear)
    } else {
        0
    };
    for yy in b.t..b.b {
        let mut e = row;
        for d in &mut dst[(yy - y_off) * stride + b.l..(yy - y_off) * stride + b.r] {
            if e[0] >= cut[0] && e[1] >= cut[1] && e[2] >= cut[2] {
                let g = e[1] as f32 * inv;
                let h = e[2] as f32 * inv;
                let interp = |a: f32, b: f32, c: f32| a + (b - a) * g + (c - a) * h;
                let color = if flat {
                    pack(v[0].color)
                } else {
                    u32::from_le_bytes(std::array::from_fn(|i| {
                        interp(cols[0][i], cols[1][i], cols[2][i])
                            .round()
                            .clamp(0., 255.) as u8
                    }))
                };
                let tx = if uniform {
                    single
                } else {
                    tex.uv(
                        interp(v[0].uv.x, v[1].uv.x, v[2].uv.x),
                        interp(v[0].uv.y, v[1].uv.y, v[2].uv.y),
                        linear,
                    )
                };
                over(d, tint(color, tx));
            }
            for i in 0..3 {
                e[i] += dx[i]
            }
        }
        for i in 0..3 {
            row[i] += dy[i]
        }
    }
}

#[cfg(test)]
mod tests {
    use egui::{ColorImage, Pos2, Rect, Vec2};

    use super::*;
    fn rect_mesh(uv: Rect, c: Color32) -> Mesh {
        let mut m = Mesh::with_texture(TextureId::default());
        m.add_rect_with_uv(Rect::from_min_size(Pos2::ZERO, Vec2::splat(2.)), uv, c);
        m
    }
    fn image(p: Vec<Color32>, size: [usize; 2]) -> TexturesDelta {
        let mut d = TexturesDelta::default();
        d.push(
            TextureId::default(),
            ImageDelta::full(ColorImage::new(size, p), TextureOptions::LINEAR),
        );
        d
    }
    fn item(m: Mesh, clip: Rect) -> ClippedPrimitive {
        ClippedPrimitive {
            clip_rect: clip,
            primitive: Primitive::Mesh(m),
        }
    }
    #[test]
    fn quad_and_two_windings_cover_once_and_stay_premultiplied() {
        let c = Color32::from_rgba_premultiplied(100, 50, 25, 128);
        let mut m = rect_mesh(Rect::from_min_max(Pos2::ZERO, Pos2::ZERO), c);
        let mut r = Raster::default();
        assert_eq!(
            r.render(
                2,
                2,
                1.,
                &[item(m.clone(), Rect::EVERYTHING)],
                &mut image(vec![Color32::WHITE], [1, 1])
            )
            .unwrap(),
            &[0x80643219; 4]
        );
        m.indices[3..].copy_from_slice(&[3, 2, 1]); // Not the rectangle fast path.
        assert_eq!(
            r.render(
                2,
                2,
                1.,
                &[item(m, Rect::EVERYTHING)],
                &mut Default::default()
            )
            .unwrap(),
            &[0x80643219; 4]
        );
    }
    #[test]
    fn indexed_and_scalar_rendering_match_for_real_quad_paths_and_atlas_changes() {
        let id = TextureId::default();
        let mut fast = Raster::default();
        let mut plain = Raster::default();
        let (w, h) = (192, 96);
        let mut image = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let c = match (x + y / 7) / 28 % 4 {
                    0 => Color32::TRANSPARENT,
                    1 => Color32::from_rgba_unmultiplied(235, 114, 52, 98),
                    2 => Color32::from_rgb(12, 46, 74),
                    _ => Color32::from_rgba_unmultiplied(255, 255, 255, 238),
                };
                image.push(c);
            }
        }
        let full = ImageDelta::full(ColorImage::new([w, h], image), TextureOptions::LINEAR);
        fast.update(id, &full).unwrap();
        plain.update(id, &full).unwrap();
        assert!(fast.textures[&id].index.is_some());
        plain.textures.get_mut(&id).unwrap().index = None;
        let compare = |fast: &mut Raster, plain: &mut Raster| {
            for (scale, reverse) in [(0.8, false), (1.0, false), (1.43, false), (1.16, true)] {
                let mut m = Mesh::with_texture(id);
                let dest = Rect::from_min_size(Pos2::new(-8.27, 3.8), Vec2::new(280.4, 116.2));
                let mut uv = Rect::from_min_max(Pos2::new(-0.15, 0.07), Pos2::new(1.13, 0.93));
                if reverse {
                    std::mem::swap(&mut uv.min.x, &mut uv.max.x);
                }
                m.add_rect_with_uv(dest, uv, Color32::WHITE);
                m.add_rect_with_uv(
                    dest.translate(Vec2::new(45.75, 11.31)),
                    uv,
                    Color32::from_rgba_unmultiplied(160, 84, 66, 182),
                );
                let scene = [item(
                    m,
                    Rect::from_min_max(Pos2::new(4.29, 5.6), Pos2::new(320., 141.)),
                )];
                assert_eq!(
                    fast.render(410, 191, scale, &scene, &mut TexturesDelta::default())
                        .unwrap(),
                    plain
                        .render(410, 191, scale, &scene, &mut TexturesDelta::default())
                        .unwrap(),
                    "scale={scale}, reverse={reverse}"
                );
            }
        };
        compare(&mut fast, &mut plain);
        let patch = ImageDelta::partial(
            [43, 22],
            ColorImage::new([1, 1], vec![Color32::GREEN]),
            TextureOptions::LINEAR,
        );
        fast.update(id, &patch).unwrap();
        plain.update(id, &patch).unwrap();
        assert!(fast.textures[&id].index.is_none());
        compare(&mut fast, &mut plain);
    }
    #[test]
    fn source_over_and_clipping_respect_native_dpi() {
        let white = Color32::WHITE;
        let mut r = Raster::default();
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::ZERO);
        let red = rect_mesh(uv, Color32::RED);
        let half = rect_mesh(uv, Color32::from_rgba_premultiplied(0, 0, 128, 128));
        let crop = Rect::from_min_max(Pos2::new(0.5, 0.5), Pos2::new(1.5, 1.5));
        let out = r
            .render(
                4,
                4,
                2.,
                &[item(red, Rect::EVERYTHING), item(half, crop)],
                &mut image(vec![white], [1, 1]),
            )
            .unwrap();
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(
                    out[y * 4 + x],
                    if (1..3).contains(&x) && (1..3).contains(&y) {
                        0xff7f0080
                    } else {
                        0xffff0000
                    }
                );
            }
        }
    }
    #[test]
    fn interpolated_vertex_colors_and_shared_texture_uv_work() {
        let mut m = Mesh::with_texture(TextureId::default());
        for (pos, color) in [
            (Pos2::ZERO, Color32::RED),
            (Pos2::new(2., 0.), Color32::GREEN),
            (Pos2::new(0., 2.), Color32::BLUE),
        ] {
            m.vertices.push(Vertex {
                pos,
                uv: Pos2::ZERO,
                color,
            });
        }
        m.indices = vec![0, 1, 2];
        let mut r = Raster::default();
        let mut d = image(vec![Color32::WHITE], [1, 1]);
        let out = r
            .render(2, 2, 1., &[item(m, Rect::EVERYTHING)], &mut d)
            .unwrap();
        assert_eq!(out[0], 0xff804040);
        assert_eq!(out[3], 0);
    }
    #[test]
    fn font_atlas_patch_bilinear_and_free_order() {
        let mut r = Raster::default();
        let id = TextureId::default();
        let uv = Rect::from_min_max(Pos2::new(0.5, 0.5), Pos2::new(0.5, 0.5));
        let m = rect_mesh(uv, Color32::WHITE);
        let q = item(m, Rect::EVERYTHING);
        let mut d = image(vec![Color32::RED, Color32::BLACK], [2, 1]);
        d.push(
            id,
            ImageDelta::partial(
                [1, 0],
                ColorImage::new([1, 1], vec![Color32::GREEN]),
                TextureOptions::LINEAR,
            ),
        );
        d.free(id);
        assert_eq!(
            r.render(2, 2, 1., std::slice::from_ref(&q), &mut d)
                .unwrap(),
            &[0xff808000; 4]
        );
        assert!(r.render(2, 2, 1., &[q], &mut Default::default()).is_err());
    }
    #[test]
    fn uploaded_patch_is_bounded_and_empty_frame_clears() {
        let mut r = Raster::default();
        let mut d = image(vec![Color32::WHITE], [1, 1]);
        d.push(
            TextureId::default(),
            ImageDelta::partial(
                [usize::MAX, 0],
                ColorImage::new([1, 1], vec![Color32::RED]),
                TextureOptions::LINEAR,
            ),
        );
        assert!(r.render(1, 1, 1., &[], &mut d).is_err());
        assert_eq!(
            r.render(1, 1, 1., &[], &mut Default::default()).unwrap(),
            &[0]
        );
        assert!(
            r.render(u32::MAX, u32::MAX, 1., &[], &mut Default::default())
                .is_err()
        );
    }
}
