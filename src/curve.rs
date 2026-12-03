//! Pure control primitives: piecewise-linear curves, EWMA smoothing and
//! downward-only hysteresis.

use crate::config::CurveConfig;

/// Piecewise-linear map from an input (degrees C or watts) to duty percent.
/// Below the first point the first duty applies; above the last, the last.
#[derive(Debug, Clone)]
pub struct Curve {
    points: Vec<(f64, f64)>,
    pub hysteresis: f64,
}

impl Curve {
    /// Points must be strictly increasing in input (checked by config validation).
    pub fn new(points: Vec<(f64, f64)>, hysteresis: f64) -> Curve {
        assert!(!points.is_empty(), "curve needs at least one point");
        Curve { points, hysteresis }
    }

    pub fn from_config(c: &CurveConfig) -> Curve {
        Curve::new(
            c.points.iter().map(|p| (p.at, p.duty)).collect(),
            c.hysteresis,
        )
    }

    pub fn eval(&self, x: f64) -> f64 {
        let pts = &self.points;
        if x <= pts[0].0 {
            return pts[0].1;
        }
        for w in pts.windows(2) {
            let ((x0, y0), (x1, y1)) = (w[0], w[1]);
            if x <= x1 {
                return y0 + (y1 - y0) * (x - x0) / (x1 - x0);
            }
        }
        pts[pts.len() - 1].1
    }
}

/// Exponentially weighted moving average. The first sample seeds it.
#[derive(Debug, Clone)]
pub struct Ewma {
    alpha: f64,
    value: Option<f64>,
}

impl Ewma {
    pub fn new(alpha: f64) -> Ewma {
        Ewma { alpha, value: None }
    }

    pub fn update(&mut self, x: f64) -> f64 {
        let v = match self.value {
            None => x,
            Some(prev) => self.alpha * x + (1.0 - self.alpha) * prev,
        };
        self.value = Some(v);
        v
    }

    pub fn value(&self) -> Option<f64> {
        self.value
    }

    /// Forget history, e.g. after the sensor went stale.
    pub fn reset(&mut self) {
        self.value = None;
    }
}

/// Holds the input value that last raised the output. A rise takes effect
/// immediately; a fall only once the input is `hysteresis` below the held value.
#[derive(Debug, Clone, Default)]
pub struct Hysteresis {
    held: Option<f64>,
}

impl Hysteresis {
    pub fn update(&mut self, x: f64, hysteresis: f64) -> f64 {
        let next = match self.held {
            Some(h) if x < h && x > h - hysteresis => h,
            _ => x,
        };
        self.held = Some(next);
        next
    }

    pub fn reset(&mut self) {
        self.held = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    #[test]
    fn curve_interpolates_and_clamps() {
        let c = Curve::new(vec![(40.0, 20.0), (60.0, 40.0), (80.0, 100.0)], 0.0);
        approx(c.eval(0.0), 20.0);
        approx(c.eval(40.0), 20.0);
        approx(c.eval(50.0), 30.0);
        approx(c.eval(60.0), 40.0);
        approx(c.eval(70.0), 70.0);
        approx(c.eval(80.0), 100.0);
        approx(c.eval(120.0), 100.0);
    }

    #[test]
    fn single_point_curve_is_constant() {
        let c = Curve::new(vec![(50.0, 45.0)], 0.0);
        approx(c.eval(10.0), 45.0);
        approx(c.eval(90.0), 45.0);
    }

    #[test]
    fn ewma_seeds_then_smooths() {
        let mut e = Ewma::new(0.5);
        approx(e.update(40.0), 40.0);
        approx(e.update(60.0), 50.0);
        approx(e.update(60.0), 55.0);
        e.reset();
        assert!(e.value().is_none());
        approx(e.update(30.0), 30.0);
    }

    #[test]
    fn ewma_alpha_one_is_passthrough() {
        let mut e = Ewma::new(1.0);
        e.update(40.0);
        approx(e.update(70.0), 70.0);
    }

    #[test]
    fn hysteresis_rises_immediately_falls_after_band() {
        let mut h = Hysteresis::default();
        approx(h.update(60.0, 3.0), 60.0);
        approx(h.update(65.0, 3.0), 65.0); // up: immediate
        approx(h.update(63.0, 3.0), 65.0); // within band: hold
        approx(h.update(62.1, 3.0), 65.0);
        approx(h.update(62.0, 3.0), 62.0); // fell the full band: follow
        approx(h.update(61.0, 3.0), 62.0);
        approx(h.update(70.0, 3.0), 70.0);
    }

    #[test]
    fn zero_hysteresis_follows_input() {
        let mut h = Hysteresis::default();
        h.update(60.0, 0.0);
        approx(h.update(59.0, 0.0), 59.0);
    }
}
