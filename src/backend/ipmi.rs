//! `ipmi`: BMC fan zones through `ipmitool`.
//!
//! Derived from a legacy Python IPMI fan script:
//! Full fan mode for manual control, per-zone duty, Optimal mode to hand back,
//! optional lowering of each fan sensor's Lower Critical threshold (the
//! H12SSL's default 420 RPM trips a failsafe latch to 100% during ramp-down),
//! and periodic read-back of the zone duty to detect and clear that latch by
//! cycling Optimal -> Full. Gradual ramp-down is the controller's rate limit
//! starting from `initialDuty` (100% by default).
//!
//! UNVERIFIED: the raw bytes are Supermicro OEM commands copied from that
//! script; they are board-specific and have not been exercised by this code on
//! any board. Every command can be overridden in config. Tests use a mock runner.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{anyhow, Result};

use super::FanWriter;
use crate::config::{BackendKind, FanConfig, IpmiConfig, IpmiProfile};
use crate::runner::CommandRunner;

struct Commands {
    manual: Vec<String>,
    auto: Vec<String>,
    set_duty: Vec<String>,
    get_duty: Vec<String>,
}

fn v(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

fn commands(c: &IpmiConfig) -> Commands {
    let base = match c.profile {
        IpmiProfile::SupermicroH12 => Commands {
            manual: v(&["raw", "0x30", "0x45", "0x01", "0x01"]),
            auto: v(&["raw", "0x30", "0x45", "0x01", "0x02"]),
            set_duty: v(&[
                "raw",
                "0x30",
                "0x70",
                "0x66",
                "0x01",
                "{zone_hex}",
                "{duty_hex}",
            ]),
            get_duty: v(&["raw", "0x30", "0x70", "0x66", "0x00", "{zone_hex}"]),
        },
    };
    Commands {
        manual: c.manual_mode_command.clone().unwrap_or(base.manual),
        auto: c.auto_mode_command.clone().unwrap_or(base.auto),
        set_duty: c.set_duty_command.clone().unwrap_or(base.set_duty),
        get_duty: c.get_duty_command.clone().unwrap_or(base.get_duty),
    }
}

fn subst(args: &[String], zone: u8, duty: Option<u8>) -> Vec<String> {
    args.iter()
        .map(|a| {
            let mut s = a
                .replace("{zone_hex}", &format!("0x{zone:02x}"))
                .replace("{zone}", &zone.to_string());
            if let Some(d) = duty {
                s = s
                    .replace("{duty_hex}", &format!("0x{d:02x}"))
                    .replace("{duty}", &d.to_string());
            }
            s
        })
        .collect()
}

/// Parse `ipmitool raw` output: one hex byte, e.g. ` 32`.
pub fn parse_raw_byte(s: &str) -> Option<u8> {
    let t = s.split_whitespace().next()?;
    u8::from_str_radix(t.trim_start_matches("0x"), 16).ok()
}

/// Sensor names from `ipmitool sdr type Fan` (`FAN1 | 41h | ok | 29.1 | 1400 RPM`).
pub fn parse_sdr_names(s: &str) -> Vec<String> {
    s.lines()
        .filter_map(|l| {
            let (name, rest) = l.split_once('|')?;
            let name = name.trim();
            (!name.is_empty() && rest.contains('|')).then(|| name.to_string())
        })
        .collect()
}

/// Parse `ipmitool sensor get A B ...`: (sensor id, RPM) for each sensor that
/// has a numeric reading.
pub fn parse_sensor_get(s: &str) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    let mut id: Option<String> = None;
    for line in s.lines() {
        let Some((k, val)) = line.split_once(':') else {
            continue;
        };
        match k.trim() {
            "Sensor ID" => {
                id = Some(
                    val.trim()
                        .split(" (")
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                )
            }
            "Sensor Reading" => {
                if let (Some(name), Some(n)) = (
                    id.clone(),
                    val.split_whitespace()
                        .next()
                        .and_then(|t| t.parse::<f64>().ok()),
                ) {
                    out.push((name, n));
                }
            }
            _ => {}
        }
    }
    out
}

