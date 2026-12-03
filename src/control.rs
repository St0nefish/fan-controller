//! The control engine: sensor state (EWMA, staleness), per-group duty decisions
//! (per-input curves with hysteresis, max over inputs, clamps, rate limit,
//! max-temp override, sensor-loss policy). Pure: no I/O, time is passed in.

use std::collections::BTreeMap;

use anyhow::Result;

use crate::config::{Config, GroupConfig, LossAction, SensorConfig, Unit};
use crate::curve::{Curve, Ewma, Hysteresis};

#[derive(Debug, Clone)]
pub struct SensorState {
    pub unit: Unit,
    pub raw: Option<f64>,
    pub smoothed: Option<f64>,
    /// Monotonic seconds of the last valid reading.
    pub last_ok: Option<f64>,
    pub errors: u64,
    pub last_error: Option<String>,
    override_above: Option<f64>,
    ewma: Ewma,
}

impl SensorState {
    pub fn stale(&self, now: f64, stale_after: f64) -> bool {
        self.last_ok.is_none_or(|t| now - t > stale_after)
    }

    pub fn age(&self, now: f64) -> Option<f64> {
        self.last_ok.map(|t| now - t)
    }
}

/// Why a group has the duty it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupState {
    /// Inputs have not produced a valid reading yet: firmware auto.
    NotReady,
    Curve,
    /// A sensor is over its override threshold.
    Override,
    /// An input is stale; the configured sensor-loss action applies.
    SensorLoss,
    /// Every configured sensor is stale: firmware auto.
    AllSensorsLost,
    /// The backend failed to write: firmware auto.
    BackendError,
}

