//! A window-size slider must not change its own ruler while resizing the window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub center_px: [f32; 2],
    pub unit_px: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct ZoomGrip {
    pub start: Pose,
    left_px: f32,
    width_px: f32,
    released: Option<f64>,
}

impl ZoomGrip {
    pub fn new(start: Pose, left_px: f32, width_px: f32) -> Self {
        Self {
            start,
            left_px,
            width_px: width_px.max(1.),
            released: None,
        }
    }

    pub fn fraction(self, pointer_px: f32) -> f32 {
        ((pointer_px - self.left_px) / self.width_px).clamp(0., 1.)
    }

    pub fn release(&mut self, now: f64) {
        self.released.get_or_insert(now);
    }

    pub fn settling(self) -> bool {
        self.released.is_some()
    }

    pub fn pose(self, now: f64, natural: Pose) -> Option<Pose> {
        let Some(t0) = self.released else {
            return Some(self.start);
        };
        let x = ((now - t0) / 0.20).clamp(0., 1.) as f32;
        if x >= 1. {
            return None;
        }
        let s = x * x * (3. - 2. * x);
        let mix = |a: f32, b: f32| a + (b - a) * s;
        Some(Pose {
            center_px: [
                mix(self.start.center_px[0], natural.center_px[0]),
                mix(self.start.center_px[1], natural.center_px[1]),
            ],
            unit_px: mix(self.start.unit_px, natural.unit_px),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const START: Pose = Pose {
        center_px: [-320., 200.],
        unit_px: 1.3,
    };
    const END: Pose = Pose {
        center_px: [-313., 190.],
        unit_px: 1.9,
    };

    #[test]
    fn held_ruler_survives_native_recenter_and_dpi_change() {
        let g = ZoomGrip::new(START, -480., 320.);
        for (origin, ppp) in [(-900., 2.), (-980., 2.), (-701., 1.5)] {
            let client_x = (-400. - origin) / ppp;
            assert_eq!(g.fraction(origin + client_x * ppp), 0.25);
            assert_eq!(g.pose(523., END), Some(START));
        }
        assert_eq!(g.fraction(-1000.), 0.);
        assert_eq!(g.fraction(0.), 1.);
    }

    #[test]
    fn release_is_continuous_finite_and_never_restarts() {
        let mut g = ZoomGrip::new(START, -480., 320.);
        assert!(!g.settling());
        g.release(5.);
        assert!(g.settling());
        assert_eq!(g.pose(5., END), Some(START));
        g.release(5.09);
        let mid = g.pose(5.10, END).unwrap();
        assert!((mid.unit_px - 1.6).abs() < 0.0001);
        assert!(mid.center_px[0] > START.center_px[0] && mid.center_px[0] < END.center_px[0]);
        assert!(g.pose(5.21, END).is_none());
    }
}