pub struct IpmiWriter {
    ipmitool: String,
    cmds: Commands,
    fans: BTreeMap<String, FanConfig>,
    /// rpmSensors of every configured fan, grouped or not.
    threshold_sensors: Vec<String>,
    runner: Arc<dyn CommandRunner>,
    sleep: Box<dyn Fn(f64)>,
    lower_critical_rpm: Option<u32>,
    verify_every: u32,
    settle: f64,
    floor: f64,
    manual: bool,
    commanded: BTreeMap<u8, u8>,
    /// Polls with writes, for the read-back cadence (`verifyEvery` polls).
    polls: u64,
    recoveries: u64,
}

impl IpmiWriter {
    pub(super) fn new(
        c: &IpmiConfig,
        fans: BTreeMap<String, FanConfig>,
        threshold_sensors: Vec<String>,
        runner: Arc<dyn CommandRunner>,
        sleep: Box<dyn Fn(f64)>,
    ) -> IpmiWriter {
        IpmiWriter {
            ipmitool: c.ipmitool.clone(),
            cmds: commands(c),
            fans,
            threshold_sensors,
            runner,
            sleep,
            lower_critical_rpm: c.lower_critical_rpm,
            verify_every: c.verify_every.max(1),
            settle: c.mode_settle_secs,
            floor: c.floor,
            manual: false,
            commanded: BTreeMap::new(),
            polls: 0,
            recoveries: 0,
        }
    }

    fn ipmi(&self, args: &[String]) -> Result<String> {
        self.runner.run_ok(&self.ipmitool, args)
    }

    fn zone(&self, fan: &str) -> Result<u8> {
        self.fans
            .get(fan)
            .and_then(|f| f.zone)
            .ok_or_else(|| anyhow!("fan {fan}: no ipmi zone"))
    }

    /// Lower thresholds (if configured), clear any failsafe latch by passing
    /// through auto mode, then enter manual mode. Thresholds are lowered on
    /// every fan sensor the BMC lists (`sdr type Fan`, as the legacy Python
    /// script did for FAN1-5 and FANA) plus every configured `rpmSensors`
    /// name: one fan header left at the default threshold can trip the latch.
    fn enter_manual(&mut self) -> Result<()> {
        if let Some(lcr) = self.lower_critical_rpm {
            let mut sensors: BTreeSet<String> = self.threshold_sensors.iter().cloned().collect();
            match self.ipmi(&v(&["sdr", "type", "Fan"])) {
                Ok(out) => sensors.extend(parse_sdr_names(&out)),
                Err(e) => tracing::warn!(
                    "listing BMC fan sensors: {e:#}; lowering only the configured rpmSensors"
                ),
            }
            for s in sensors {
                let args = v(&["sensor", "thresh", &s, "lcr", &lcr.to_string()]);
                if let Err(e) = self.ipmi(&args) {
                    tracing::warn!("lowering {s} Lower Critical threshold: {e:#}");
                }
            }
        }
        self.ipmi(&self.cmds.auto.clone())?;
        (self.sleep)(self.settle);
        self.ipmi(&self.cmds.manual.clone())?;
        (self.sleep)(self.settle);
        self.manual = true;
        Ok(())
    }

    fn write_zone(&self, zone: u8, duty: u8) -> Result<()> {
        self.ipmi(&subst(&self.cmds.set_duty, zone, Some(duty)))?;
        Ok(())
    }

    fn read_zone(&self, zone: u8) -> Result<u8> {
        let out = self.ipmi(&subst(&self.cmds.get_duty, zone, None))?;
        parse_raw_byte(&out).ok_or_else(|| anyhow!("unparseable duty read-back {out:?}"))
    }
}

impl FanWriter for IpmiWriter {
    fn kind(&self) -> BackendKind {
        BackendKind::Ipmi
    }

    fn floor(&self) -> f64 {
        self.floor
    }

    fn auto_is_global(&self) -> bool {
        true
    }

    fn take(&mut self, _fan: &str) -> Result<()> {
        if !self.manual {
            self.enter_manual()?;
        }
        Ok(())
    }