impl GroupState {
    pub fn label(&self) -> &'static str {
        match self {
            GroupState::NotReady => "not_ready",
            GroupState::Curve => "curve",
            GroupState::Override => "override",
            GroupState::SensorLoss => "sensor_loss",
            GroupState::AllSensorsLost => "all_sensors_lost",
            GroupState::BackendError => "backend_error",
        }
    }

    pub const ALL: [GroupState; 6] = [
        GroupState::NotReady,
        GroupState::Curve,
        GroupState::Override,
        GroupState::SensorLoss,
        GroupState::AllSensorsLost,
        GroupState::BackendError,
    ];

    /// States that hand the fans back because something failed.
    pub fn is_failure(&self) -> bool {
        matches!(
            self,
            GroupState::SensorLoss | GroupState::AllSensorsLost | GroupState::BackendError
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub state: GroupState,
    /// `None` means firmware automatic control.
    pub duty: Option<f64>,
    /// The sensor that set the duty (highest curve output or override trigger).
    pub driver: Option<String>,
}

struct Input {
    sensor: String,
    curve: Curve,
    hyst: Hysteresis,
}

struct GroupRuntime {
    cfg: GroupConfig,
    inputs: Vec<Input>,
    last: Option<f64>,
}

pub struct Engine {
    pub sensors: BTreeMap<String, SensorState>,
    groups: BTreeMap<String, GroupRuntime>,
    floor: f64,
    stale_after: f64,
    loss: LossAction,
    override_duty: Option<f64>,
    start: Option<f64>,
}

impl Engine {
    /// `cfg` must be validated. `floor` is the backend's duty floor.
    pub fn new(cfg: &Config, floor: f64) -> Result<Engine> {
        let sensors = cfg
            .sensors
            .iter()
            .map(|(n, s)| (n.clone(), sensor_state(s, cfg)))
            .collect();
        let mut groups = BTreeMap::new();
        for (gname, g) in &cfg.groups {
            let mut inputs = Vec::new();
            for inp in &g.inputs {
                let cname = inp.curve.as_ref().or(g.curve.as_ref()).ok_or_else(|| {
                    anyhow::anyhow!("group {gname}: input {} has no curve", inp.sensor)
                })?;
                let curve = cfg
                    .curves
                    .get(cname)
                    .ok_or_else(|| anyhow::anyhow!("unknown curve {cname}"))?;
                inputs.push(Input {
                    sensor: inp.sensor.clone(),
                    curve: Curve::from_config(curve),
                    hyst: Hysteresis::default(),
                });
            }
            groups.insert(
                gname.clone(),
                GroupRuntime {
                    cfg: g.clone(),
                    inputs,
                    last: None,
                },
            );
        }
        Ok(Engine {
            sensors,
            groups,
            floor,
            stale_after: cfg.safety.sensor_loss.stale_after,
            loss: cfg.safety.sensor_loss.parsed_action()?,
            override_duty: cfg.safety.max_temp_override.as_ref().map(|o| o.duty),
            start: None,
        })
    }

    /// Record one round of readings.
    pub fn ingest(&mut self, readings: &BTreeMap<String, Result<f64>>, now: f64) {
        self.start.get_or_insert(now);
        for (name, r) in readings {
            let Some(s) = self.sensors.get_mut(name) else {
                continue;
            };
            match r {
                Ok(v) => {
                    if s.stale(now, self.stale_after) {
                        s.ewma.reset();
                    }
                    s.raw = Some(*v);
                    s.smoothed = Some(s.ewma.update(*v));
                    s.last_ok = Some(now);
                    s.last_error = None;
                }
                Err(e) => {
                    s.errors += 1;
                    s.last_error = Some(format!("{e:#}"));
                }
            }
        }
    }

    pub fn is_stale(&self, sensor: &str, now: f64) -> bool {
        self.sensors
            .get(sensor)
            .is_none_or(|s| s.stale(now, self.stale_after))
    }

    /// The fresh sensor furthest over its override threshold, if any.
    pub fn override_trigger(&self, now: f64) -> Option<String> {
        self.override_duty?;
        self.sensors
            .iter()
            .filter(|(_, s)| !s.stale(now, self.stale_after))
            .filter_map(|(n, s)| Some((n, s.raw? - s.override_above?)))
            .filter(|(_, over)| *over > 0.0)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(n, _)| n.clone())
    }

    fn all_lost(&self, now: f64) -> bool {
        !self.sensors.is_empty()
            && self
                .sensors
                .values()
                .all(|s| s.stale(now, self.stale_after))
    }

    /// Forget a group's last duty (it was handed back to firmware auto), so a
    /// later takeover ramps down from `initialDuty` again.
    pub fn release_group(&mut self, group: &str) {
        if let Some(g) = self.groups.get_mut(group) {
            g.last = None;
            for i in &mut g.inputs {
                i.hyst.reset();
            }
        }
    }

    pub fn decide(&mut self, now: f64) -> BTreeMap<String, Decision> {
        let trigger = self.override_trigger(now);
        let all_lost = self.all_lost(now);
        let in_grace = self.start.is_some_and(|s| now - s <= self.stale_after);
        let names: Vec<String> = self.groups.keys().cloned().collect();
        let mut out = BTreeMap::new();
        for name in names {
            let d = self.decide_group(&name, now, trigger.clone(), all_lost, in_grace);
            if d.duty.is_none() {
                self.release_group(&name);
            }
            out.insert(name, d);
        }
        out
    }

    fn decide_group(
        &mut self,
        name: &str,
        now: f64,
        trigger: Option<String>,
        all_lost: bool,
        in_grace: bool,
    ) -> Decision {
        let auto = |state| Decision {
            state,
            duty: None,
            driver: None,
        };
        if all_lost && trigger.is_none() {
            let never = self.sensors.values().all(|s| s.last_ok.is_none());
            return auto(if never && in_grace {
                GroupState::NotReady
            } else {
                GroupState::AllSensorsLost
            });
        }

        let stale_after = self.stale_after;
        let sensors = &self.sensors;
        let g = self.groups.get_mut(name).expect("group exists");

        let mut missing_never_read = false;
        let mut missing = false;
        let mut curve_target: Option<(f64, String)> = None;
        for inp in &mut g.inputs {
            let s = &sensors[&inp.sensor];
            if s.stale(now, stale_after) {
                missing = true;
                missing_never_read |= s.last_ok.is_none();
                continue;
            }
            let x = inp
                .hyst
                .update(s.smoothed.unwrap_or_default(), inp.curve.hysteresis);
            let y = inp.curve.eval(x);
            if curve_target.as_ref().is_none_or(|(best, _)| y > *best) {
                curve_target = Some((y, inp.sensor.clone()));
            }
        }

        let lo = g.cfg.min_duty.max(self.floor);
        let (state, target, driver, cap) = if let Some(t) = trigger {
            let od = self.override_duty.unwrap_or(100.0);
            let ct = curve_target.as_ref().map_or(0.0, |c| c.0);
            (GroupState::Override, od.max(ct), Some(t), 100.0)
        } else if missing {
            if missing_never_read && in_grace {
                return auto(GroupState::NotReady);
            }
            match self.loss {
                LossAction::Auto => return auto(GroupState::SensorLoss),
                LossAction::Duty(n) => {
                    let (ct, drv) = curve_target.map_or((0.0, None), |(y, s)| (y, Some(s)));
                    (GroupState::SensorLoss, n.max(ct), drv, 100.0)
                }
            }
        } else {
            match curve_target {
                Some((y, s)) => (GroupState::Curve, y, Some(s), g.cfg.max_duty),
                // a group with no inputs is rejected by validation
                None => return auto(GroupState::NotReady),
            }
        };

        let mut t = target.clamp(lo, cap.max(lo));
        let prev = g
            .last
            .unwrap_or_else(|| g.cfg.initial_duty.unwrap_or(g.cfg.max_duty));
        if t < prev {
            t = t.max(prev - g.cfg.max_step_per_poll);
        } else if t > prev && !matches!(state, GroupState::Override | GroupState::SensorLoss) {
            // Override and the sensor-loss duty are safety floors: they apply at
            // once, never ramped up.
            if let Some(up) = g.cfg.max_step_up_per_poll {
                t = t.min(prev + up);
            }
        }
        let t = t.clamp(lo, 100.0);
        g.last = Some(t);
        Decision {
            state,
            duty: Some(t),
            driver,
        }
    }
}

