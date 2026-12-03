//! `identify`: owner-attended channel identification. Holds every controlled
//! fan at a low duty, ramps ONE fan to 100% for a bounded time while printing
//! every fan's RPM, then hands everything back to firmware auto control.
//!
//! This is the only code path that writes fans outside `mode = "control"`, and
//! it exists because pwm-channel to physical-fan mapping cannot be read from
//! sysfs. Each invocation is self-contained: it always ends in `release_all`
//! (also on SIGINT/SIGTERM, an abort temperature, or an error).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};

use crate::backend::{ControlToken, FanReader, TachReader, WritableBackend};
use crate::config::{Config, Unit};
use crate::runner::CommandRunner;
use crate::sensors::SensorReader;
use crate::sysfs::Sysfs;

pub struct Options {
    /// Fan (a name from `[fans.*]`) to ramp to 100%.
    pub fan: String,
    /// Duty (percent) every controlled fan is held at before and after the ramp.
    pub low: f64,
    pub settle: Duration,
    pub hold: Duration,
    /// Restore firmware control if any temperature sensor reaches this.
    pub max_temp: f64,
}

/// Per fan: RPM at the end of the settle period and the peak during the ramp.
pub struct Outcome {
    pub rows: Vec<(String, f64, f64)>,
    pub aborted: Option<String>,
}

fn rpm(tach: &mut TachReader, fan: &str) -> f64 {
    tach.read_rpm(fan)
        .ok()
        .and_then(|v| v.iter().map(|(_, r)| *r).reduce(f64::max))
        .unwrap_or(f64::NAN)
}