    fn set_duty(&mut self, fan: &str, duty: f64) -> Result<()> {
        let zone = self.zone(fan)?;
        if !self.manual {
            self.enter_manual()?;
        }
        let d = duty.clamp(self.floor, 100.0).round() as u8;
        self.write_zone(zone, d)?;
        self.commanded.insert(zone, d);
        Ok(())
    }

    /// Every `verifyEvery` polls, read back every commanded zone; if any
    /// differs by more than 5 points the BMC has latched its failsafe:
    /// cycle Optimal -> Full and re-apply every zone.
    fn verify(&mut self) -> Result<()> {
        if !self.manual || self.commanded.is_empty() {
            return Ok(());
        }
        self.polls += 1;
        if !self.polls.is_multiple_of(u64::from(self.verify_every)) {
            return Ok(());
        }
        let mut latched = Vec::new();
        for (z, d) in self.commanded.clone() {
            let actual = self.read_zone(z)?;
            if (i16::from(actual) - i16::from(d)).abs() > 5 {
                latched.push(format!("zone {z} reads {actual}%, commanded {d}%"));
            }
        }
        if !latched.is_empty() {
            tracing::warn!("BMC override ({}); clearing the latch", latched.join(", "));
            self.recoveries += 1;
            self.enter_manual()?;
            for (z, dz) in self.commanded.clone() {
                self.write_zone(z, dz)?;
            }
        }
        Ok(())
    }

    fn set_auto(&mut self, _fan: &str) -> Result<()> {
        self.ipmi(&self.cmds.auto.clone())?;
        self.manual = false;
        self.commanded.clear();
        Ok(())
    }

    fn set_auto_global(&mut self) -> Option<Result<()>> {
        Some(self.set_auto(""))
    }