fn sensor_state(s: &SensorConfig, cfg: &Config) -> SensorState {
    SensorState {
        unit: s.unit(),
        raw: None,
        smoothed: None,
        last_ok: None,
        errors: 0,
        last_error: None,
        override_above: s.override_threshold(&cfg.safety),
        ewma: Ewma::new(s.alpha.unwrap_or(cfg.smoothing.alpha)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    const BASE: &str = r#"
mode = "dry-run"
smoothing = { alpha = 1.0 }
[safety]
maxTempOverride = { temp = 90, duty = 100 }
sensorLoss = { staleAfter = 15, action = "auto" }
[sensors.cpu]
type = "file"
path = "/x"
[sensors.gpu_w]
type = "file"
path = "/y"
unit = "watts"
[sensors.nvme]
type = "file"
path = "/z"
overrideAbove = 75
[curves.cpu]
points = [{ at = 40, duty = 30 }, { at = 80, duty = 100 }]
hysteresis = 3
[curves.watts]
unit = "watts"
points = [{ at = 100, duty = 30 }, { at = 300, duty = 90 }]
[fans.f]
[groups.case]
fans = ["f"]
curve = "cpu"
inputs = [{ sensor = "cpu" }, { sensor = "gpu_w", curve = "watts" }]
minDuty = 30
maxDuty = 100
maxStepPerPoll = 10
initialDuty = 30
"#;

    fn engine(text: &str) -> Engine {
        let c = Config::parse(text).unwrap();
        Engine::new(&c, 0.0).unwrap()
    }

    fn feed(e: &mut Engine, now: f64, vals: &[(&str, f64)]) -> Decision {
        let r: BTreeMap<String, Result<f64>> =
            vals.iter().map(|(k, v)| (k.to_string(), Ok(*v))).collect();
        e.ingest(&r, now);
        e.decide(now).remove("case").unwrap()
    }

    fn duty(d: &Decision) -> f64 {
        d.duty.expect("expected a duty")
    }

    #[test]
    fn max_over_inputs_with_per_input_curves() {
        let mut e = engine(BASE);
        // cpu 50C -> 47.5%, gpu 250W -> 75%: gpu power wins
        let d = feed(
            &mut e,
            0.0,
            &[("cpu", 50.0), ("gpu_w", 250.0), ("nvme", 40.0)],
        );
        assert_eq!(d.state, GroupState::Curve);
        assert_eq!(d.driver.as_deref(), Some("gpu_w"));
        assert_eq!(duty(&d), 75.0);
    }

    #[test]
    fn rate_limits_downward_and_optionally_upward() {
        let mut e = engine(&BASE.replace("initialDuty = 30", "initialDuty = 100"));
        // target 30%, ramps down 10/poll from 100
        let mut seen = Vec::new();
        for i in 0..9 {
            seen.push(duty(&feed(
                &mut e,
                i as f64,
                &[("cpu", 30.0), ("gpu_w", 0.0), ("nvme", 30.0)],
            )));
        }
        assert_eq!(
            seen,
            vec![90.0, 80.0, 70.0, 60.0, 50.0, 40.0, 30.0, 30.0, 30.0]
        );
        // up is unlimited by default
        assert_eq!(
            duty(&feed(
                &mut e,
                10.0,
                &[("cpu", 80.0), ("gpu_w", 0.0), ("nvme", 30.0)]
            )),
            100.0
        );

        let mut e = engine(&BASE.replace(
            "maxStepPerPoll = 10",
            "maxStepPerPoll = 10\nmaxStepUpPerPoll = 5",
        ));
        assert_eq!(
            duty(&feed(
                &mut e,
                0.0,
                &[("cpu", 80.0), ("gpu_w", 0.0), ("nvme", 30.0)]
            )),
            35.0
        );
        assert_eq!(
            duty(&feed(
                &mut e,
                1.0,
                &[("cpu", 80.0), ("gpu_w", 0.0), ("nvme", 30.0)]
            )),
            40.0
        );
    }

    #[test]
    fn override_bypasses_up_limit_and_uses_raw_values() {
        let text = BASE
            .replace(
                "maxStepPerPoll = 10",
                "maxStepPerPoll = 10\nmaxStepUpPerPoll = 5",
            )
            .replace("alpha = 1.0", "alpha = 0.1");
        let mut e = engine(&text);
        feed(
            &mut e,
            0.0,
            &[("cpu", 40.0), ("gpu_w", 0.0), ("nvme", 30.0)],
        );
        // smoothed cpu = 45.5 (curve ~39.6%), but raw 95 > 90 -> override 100 at once
        let d = feed(
            &mut e,
            1.0,
            &[("cpu", 95.0), ("gpu_w", 0.0), ("nvme", 30.0)],
        );
        assert_eq!(d.state, GroupState::Override);
        assert_eq!(d.driver.as_deref(), Some("cpu"));
        assert_eq!(duty(&d), 100.0);
        // per-sensor threshold: nvme 76 > 75
        let d = feed(
            &mut e,
            2.0,
            &[("cpu", 40.0), ("gpu_w", 0.0), ("nvme", 76.0)],
        );
        assert_eq!((d.state, duty(&d)), (GroupState::Override, 100.0));
        // override ends: rate-limited back down
        let d = feed(
            &mut e,
            3.0,
            &[("cpu", 40.0), ("gpu_w", 0.0), ("nvme", 40.0)],
        );
        assert_eq!((d.state, duty(&d)), (GroupState::Curve, 90.0));
    }

    #[test]
    fn watts_sensors_have_no_default_override() {
        let mut e = engine(BASE);
        let d = feed(
            &mut e,
            0.0,
            &[("cpu", 40.0), ("gpu_w", 9999.0), ("nvme", 30.0)],
        );
        assert_eq!(d.state, GroupState::Curve);
        assert_eq!(duty(&d), 90.0);
    }

    #[test]
    fn hysteresis_holds_duty_until_input_falls_far_enough() {
        let mut e = engine(&BASE.replace("maxStepPerPoll = 10", "maxStepPerPoll = 100"));
        let z = [("gpu_w", 0.0), ("nvme", 30.0)];
        let at = |e: &mut Engine, t: f64, c: f64| {
            let mut v = vec![("cpu", c)];
            v.extend(z);
            duty(&feed(e, t, &v))
        };
        assert_eq!(at(&mut e, 0.0, 60.0), 65.0);
        assert_eq!(at(&mut e, 1.0, 58.0), 65.0, "within 3C band");
        assert_eq!(at(&mut e, 2.0, 57.1), 65.0);
        assert_eq!(at(&mut e, 3.0, 57.0), 59.75, "fell 3C: follows");
        assert_eq!(at(&mut e, 4.0, 62.0), 68.5, "rises immediately");
    }

    #[test]
    fn ewma_smooths_curve_input() {
        let mut e = engine(&BASE.replace("alpha = 1.0", "alpha = 0.5"));
        feed(
            &mut e,
            0.0,
            &[("cpu", 40.0), ("gpu_w", 0.0), ("nvme", 30.0)],
        );
        feed(
            &mut e,
            1.0,
            &[("cpu", 80.0), ("gpu_w", 0.0), ("nvme", 30.0)],
        );
        assert_eq!(e.sensors["cpu"].smoothed, Some(60.0));
        assert_eq!(e.sensors["cpu"].raw, Some(80.0));
    }

    #[test]
    fn not_ready_until_inputs_read_then_loss_action() {
        let mut e = engine(BASE);
        // gpu_w never reads
        let d = feed(&mut e, 0.0, &[("cpu", 50.0), ("nvme", 30.0)]);
        assert_eq!((d.state, d.duty), (GroupState::NotReady, None));
        let d = feed(&mut e, 16.0, &[("cpu", 50.0), ("nvme", 30.0)]);
        assert_eq!(
            (d.state, d.duty),
            (GroupState::SensorLoss, None),
            "grace over: auto"
        );
    }

    #[test]
    fn stale_input_triggers_auto_or_fixed_duty() {
        let mut e = engine(BASE);
        feed(
            &mut e,
            0.0,
            &[("cpu", 50.0), ("gpu_w", 100.0), ("nvme", 30.0)],
        );
        let d = feed(&mut e, 10.0, &[("cpu", 50.0), ("nvme", 30.0)]);
        assert_eq!(d.state, GroupState::Curve, "not yet stale");
        let d = feed(&mut e, 16.0, &[("cpu", 50.0), ("nvme", 30.0)]);
        assert_eq!((d.state, d.duty), (GroupState::SensorLoss, None));

        let mut e = engine(&BASE.replace("action = \"auto\"", "action = \"duty:70\""));
        feed(
            &mut e,
            0.0,
            &[("cpu", 50.0), ("gpu_w", 100.0), ("nvme", 30.0)],
        );
        let d = feed(&mut e, 16.0, &[("cpu", 85.0), ("nvme", 30.0)]);
        assert_eq!(d.state, GroupState::SensorLoss);
        assert_eq!(duty(&d), 100.0, "max(loss duty, healthy inputs' curve)");
        let d = feed(&mut e, 17.0, &[("cpu", 40.0), ("nvme", 30.0)]);
        assert_eq!(duty(&d), 90.0, "rate-limited down toward 70");
        // recovery: back on the curve, EWMA reseeded
        let d = feed(
            &mut e,
            18.0,
            &[("cpu", 40.0), ("gpu_w", 100.0), ("nvme", 30.0)],
        );
        assert_eq!(d.state, GroupState::Curve);
    }

    #[test]
    fn sensor_loss_duty_is_not_rate_limited_up() {
        let text = BASE
            .replace(
                "maxStepPerPoll = 10",
                "maxStepPerPoll = 10\nmaxStepUpPerPoll = 5",
            )
            .replace("action = \"auto\"", "action = \"duty:70\"");
        let mut e = engine(&text);
        let d = feed(
            &mut e,
            0.0,
            &[("cpu", 40.0), ("gpu_w", 0.0), ("nvme", 30.0)],
        );
        assert_eq!(duty(&d), 30.0);
        let d = feed(&mut e, 16.0, &[("cpu", 40.0), ("nvme", 30.0)]);
        assert_eq!(d.state, GroupState::SensorLoss);
        assert_eq!(duty(&d), 70.0, "loss duty applies at once");
    }

    #[test]
    fn all_sensors_lost_goes_auto() {
        let mut e = engine(BASE);
        feed(
            &mut e,
            0.0,
            &[("cpu", 50.0), ("gpu_w", 100.0), ("nvme", 30.0)],
        );
        let mut errs = BTreeMap::new();
        for s in ["cpu", "gpu_w", "nvme"] {
            errs.insert(s.to_string(), Err(anyhow!("gone")));
        }
        e.ingest(&errs, 20.0);
        let d = e.decide(20.0).remove("case").unwrap();
        assert_eq!((d.state, d.duty), (GroupState::AllSensorsLost, None));
        assert_eq!(e.sensors["cpu"].errors, 1);
    }

    #[test]
    fn startup_with_nothing_read_is_not_ready() {
        let mut e = engine(BASE);
        let d = feed(&mut e, 0.0, &[]);
        assert_eq!((d.state, d.duty), (GroupState::NotReady, None));
    }

    #[test]
    fn clamps_to_min_max_and_floor() {
        let mut e = engine(&BASE.replace("maxDuty = 100", "maxDuty = 80"));
        let d = feed(
            &mut e,
            0.0,
            &[("cpu", 20.0), ("gpu_w", 0.0), ("nvme", 30.0)],
        );
        assert_eq!(duty(&d), 30.0);
        for t in 1..10 {
            feed(
                &mut e,
                t as f64,
                &[("cpu", 85.0), ("gpu_w", 0.0), ("nvme", 30.0)],
            );
        }
        assert_eq!(
            duty(&feed(
                &mut e,
                11.0,
                &[("cpu", 85.0), ("gpu_w", 0.0), ("nvme", 30.0)]
            )),
            80.0
        );
        let c = Config::parse(BASE).unwrap();
        let mut e = Engine::new(&c, 40.0).unwrap();
        let d = feed(
            &mut e,
            0.0,
            &[("cpu", 20.0), ("gpu_w", 0.0), ("nvme", 30.0)],
        );
        assert_eq!(duty(&d), 40.0, "backend floor beats minDuty");
    }

    #[test]
    fn release_resets_ramp_start() {
        let mut e = engine(&BASE.replace("initialDuty = 30", "initialDuty = 100"));
        assert_eq!(
            duty(&feed(
                &mut e,
                0.0,
                &[("cpu", 30.0), ("gpu_w", 0.0), ("nvme", 30.0)]
            )),
            90.0
        );
        e.release_group("case");
        assert_eq!(
            duty(&feed(
                &mut e,
                1.0,
                &[("cpu", 30.0), ("gpu_w", 0.0), ("nvme", 30.0)]
            )),
            90.0
        );
    }
}
