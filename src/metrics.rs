//! Prometheus textfile output, written by atomic rename so a scraper never
//! reads a partial file.

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::Path;

use anyhow::{Context, Result};

use crate::config::Mode;
use crate::control::GroupState;

#[derive(Debug, Clone, Default)]
pub struct SensorMetric {
    pub name: String,
    pub unit: String,
    pub raw: Option<f64>,
    pub smoothed: Option<f64>,
    pub stale: bool,
    pub age: Option<f64>,
    pub errors: u64,
}

#[derive(Debug, Clone, Default)]
pub struct FanMetric {
    pub fan: String,
    pub group: Option<String>,
    pub rpms: Vec<(String, f64)>,
    /// Duty computed for the fan this poll (dry-run and control).
    pub duty: Option<f64>,
    /// Whether `duty` was written (control mode, success).
    pub applied: bool,
}

#[derive(Debug, Clone)]
pub struct GroupMetric {
    pub group: String,
    pub state: GroupState,
    pub duty: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub mode: Mode,
    pub backend: String,
    pub last_poll_unix: f64,
    pub sensors: Vec<SensorMetric>,
    pub fans: Vec<FanMetric>,
    pub groups: Vec<GroupMetric>,
    pub override_active: bool,
    pub failsafe_activations: u64,
    pub backend_errors: u64,
    /// Writes are paused after persistent failures (fans on firmware auto).
    pub backend_suspended: bool,
    pub backend_recoveries: u64,
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn b(x: bool) -> u8 {
    u8::from(x)
}

impl Snapshot {
    pub fn render(&self) -> String {
        let mut o = String::new();
        let head = |o: &mut String, name: &str, kind: &str, help: &str| {
            let _ = writeln!(o, "# HELP fan_controller_{name} {help}");
            let _ = writeln!(o, "# TYPE fan_controller_{name} {kind}");
        };

        head(
            &mut o,
            "mode",
            "gauge",
            "Controller mode (1 for the active one).",
        );
        for m in [Mode::Monitor, Mode::DryRun, Mode::Control] {
            let _ = writeln!(
                o,
                "fan_controller_mode{{mode=\"{m}\",backend=\"{}\"}} {}",
                esc(&self.backend),
                b(m == self.mode)
            );
        }
        head(
            &mut o,
            "last_poll_timestamp_seconds",
            "gauge",
            "Unix time of the last poll.",
        );
        let _ = writeln!(
            o,
            "fan_controller_last_poll_timestamp_seconds {:.3}",
            self.last_poll_unix
        );

        head(
            &mut o,
            "sensor_value",
            "gauge",
            "Raw sensor reading (celsius or watts).",
        );
        for s in &self.sensors {
            if let Some(v) = s.raw {
                let _ = writeln!(
                    o,
                    "fan_controller_sensor_value{{sensor=\"{}\",unit=\"{}\"}} {v}",
                    esc(&s.name),
                    s.unit
                );
            }
        }
        head(
            &mut o,
            "sensor_smoothed_value",
            "gauge",
            "EWMA-smoothed sensor value.",
        );
        for s in &self.sensors {
            if let Some(v) = s.smoothed {
                let _ = writeln!(
                    o,
                    "fan_controller_sensor_smoothed_value{{sensor=\"{}\",unit=\"{}\"}} {v}",
                    esc(&s.name),
                    s.unit
                );
            }
        }
        head(
            &mut o,
            "sensor_stale",
            "gauge",
            "1 if the sensor has no reading within staleAfter.",
        );
        for s in &self.sensors {
            let _ = writeln!(
                o,
                "fan_controller_sensor_stale{{sensor=\"{}\"}} {}",
                esc(&s.name),
                b(s.stale)
            );
        }
        head(
            &mut o,
            "sensor_age_seconds",
            "gauge",
            "Seconds since the last valid reading.",
        );
        for s in &self.sensors {
            if let Some(a) = s.age {
                let _ = writeln!(
                    o,
                    "fan_controller_sensor_age_seconds{{sensor=\"{}\"}} {a:.3}",
                    esc(&s.name)
                );
            }
        }
        head(
            &mut o,
            "sensor_errors_total",
            "counter",
            "Failed sensor reads.",
        );
        for s in &self.sensors {
            let _ = writeln!(
                o,
                "fan_controller_sensor_errors_total{{sensor=\"{}\"}} {}",
                esc(&s.name),
                s.errors
            );
        }

        head(&mut o, "fan_rpm", "gauge", "Fan speed.");
        for f in &self.fans {
            for (tach, rpm) in &f.rpms {
                let _ = writeln!(
                    o,
                    "fan_controller_fan_rpm{{fan=\"{}\",tach=\"{}\"}} {rpm}",
                    esc(&f.fan),
                    esc(tach)
                );
            }
        }
        head(
            &mut o,
            "fan_duty_percent",
            "gauge",
            "Duty computed for the fan; applied=\"true\" if written.",
        );
        for f in &self.fans {
            if let Some(d) = f.duty {
                let _ = writeln!(
                    o,
                    "fan_controller_fan_duty_percent{{fan=\"{}\",group=\"{}\",applied=\"{}\"}} {d}",
                    esc(&f.fan),
                    esc(f.group.as_deref().unwrap_or("")),
                    f.applied
                );
            }
        }
        head(
            &mut o,
            "group_state",
            "gauge",
            "Why the group has its duty (1 for the active state).",
        );
        for g in &self.groups {
            for st in GroupState::ALL {
                let _ = writeln!(
                    o,
                    "fan_controller_group_state{{group=\"{}\",state=\"{}\"}} {}",
                    esc(&g.group),
                    st.label(),
                    b(st == g.state)
                );
            }
        }
        head(
            &mut o,
            "group_firmware_auto",
            "gauge",
            "1 if the group is on firmware automatic control.",
        );
        for g in &self.groups {
            let _ = writeln!(
                o,
                "fan_controller_group_firmware_auto{{group=\"{}\"}} {}",
                esc(&g.group),
                b(g.duty.is_none())
            );
        }

        head(
            &mut o,
            "override_active",
            "gauge",
            "1 if the max-temp override is in force.",
        );
        let _ = writeln!(
            o,
            "fan_controller_override_active {}",
            b(self.override_active)
        );
        head(
            &mut o,
            "failsafe_activations_total",
            "counter",
            "Groups handed back to firmware or loss duty because of a failure.",
        );
        let _ = writeln!(
            o,
            "fan_controller_failsafe_activations_total {}",
            self.failsafe_activations
        );
        head(
            &mut o,
            "backend_errors_total",
            "counter",
            "Failed backend writes.",
        );
        let _ = writeln!(
            o,
            "fan_controller_backend_errors_total {}",
            self.backend_errors
        );
        head(
            &mut o,
            "backend_suspended",
            "gauge",
            "1 while fan writes are paused after persistent failures (fans on firmware auto).",
        );
        let _ = writeln!(
            o,
            "fan_controller_backend_suspended {}",
            b(self.backend_suspended)
        );
        head(
            &mut o,
            "backend_recoveries_total",
            "counter",
            "Firmware overrides detected and undone (IPMI failsafe latch).",
        );
        let _ = writeln!(
            o,
            "fan_controller_backend_recoveries_total {}",
            self.backend_recoveries
        );
        o
    }
}

/// Write `content` to `dir/name` via a temp file in the same directory + rename.
pub fn write_atomic(dir: &Path, name: &str, content: &str) -> Result<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    {
        let mut f =
            fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, dir.join(name)).with_context(|| format!("renaming into {}", dir.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_and_writes_atomically() {
        let s = Snapshot {
            mode: Mode::DryRun,
            backend: "none".into(),
            last_poll_unix: 1.5,
            sensors: vec![SensorMetric {
                name: "cpu".into(),
                unit: "celsius".into(),
                raw: Some(50.0),
                smoothed: Some(48.0),
                stale: false,
                age: Some(0.0),
                errors: 2,
            }],
            fans: vec![FanMetric {
                fan: "front".into(),
                group: Some("case".into()),
                rpms: vec![("fan1".into(), 900.0)],
                duty: Some(42.0),
                applied: false,
            }],
            groups: vec![GroupMetric {
                group: "case".into(),
                state: GroupState::Curve,
                duty: Some(42.0),
            }],
            override_active: false,
            failsafe_activations: 0,
            backend_errors: 0,
            backend_suspended: false,
            backend_recoveries: 0,
        };
        let t = s.render();
        assert!(t.contains("fan_controller_mode{mode=\"dry-run\",backend=\"none\"} 1"));
        assert!(t.contains("fan_controller_sensor_value{sensor=\"cpu\",unit=\"celsius\"} 50"));
        assert!(t.contains("fan_controller_fan_rpm{fan=\"front\",tach=\"fan1\"} 900"));
        assert!(t.contains(
            "fan_controller_fan_duty_percent{fan=\"front\",group=\"case\",applied=\"false\"} 42"
        ));
        assert!(t.contains("fan_controller_group_state{group=\"case\",state=\"curve\"} 1"));
        assert!(t.contains("fan_controller_sensor_errors_total{sensor=\"cpu\"} 2"));
        let d = tempfile::tempdir().unwrap();
        write_atomic(d.path(), "fc.prom", &t).unwrap();
        assert_eq!(fs::read_to_string(d.path().join("fc.prom")).unwrap(), t);
        assert!(!d.path().join(".fc.prom.tmp").exists());
    }
}