    fn recoveries(&self) -> u64 {
        self.recoveries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::MockRunner;

    fn fans() -> BTreeMap<String, FanConfig> {
        let mut m = BTreeMap::new();
        m.insert(
            "zone0".to_string(),
            FanConfig {
                zone: Some(0),
                rpm_sensors: vec!["FAN1".into(), "FAN4".into()],
                ..Default::default()
            },
        );
        m.insert(
            "zone1".to_string(),
            FanConfig {
                zone: Some(1),
                ..Default::default()
            },
        );
        m
    }

    fn writer(m: Arc<MockRunner>, cfg: IpmiConfig) -> IpmiWriter {
        let sensors = fans()
            .values()
            .flat_map(|f| f.rpm_sensors.clone())
            .collect();
        IpmiWriter::new(&cfg, fans(), sensors, m, Box::new(|_| {}))
    }

    #[test]
    fn take_lowers_thresholds_cycles_mode_and_sets_zone() {
        let m = Arc::new(MockRunner::new());
        let cfg = IpmiConfig {
            lower_critical_rpm: Some(100),
            ..Default::default()
        };
        let mut w = writer(m.clone(), cfg);
        w.take("zone0").unwrap();
        w.set_duty("zone0", 42.4).unwrap();
        assert_eq!(
            m.calls(),
            vec![
                "ipmitool sdr type Fan",
                "ipmitool sensor thresh FAN1 lcr 100",
                "ipmitool sensor thresh FAN4 lcr 100",
                "ipmitool raw 0x30 0x45 0x01 0x02",
                "ipmitool raw 0x30 0x45 0x01 0x01",
                "ipmitool raw 0x30 0x70 0x66 0x01 0x00 0x2a",
            ]
        );
    }

    #[test]
    fn set_auto_is_optimal_mode_and_idempotent() {
        let m = Arc::new(MockRunner::new());
        let mut w = writer(m.clone(), IpmiConfig::default());
        w.set_auto("zone0").unwrap();
        w.set_auto("zone1").unwrap();
        assert_eq!(m.calls(), vec!["ipmitool raw 0x30 0x45 0x01 0x02"; 2]);
        assert!(w.auto_is_global());
    }

    #[test]
    fn detects_and_clears_failsafe_latch() {
        let m = Arc::new(MockRunner::new());
        m.on(
            &["ipmitool", "raw", "0x30", "0x70", "0x66", "0x00"],
            " 64\n",
        );
        let cfg = IpmiConfig {
            verify_every: 2,
            ..Default::default()
        };
        let mut w = writer(m.clone(), cfg);
        w.set_duty("zone0", 40.0).unwrap();
        w.verify().unwrap();
        assert_eq!(w.recoveries(), 0);
        m.clear();
        w.set_duty("zone0", 40.0).unwrap();
        w.verify().unwrap(); // 2nd poll: read-back says 100%
        assert_eq!(w.recoveries(), 1);
        assert_eq!(
            m.calls(),
            vec![
                "ipmitool raw 0x30 0x70 0x66 0x01 0x00 0x28",
                "ipmitool raw 0x30 0x70 0x66 0x00 0x00",
                "ipmitool raw 0x30 0x45 0x01 0x02",
                "ipmitool raw 0x30 0x45 0x01 0x01",
                "ipmitool raw 0x30 0x70 0x66 0x01 0x00 0x28",
            ]
        );
    }

    #[test]
    fn matching_read_back_needs_no_recovery() {
        let m = Arc::new(MockRunner::new());
        m.on(
            &["ipmitool", "raw", "0x30", "0x70", "0x66", "0x00"],
            " 28\n",
        );
        let cfg = IpmiConfig {
            verify_every: 1,
            ..Default::default()
        };
        let mut w = writer(m, cfg);
        w.set_duty("zone0", 40.0).unwrap();
        w.verify().unwrap();
        assert_eq!(w.recoveries(), 0);
    }

    #[test]
    fn lowers_threshold_on_every_bmc_fan_sensor() {
        let m = Arc::new(MockRunner::new());
        m.on(
            &["ipmitool", "sdr", "type", "Fan"],
            "FAN1             | 41h | ok  | 29.1 | 1400 RPM\nFAN3             | 43h | ns  | 29.3 | No Reading\nFANA             | 46h | ok  | 29.6 | 1200 RPM\n",
        );
        let cfg = IpmiConfig {
            lower_critical_rpm: Some(100),
            ..Default::default()
        };
        let mut w = writer(m.clone(), cfg);
        w.take("zone0").unwrap();
        let thresh: Vec<String> = m
            .calls()
            .into_iter()
            .filter(|c| c.contains("thresh"))
            .collect();
        assert_eq!(
            thresh,
            vec![
                "ipmitool sensor thresh FAN1 lcr 100",
                "ipmitool sensor thresh FAN3 lcr 100",
                "ipmitool sensor thresh FAN4 lcr 100",
                "ipmitool sensor thresh FANA lcr 100",
            ]
        );
    }

    #[test]
    fn commands_are_overridable_and_floor_applies() {
        let m = Arc::new(MockRunner::new());
        let cfg = IpmiConfig {
            set_duty_command: Some(v(&["raw", "0xAA", "{zone}", "{duty}"])),
            floor: 30.0,
            ..Default::default()
        };
        let mut w = writer(m.clone(), cfg);
        w.set_duty("zone1", 10.0).unwrap();
        assert_eq!(m.calls().last().unwrap(), "ipmitool raw 0xAA 1 30");
    }

    #[test]
    fn failing_ipmitool_is_an_error() {
        let m = Arc::new(MockRunner::new());
        m.on_status(&["ipmitool"], 1);
        let mut w = writer(m, IpmiConfig::default());
        assert!(w.set_duty("zone0", 50.0).is_err());
        assert!(w.set_auto("zone0").is_err());
    }

    #[test]
    fn parsers() {
        assert_eq!(parse_raw_byte(" 32\n"), Some(0x32));
        assert_eq!(parse_raw_byte(""), None);
        assert_eq!(
            parse_sdr_names("FAN1 | 41h | ok | 29.1 | 1400 RPM\ngarbage\n"),
            vec!["FAN1"]
        );
        let s = "Locating sensor record...\nSensor ID              : FAN1 (0x41)\n Entity ID             : 29.1\n Sensor Reading        : 1820 (+/- 140) RPM\n";
        assert_eq!(parse_sensor_get(s), vec![("FAN1".to_string(), 1820.0)]);
    }
}