pub fn run(
    cfg: &Config,
    sysfs: Sysfs,
    runner: Arc<dyn CommandRunner>,
    opts: &Options,
    stop: Arc<AtomicBool>,
) -> Result<Outcome> {
    let fans: Vec<String> = cfg.controlled_fans().into_iter().collect();
    if !fans.contains(&opts.fan) {
        bail!(
            "fan {:?} is not in any group (controlled: {fans:?})",
            opts.fan
        );
    }
    let token = ControlToken::for_identify();
    let mut w = WritableBackend::open(cfg, token, sysfs.clone(), runner.clone())?;
    let mut tach = TachReader::new(cfg, sysfs.clone(), runner.clone());
    let mut sensors = SensorReader::new(cfg, sysfs, runner);
    let temp_sensors: std::collections::BTreeMap<_, _> = cfg
        .sensors
        .iter()
        .filter(|(_, s)| s.unit() == Unit::Celsius)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let result = (|| -> Result<Outcome> {
        let mut out = Outcome {
            rows: fans.iter().map(|f| (f.clone(), f64::NAN, 0.0)).collect(),
            aborted: None,
        };
        let mut check = |w: &mut WritableBackend,
                         tach: &mut TachReader,
                         out: &mut Outcome,
                         ramp: bool|
         -> Result<bool> {
            if stop.load(Ordering::Relaxed) {
                out.aborted = Some("signal received".into());
                return Ok(false);
            }
            for (name, v) in sensors.read_all(&temp_sensors) {
                if let Ok(t) = v {
                    if t >= opts.max_temp {
                        out.aborted =
                            Some(format!("{name} reached {t:.1} C (limit {})", opts.max_temp));
                        return Ok(false);
                    }
                }
            }
            w.verify()?;
            tach.begin_poll();
            for row in out.rows.iter_mut() {
                let r = rpm(tach, &row.0);
                if ramp {
                    if r.is_finite() && r > row.2 {
                        row.2 = r;
                    }
                } else {
                    row.1 = r;
                }
            }
            Ok(true)
        };
        // Never touch a fan while already over the limit.
        if !check(&mut w, &mut tach, &mut out, false)? {
            return Ok(out);
        }
        for f in &fans {
            w.set_duty(f, opts.low)?;
        }
        let end = Instant::now() + opts.settle;
        while Instant::now() < end {
            if !check(&mut w, &mut tach, &mut out, false)? {
                return Ok(out);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if !check(&mut w, &mut tach, &mut out, false)? {
            return Ok(out);
        }
        w.set_duty(&opts.fan, 100.0)?;
        let end = Instant::now() + opts.hold;
        while Instant::now() < end {
            std::thread::sleep(Duration::from_secs(1));
            if !check(&mut w, &mut tach, &mut out, true)? {
                return Ok(out);
            }
        }
        Ok(out)
    })();
    // Always hand back, whatever happened above.
    let released = w.release_all();
    let out = result?;
    released.map_err(|e| anyhow!("restoring firmware control failed: {e:#}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::MockRunner;
    use crate::sysfs::fake::FakeSysfs;
    use std::fs;

    fn cfg(state: &str, temp_path: &str) -> Config {
        Config::parse(&format!(
            "mode = \"monitor\"\nstateDir = \"{state}\"\n[backend]\ntype = \"hwmon-pwm\"\n[backend.hwmonPwm]\nfloor = 0\n\
             [sensors.t]\ntype = \"file\"\npath = \"{temp_path}\"\nunit = \"celsius\"\nscale = 0.001\n\
             [curves.c]\npoints = [{{ at = 40, duty = 30 }}]\n\
             [fans.a]\nchip = \"nct6798\"\npwm = 1\ntach = 1\nautoEnable = 5\n\
             [fans.b]\nchip = \"nct6798\"\npwm = 2\ntach = 2\nautoEnable = 5\n\
             [groups.g]\nfans = [\"a\", \"b\"]\ncurve = \"c\"\ninputs = [{{ sensor = \"t\" }}]\nminDuty = 30\n"
        ))
        .unwrap()
    }

    fn opts(fan: &str) -> Options {
        Options {
            fan: fan.into(),
            low: 30.0,
            settle: Duration::from_millis(0),
            hold: Duration::from_millis(1),
            max_temp: 90.0,
        }
    }

    fn setup(temp: &str) -> (FakeSysfs, std::path::PathBuf, Config) {
        let f = FakeSysfs::new();
        let dir = f.hwmon(
            "hwmon4",
            "platform/nct6775.656",
            "nct6798",
            &[
                ("pwm1", "127"),
                ("pwm1_enable", "5"),
                ("fan1_input", "750"),
                ("pwm2", "127"),
                ("pwm2_enable", "5"),
                ("fan2_input", "900"),
            ],
        );
        let tp = f.root().join("temp");
        fs::write(&tp, temp).unwrap();
        let state = f.root().join("state");
        let c = cfg(state.to_str().unwrap(), tp.to_str().unwrap());
        (f, dir, c)
    }

    fn rd(p: std::path::PathBuf) -> String {
        fs::read_to_string(p).unwrap().trim().to_string()
    }

    #[test]
    fn ramps_one_fan_and_always_restores_bios_mode() {
        let (f, dir, c) = setup("50000");
        let stop = Arc::new(AtomicBool::new(false));
        let o = run(&c, f.sysfs(), Arc::new(MockRunner::new()), &opts("a"), stop).unwrap();
        assert!(o.aborted.is_none());
        assert_eq!(rd(dir.join("pwm1")), "255", "ramped fan reached 100%");
        assert_eq!(rd(dir.join("pwm2")), "77", "other fan held at 30%");
        assert_eq!(rd(dir.join("pwm1_enable")), "5");
        assert_eq!(rd(dir.join("pwm2_enable")), "5");
    }

    #[test]
    fn hot_sensor_aborts_before_any_ramp_and_restores() {
        let (f, dir, c) = setup("95000");
        let stop = Arc::new(AtomicBool::new(false));
        let o = run(&c, f.sysfs(), Arc::new(MockRunner::new()), &opts("a"), stop).unwrap();
        assert!(o.aborted.unwrap().contains("95"));
        assert_ne!(rd(dir.join("pwm1")), "255");
        assert_eq!(rd(dir.join("pwm1_enable")), "5");
        assert_eq!(rd(dir.join("pwm2_enable")), "5");
    }

    #[test]
    fn unknown_fan_is_refused_without_writing() {
        let (f, dir, c) = setup("50000");
        let stop = Arc::new(AtomicBool::new(false));
        assert!(run(
            &c,
            f.sysfs(),
            Arc::new(MockRunner::new()),
            &opts("zzz"),
            stop
        )
        .is_err());
        assert_eq!(rd(dir.join("pwm1_enable")), "5");
        assert_eq!(rd(dir.join("pwm1")), "127");
    }
}
