//! Display-only geometry for the petal rim. Fill, window region and hit targets
//! still use the original artwork. All metrics are in the same scene points.
pub const THREAD: u8 = 6;
pub const PEARLS: u8 = 7;
pub const FACETS: u8 = 8;
pub const RESPONSE: u8 = 5;
pub const DURATION: f64 = 1.20;

#[derive(Default)]
pub struct Activity {
    previous: Option<u64>,
    at: Option<f64>,
}
impl Activity {
    pub fn observe(&mut self, total: Option<u64>, t: f64) {
        if let Some(n) = total {
            if self.previous.is_some_and(|p| n > p) {
                self.at = Some(t)
            } else if self.previous.is_some_and(|p| n < p) {
                self.at = None
            }
            self.previous = Some(n);
        }
    }
    pub fn phase(&self, t: f64) -> Option<f32> {
        let age = t - self.at?;
        (0.0..DURATION)
            .contains(&age)
            .then_some((age / DURATION) as f32)
    }
}
pub fn response_light(phase: Option<f32>, position: f32) -> f32 {
    let Some(age) = phase else { return 0. };
    let d = (position - age).abs();
    let d = d.min(1. - d);
    let bump = (1. - d / 0.18).clamp(0., 1.);
    let envelope = (age * 8.).min(1.) * ((1. - age) * 5.).min(1.);
    bump * bump * (3. - 2. * bump) * envelope
}

pub struct Rim {
    pub fine: Vec<[f32; 2]>,
    pub beads: Vec<[f32; 2]>,
    pub facets: Vec<[f32; 2]>,
}
impl Rim {
    pub fn new(mut base: Vec<[f32; 2]>) -> Self {
        if base.last() == base.first() {
            base.pop();
        }
        let n = base.len();
        assert!(n >= 3, "expected closed petal");
        // Gentle symmetric smoothing in scene pixels; retains the inward cleft.
        for _ in 0..3 {
            let next = (0..n)
                .map(|i| {
                    let a = base[(i + n - 1) % n];
                    let b = base[i];
                    let c = base[(i + 1) % n];
                    [
                        (a[0] + 2. * b[0] + c[0]) * 0.25,
                        (a[1] + 2. * b[1] + c[1]) * 0.25,
                    ]
                })
                .collect();
            base = next;
        }
        let mut lengths = vec![0.];
        for i in 0..n {
            let a = base[i];
            let b = base[(i + 1) % n];
            lengths.push(lengths[i] + (a[0] - b[0]).hypot(a[1] - b[1]));
        }
        let length = lengths[n];
        let sample = |spacing: f32| {
            let count = (length / spacing).round().clamp(12., 256.) as usize;
            let mut j = 0;
            (0..count)
                .map(|k| {
                    let d = length * k as f32 / count as f32;
                    while j + 1 < n && lengths[j + 1] <= d {
                        j += 1;
                    }
                    let f = (d - lengths[j]) / (lengths[j + 1] - lengths[j]).max(f32::EPSILON);
                    let a = base[j];
                    let b = base[(j + 1) % n];
                    [a[0] + f * (b[0] - a[0]), a[1] + f * (b[1] - a[1])]
                })
                .collect()
        };
        Self {
            fine: sample(7.),
            beads: sample(11.5),
            facets: sample(44.),
        }
    }
    pub fn points(&self, style: u8) -> &[[f32; 2]] {
        match style {
            PEARLS => &self.beads,
            FACETS => &self.facets,
            _ => &self.fine,
        }
    }
}

pub fn light(anim: u8, position: f32, y: f32, t: f64, leaf: usize, phase: Option<f32>) -> f32 {
    let t = t as f32;
    let peak = |x: f32, w: f32| {
        let a = x.rem_euclid(1.);
        let d = a.min(1. - a);
        let u = (1. - d / w).max(0.);
        u * u * (3. - 2. * u)
    };
    match anim {
        0 => peak(position - t * 0.15 - leaf as f32 * 0.12, 0.12),
        1 => {
            // пульс: широкое мягкое пятно медленно обходит контур и дышит —
            // так свет занимает лишь часть контура, а не весь сразу.
            let beat = 0.62 + 0.38 * (t * 2.3 + leaf as f32 * 0.9).sin();
            peak(position - t * 0.06 - leaf as f32 * 0.11, 0.24) * beat
        }
        2 => ((t * 1.6 + position * 113. + leaf as f32 * 7.).sin().max(0.)).powi(7) * 0.65,
        3 => peak(y / 900. - t * 0.30 - leaf as f32 * 0.15, 0.13),
        RESPONSE => response_light(phase, position),
        _ => 0.,
    }
}

/// The backdrop is the interior the contour encloses: glyph styles keep the
/// legacy glyph band (their ink is the same band, only the character changes),
/// rim styles stop exactly at the inner edge of their own ink.
pub fn backdrop(r: &Rim, original: &[[f32; 2]], style: u8) -> Vec<[f32; 2]> {
    if style < THREAD {
        return original.to_vec();
    }
    let pts = match style {
        FACETS => &r.facets,
        PEARLS => &r.beads,
        _ => &r.fine,
    };
    let n = pts.len();
    let cx = pts.iter().map(|p| p[0]).sum::<f32>() / n as f32;
    let cy = pts.iter().map(|p| p[1]).sum::<f32>() / n as f32;
    // Half the ink width: thread is a 2 px stroke, a bead is a 1.75 px circle,
    // facet lines are 1.35 px wide.
    let inset = match style {
        PEARLS => 1.75,
        FACETS => 0.68,
        _ => 1.0,
    };
    pts.iter()
        .map(|p| {
            let dx = cx - p[0];
            let dy = cy - p[1];
            let f = inset / dx.hypot(dy).max(1.0);
            [p[0] + f * dx, p[1] + f * dy]
        })
        .collect()
}
pub fn hit_envelope(r: &Rim, original: &[[f32; 2]], style: u8) -> Vec<[f32; 2]> {
    if style < THREAD {
        return original.to_vec();
    }
    let pts = r.points(style);
    let n = pts.len();
    let area: f32 = (0..n)
        .map(|i| {
            let a = pts[i];
            let b = pts[(i + 1) % n];
            a[0] * b[1] - b[0] * a[1]
        })
        .sum();
    let w = match style {
        FACETS => 5.3,
        PEARLS => 4.8,
        _ => 3.8,
    } * area.signum();
    (0..n)
        .map(|i| {
            let a = pts[(i + n - 1) % n];
            let p = pts[i];
            let b = pts[(i + 1) % n];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let d = dx.hypot(dy).max(0.01);
            [p[0] + w * dy / d, p[1] - w * dx / d]
        })
        .collect()
}
/// Preserve hue in the tail; the tiny moving head catches light. No glow layer.
pub fn lit_rgb(rgb: [u8; 3], h: f32) -> [u8; 3] {
    let v = (h.clamp(0., 1.) * h.clamp(0., 1.)) * 0.70;
    rgb.map(|q| (q as f32 + (255. - q as f32) * v).round() as u8)
}
#[derive(Clone, Copy)]
pub struct ZoomTween {
    tangent: f32,
    from: f32,
    to: f32,
    at: f64,
}
impl ZoomTween {
    pub fn new(v: f32) -> Self {
        Self {
            tangent: 0.,
            from: v,
            to: v,
            at: 0.,
        }
    }
    pub fn sample(&mut self, now: f64, _displayed: f32, target: f32) -> f32 {
        const SECS: f32 = 0.42;
        let u = ((now - self.at) as f32 / SECS).clamp(0., 1.);
        let delta = self.to - self.from;
        let value = if u >= 1. {
            self.to
        } else {
            self.from + delta * (u * u * (3. - 2. * u)) + self.tangent * u * (1. - u) * (1. - u)
        };
        if self.to != target {
            // Keep the current position AND forward velocity when a trackpad
            // delivers fresh input every frame. A reversal never overshoots.
            let slope = delta * 6. * u * (1. - u) + self.tangent * (1. - u) * (1. - 3. * u);
            let d = target - value;
            self.from = value;
            self.to = target;
            self.at = now;
            self.tangent = if slope * d > 0. {
                slope.signum() * slope.abs().min(3. * d.abs())
            } else {
                0.
            };
        }
        value
    }
}
/// A short gesture gets ~two wheel detents of transparent breathing room.
pub fn capacity(scale: f32, max: f32) -> f32 {
    (scale * 1.16).min(max)
}
pub fn next_capacity(current: f32, target: f32, settled: bool, max: f32) -> f32 {
    if target > current + 0.0001 || (settled && target < current * 0.73) {
        capacity(target, max)
    } else {
        current
    }
}
/// Multiplicative zoom must be reversible: a positive and negative notch cancel.
pub fn wheel_target(scale: f32, points: f32, min: f32, max: f32) -> f32 {
    (scale * (points.clamp(-480., 480.) * (1.035_f32.ln() / 40.)).exp()).clamp(min, max)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zoom_has_visible_intermediate_steps_reverses_without_jump_and_stops() {
        let mut z = ZoomTween::new(1.0);
        assert_eq!(z.sample(2., 1., 1.4), 1.);
        let mid = z.sample(2.21, 1., 1.4);
        assert!((mid - 1.2).abs() < 0.001);
        assert_eq!(z.sample(2.21, mid, 0.8), mid);
        let back = z.sample(2.42, mid, 0.8);
        assert!(back < mid && back > 0.8);
        assert_eq!(z.sample(2.63, back, 0.8), 0.8);
        assert_eq!(z.sample(9., 0.8, 0.8), 0.8);
    }
    #[test]
    fn reversible_wheel_burst_stays_in_one_native_window() {
        let initial = 0.38358083;
        let cap = capacity(initial, 2.6);
        let mut cursor = initial;
        let mut size = cap;
        for sign in [1., 1., -1., 1., -1., -1.] {
            cursor = wheel_target(cursor, 40. * sign, 0.22, 2.6);
            size = next_capacity(size, cursor, false, 2.6);
            assert_eq!(size, cap);
        }
        assert!((cursor - initial).abs() < 0.000001);
        assert!(next_capacity(cap, cap * 1.1, false, 2.6) > cap);
        assert_eq!(next_capacity(cap, cap * 0.5, false, 2.6), cap);
        assert!(next_capacity(cap, cap * 0.5, true, 2.6) < cap);
    }
    #[test]
    fn continuously_retargeted_trackpad_moves_before_input_ends() {
        let mut z = ZoomTween::new(1.0);
        let mut sc = 1.;
        let mut count = 0;
        for i in 1..16 {
            let tgt = 1. + i as f32 * 0.02;
            let n = z.sample(i as f64 / 60., sc, tgt);
            if n > sc {
                count += 1
            };
            assert!(n <= tgt);
            sc = n;
        }
        assert!(count >= 13 && sc > 1.05, "{count} steps reaching {sc}");
    }
    #[test]
    fn style_masks_and_ink_are_distinct_but_do_not_pulse_at_rest() {
        let poly = vec![
            [0., 0.],
            [55., 0.],
            [120., 0.],
            [125., 65.],
            [110., 120.],
            [55., 125.],
            [0., 120.],
            [-5., 60.],
        ];
        let r = Rim::new(poly.clone());
        for a in 1..=5 {
            assert_eq!(backdrop(&r, &poly, a), poly, "glyph styles share the band");
        }
        for a in 6..9 {
            for b in (0..a).filter(|b| *b == 0 || *b >= 6) {
                assert_ne!(backdrop(&r, &poly, a), backdrop(&r, &poly, b));
            }
        }
        assert_eq!(hit_envelope(&r, &poly, 5), poly);
        assert_eq!(hit_envelope(&r, &poly, FACETS).len(), r.facets.len());
        assert_eq!(lit_rgb([10, 100, 200], 0.), [10, 100, 200]);
        assert!(lit_rgb([10, 100, 200], 1.)[0] > 165);
    }
    #[test]
    fn activity_requires_real_increase_and_settles() {
        let mut a = Activity::default();
        a.observe(Some(20), 0.);
        assert_eq!(a.phase(0.2), None);
        a.observe(Some(20), 1.);
        assert_eq!(a.phase(1.), None);
        a.observe(Some(21), 2.);
        assert!(a.phase(2.6).is_some());
        assert_eq!(a.phase(3.21), None);
        a.observe(Some(0), 4.);
        assert_eq!(a.phase(4.), None);
    }
    #[test]
    fn no_animation_means_no_light_even_with_activity() {
        for m in [4, 255] {
            for p in [0., 0.4, 0.8] {
                assert_eq!(light(m, p, 90., 2., 1, Some(0.4)), 0.);
            }
        }
        assert_eq!(response_light(None, 0.5), 0.);
    }
    #[test]
    fn geometry_is_closed_by_consumer_and_uniform() {
        let shape = vec![
            [0., 0.],
            [45., 0.],
            [90., 0.],
            [90., 45.],
            [90., 90.],
            [45., 90.],
            [0., 90.],
            [0., 45.],
            [0., 0.],
        ];
        let r = Rim::new(shape);
        assert!(r.fine.len() > r.beads.len() && r.beads.len() > r.facets.len());
        let n = r.beads.len();
        let d: Vec<_> = (0..n)
            .map(|i| {
                let a = r.beads[i];
                let b = r.beads[(i + 1) % n];
                (a[0] - b[0]).hypot(a[1] - b[1])
            })
            .collect();
        let min = d.iter().copied().fold(f32::INFINITY, f32::min);
        let max = d.iter().copied().fold(0., f32::max);
        assert!(min / max > 0.88, "{min} / {max}");
    }
}
