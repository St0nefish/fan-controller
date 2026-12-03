//! `hwmon-pwm`: drives `pwmN` through the kernel hwmon interface.
//!
//! Taking control records the chip's current `pwmN_enable` (in memory and in
//! `<stateDir>/hwmon-pwm-original.json`, written BEFORE anything changes), then
//! sets `pwmN_enable = 1` (manual). The state file is keyed by the physical
//! actuator (chip name, device path without `hwmon/hwmonN`, pwm channel), not
//! by fan name. `set_auto` writes the recorded value back; a fresh process
//! (`restore`) reads it from the state file. With no recorded value it writes
//! the fan's configured `autoEnable` only if the channel is in manual mode now,
//! so a stop that never took a fan does not change the BIOS fan mode. It never
//! "restores" to 1 (manual).
//!
//! Exercised only against a fake sysfs tree. Not run on any real host: the probed ASUS X570-E machine had
//! no pwm-capable hwmon driver loaded at probe time (see docs/design.md, Open decisions).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};

use super::FanWriter;
use crate::config::{BackendKind, FanConfig};
use crate::sysfs::{read_trimmed, HwmonChip, Sysfs};

const STATE_FILE: &str = "hwmon-pwm-original.json";
/// `pwmN_enable` value for manual control (hwmon sysfs ABI).
const MANUAL: u32 = 1;

pub struct HwmonPwmWriter {
    fans: BTreeMap<String, FanConfig>,
    sysfs: Sysfs,
    state_dir: PathBuf,
    floor: f64,
    original: BTreeMap<String, u32>,
}

impl HwmonPwmWriter {
    pub(super) fn new(
        fans: BTreeMap<String, FanConfig>,
        sysfs: Sysfs,
        state_dir: PathBuf,
        floor: f64,
    ) -> HwmonPwmWriter {
        HwmonPwmWriter {
            fans,
            sysfs,
            state_dir,
            floor,
            original: BTreeMap::new(),
        }
    }

    /// (`pwmN`, `pwmN_enable`, actuator key) for a fan, resolved now.
    fn resolve(&self, fan: &str) -> Result<(PathBuf, PathBuf, String)> {
        let f = self
            .fans
            .get(fan)
            .ok_or_else(|| anyhow!("unknown fan {fan:?}"))?;
        let chip = f
            .chip
            .as_deref()
            .ok_or_else(|| anyhow!("fan {fan}: no chip"))?;
        let n = f.pwm.ok_or_else(|| anyhow!("fan {fan}: no pwm"))?;
        let c = self.sysfs.find_chip(chip, f.device_path.as_deref())?;
        Ok((
            c.file(&format!("pwm{n}")),
            c.file(&format!("pwm{n}_enable")),
            actuator_key(&c, n),
        ))
    }

    fn paths(&self, fan: &str) -> Result<(PathBuf, PathBuf)> {
        self.resolve(fan).map(|(p, e, _)| (p, e))
    }

    /// Refuse two fans that resolve to the same pwm channel (fans whose chip
    /// cannot be resolved now are skipped: they fail at write time instead).
    pub(super) fn check_distinct(&self) -> Result<()> {
        let mut seen: BTreeMap<String, &str> = BTreeMap::new();
        for fan in self.fans.keys() {
            if let Ok((_, _, key)) = self.resolve(fan) {
                if let Some(other) = seen.insert(key.clone(), fan) {
                    bail!("fans {other:?} and {fan:?} both resolve to {key}: duplicate writers");
                }
            }
        }
        Ok(())
    }

    fn state_path(&self) -> PathBuf {
        self.state_dir.join(STATE_FILE)
    }

    /// The recorded originals. A missing file is empty; an unreadable or
    /// unparseable one is an error (never silently treated as empty).
    fn load_state(&self) -> Result<BTreeMap<String, u32>> {
        let p = self.state_path();
        match fs::read_to_string(&p) {
            Ok(s) => serde_json::from_str(&s).with_context(|| format!("parsing {}", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
        }
    }

    fn save_state(&self, st: &BTreeMap<String, u32>) -> Result<()> {
        fs::create_dir_all(&self.state_dir)
            .with_context(|| format!("creating {}", self.state_dir.display()))?;
        let tmp = self.state_dir.join(format!(".{STATE_FILE}.tmp"));
        fs::write(&tmp, serde_json::to_string_pretty(st)?)?;
        fs::rename(&tmp, self.state_path())?;
        Ok(())
    }

    fn recorded(&self, key: &str) -> Option<u32> {
        if let Some(v) = self.original.get(key) {
            return Some(*v);
        }
        match self.load_state() {
            Ok(st) => st.get(key).copied(),
            Err(e) => {
                tracing::warn!("{e:#}; falling back to autoEnable");
                None
            }
        }
    }
}

/// Identity of a pwm channel that survives hwmonN renumbering and fan renames:
/// chip name, device path without the trailing `hwmon/hwmonN`, channel.
fn actuator_key(c: &HwmonChip, pwm: u32) -> String {
    let mut dev = c.device_path.as_str();
    if let Some((d, last)) = dev.rsplit_once('/') {
        if last.starts_with("hwmon") {
            dev = d.strip_suffix("/hwmon").unwrap_or(d);
        }
    }
    format!("{}@{dev}:pwm{pwm}", c.name)
}

fn read_enable(p: &std::path::Path) -> Result<u32> {
    read_trimmed(p)?
        .parse()
        .with_context(|| format!("parsing {}", p.display()))
}

fn write_value(p: &PathBuf, v: u32) -> Result<()> {
    fs::write(p, format!("{v}\n")).with_context(|| format!("writing {v} to {}", p.display()))
}

impl FanWriter for HwmonPwmWriter {
    fn kind(&self) -> BackendKind {
        BackendKind::HwmonPwm
    }

    fn floor(&self) -> f64 {
        self.floor
    }

    fn take(&mut self, fan: &str) -> Result<()> {
        let (_, enable, key) = self.resolve(fan)?;
        let current = read_enable(&enable)?;
        // An unparseable state file fails the takeover rather than being
        // overwritten with only this fan (which would lose the others).
        let mut st = self.load_state()?;
        // A value from an earlier run of ours wins: `current` may be the manual
        // mode that run left behind.
        let original = match st.get(&key) {
            Some(v) => *v,
            None if current == MANUAL => {
                let fallback = self.fans.get(fan).and_then(|f| f.auto_enable).ok_or_else(|| {
                    anyhow!("fan {fan}: pwm_enable is already manual and no autoEnable is configured")
                })?;
                tracing::warn!(
                    "fan {fan}: pwm_enable is already {MANUAL} (manual) at takeover; will restore autoEnable={fallback}"
                );
                fallback
            }
            None => current,
        };
        if original == MANUAL {
            bail!("fan {fan}: the value to restore would be {MANUAL} (manual); refusing to take control");
        }
        st.insert(key.clone(), original);
        self.save_state(&st)?;
        self.original.insert(key, original);
        write_value(&enable, MANUAL)
    }

    fn set_duty(&mut self, fan: &str, duty: f64) -> Result<()> {
        let (pwm, enable) = self.paths(fan)?;
        // Something (driver, BIOS, another tool) may have flipped the mode back.
        if read_trimmed(&enable)? != MANUAL.to_string() {
            tracing::warn!("fan {fan}: pwm_enable changed under us; re-taking manual control");
            write_value(&enable, MANUAL)?;
        }
        let raw = (duty.clamp(self.floor, 100.0) * 255.0 / 100.0).round() as u32;
        write_value(&pwm, raw)
    }

    fn set_auto(&mut self, fan: &str) -> Result<()> {
        let (_, enable, key) = self.resolve(fan)?;
        let v = match self.recorded(&key) {
            Some(v) => v,
            None => {
                if read_enable(&enable)? != MANUAL {
                    // Not taken by us and not manual: firmware already controls
                    // it; leave its mode (e.g. BIOS Smart Fan) untouched.
                    return Ok(());
                }
                self.fans
                    .get(fan)
                    .and_then(|f| f.auto_enable)
                    .ok_or_else(|| {
                        anyhow!("fan {fan}: pwm_enable is manual, no recorded value and no autoEnable configured")
                    })?
            }
        };
        if v == MANUAL {
            bail!("fan {fan}: refusing to \"restore\" pwm_enable to {MANUAL} (manual)");
        }
        write_value(&enable, v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysfs::fake::FakeSysfs;

    fn fans(auto_enable: Option<u32>) -> BTreeMap<String, FanConfig> {
        let mut m = BTreeMap::new();
        m.insert(
            "cpu".to_string(),
            FanConfig {
                chip: Some("nct6798".into()),
                pwm: Some(2),
                tach: Some(2),
                auto_enable,
                ..Default::default()
            },
        );
        m
    }

    fn setup(enable: &str) -> (FakeSysfs, PathBuf, PathBuf) {
        let f = FakeSysfs::new();
        let dir = f.hwmon(
            "hwmon4",
            "platform/nct6775.656",
            "nct6798",
            &[
                ("pwm2", "153"),
                ("pwm2_enable", enable),
                ("fan2_input", "900"),
            ],
        );
        let state = f.root().join("run/fan-controller");
        (f, dir, state)
    }

    fn read(p: PathBuf) -> String {
        fs::read_to_string(p).unwrap().trim().to_string()
    }

    #[test]
    fn take_records_original_then_restores_it() {
        let (f, dir, state) = setup("5");
        let mut w = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), state.clone(), 20.0);
        w.take("cpu").unwrap();
        assert_eq!(read(dir.join("pwm2_enable")), "1");
        assert!(read(state.join(STATE_FILE))
            .contains("\"nct6798@/sys/devices/platform/nct6775.656:pwm2\": 5"));
        w.set_duty("cpu", 50.0).unwrap();
        assert_eq!(read(dir.join("pwm2")), "128");
        w.set_duty("cpu", 5.0).unwrap();
        assert_eq!(read(dir.join("pwm2")), "51", "floor 20% = 51/255");
        w.set_auto("cpu").unwrap();
        assert_eq!(
            read(dir.join("pwm2_enable")),
            "5",
            "original, not autoEnable"
        );
        w.set_auto("cpu").unwrap();
        assert_eq!(read(dir.join("pwm2_enable")), "5", "idempotent");
    }

    #[test]
    fn fresh_process_restores_from_state_file() {
        let (f, dir, state) = setup("5");
        let mut w = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), state.clone(), 20.0);
        w.take("cpu").unwrap();
        w.set_duty("cpu", 60.0).unwrap();
        drop(w); // simulates a crash: no set_auto
        assert_eq!(read(dir.join("pwm2_enable")), "1");
        let mut r = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), state, 20.0);
        r.set_auto("cpu").unwrap();
        assert_eq!(read(dir.join("pwm2_enable")), "5");
    }

    #[test]
    fn restart_after_crash_keeps_the_true_original() {
        let (f, dir, state) = setup("5");
        let mut w = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), state.clone(), 20.0);
        w.take("cpu").unwrap();
        drop(w); // crash left pwm2_enable = 1
        let mut w2 = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), state, 20.0);
        w2.take("cpu").unwrap();
        w2.set_auto("cpu").unwrap();
        assert_eq!(read(dir.join("pwm2_enable")), "5");
    }

    #[test]
    fn no_state_falls_back_to_auto_enable_or_errors() {
        let (f, dir, state) = setup("1");
        let mut w = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), state.clone(), 20.0);
        w.set_auto("cpu").unwrap();
        assert_eq!(read(dir.join("pwm2_enable")), "2");
        fs::write(dir.join("pwm2_enable"), "1\n").unwrap();
        let mut w = HwmonPwmWriter::new(fans(None), f.sysfs(), state, 20.0);
        assert!(w.set_auto("cpu").is_err());
        assert!(
            w.take("cpu").is_err(),
            "already manual, nothing to restore to"
        );
        assert_eq!(
            read(dir.join("pwm2_enable")),
            "1",
            "take failed before writing"
        );
    }

    #[test]
    fn set_auto_without_original_leaves_non_manual_mode_alone() {
        // BIOS mode 5, configured autoEnable 2, never taken: a stop must not
        // switch the channel to mode 2.
        let (f, dir, state) = setup("5");
        let mut w = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), state, 20.0);
        w.set_auto("cpu").unwrap();
        assert_eq!(read(dir.join("pwm2_enable")), "5");
    }

    #[test]
    fn never_restores_to_manual() {
        let (f, dir, state) = setup("1");
        let mut w = HwmonPwmWriter::new(fans(Some(1)), f.sysfs(), state.clone(), 20.0);
        assert!(w.set_auto("cpu").is_err());
        assert!(w.take("cpu").is_err());
        assert_eq!(read(dir.join("pwm2_enable")), "1");
        assert!(!state.join(STATE_FILE).exists());
    }

    #[test]
    fn state_file_is_keyed_by_device_and_pwm_not_fan_name() {
        let (f, dir, state) = setup("5");
        let mut w = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), state.clone(), 20.0);
        w.take("cpu").unwrap();
        drop(w); // crash: pwm2_enable left at 1
        let mut renamed = BTreeMap::new();
        renamed.insert("cooler".to_string(), fans(Some(2)).remove("cpu").unwrap());
        let mut r = HwmonPwmWriter::new(renamed, f.sysfs(), state, 20.0);
        r.set_auto("cooler").unwrap();
        assert_eq!(
            read(dir.join("pwm2_enable")),
            "5",
            "recorded original, not autoEnable"
        );
    }

    #[test]
    fn corrupt_state_file_fails_take_and_is_kept() {
        let (f, dir, state) = setup("5");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join(STATE_FILE), "{ not json").unwrap();
        let mut w = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), state.clone(), 20.0);
        assert!(w.take("cpu").is_err());
        assert_eq!(read(state.join(STATE_FILE)), "{ not json");
        assert_eq!(read(dir.join("pwm2_enable")), "5");
    }

    #[test]
    fn actuator_key_drops_the_hwmon_index_in_both_layouts() {
        let chip = |p: &str| HwmonChip {
            hwmon: "hwmon3".into(),
            dir: PathBuf::new(),
            name: "x".into(),
            device_path: p.into(),
        };
        assert_eq!(
            actuator_key(&chip("/sys/devices/platform/nct6775.656/hwmon/hwmon3"), 1),
            "x@/sys/devices/platform/nct6775.656:pwm1"
        );
        assert_eq!(
            actuator_key(
                &chip("/sys/devices/pci0000:00/0000:02:00.0/nvme/nvme3/hwmon3"),
                1
            ),
            "x@/sys/devices/pci0000:00/0000:02:00.0/nvme/nvme3:pwm1"
        );
    }

    #[test]
    fn two_fans_on_one_pwm_are_refused() {
        let (f, _dir, state) = setup("5");
        let mut m = fans(Some(2));
        let mut other = m["cpu"].clone();
        other.device_path = Some("nct6775".into());
        m.insert("cpu2".into(), other);
        let w = HwmonPwmWriter::new(m, f.sysfs(), state, 20.0);
        assert!(w.check_distinct().is_err());
    }

    #[test]
    fn retakes_manual_if_mode_flipped() {
        let (f, dir, state) = setup("5");
        let mut w = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), state, 0.0);
        w.take("cpu").unwrap();
        fs::write(dir.join("pwm2_enable"), "5\n").unwrap();
        w.set_duty("cpu", 100.0).unwrap();
        assert_eq!(read(dir.join("pwm2_enable")), "1");
        assert_eq!(read(dir.join("pwm2")), "255");
    }

    #[test]
    fn missing_chip_is_an_error() {
        let f = FakeSysfs::new();
        let mut w = HwmonPwmWriter::new(fans(Some(2)), f.sysfs(), f.root().join("run"), 20.0);
        assert!(w.take("cpu").is_err());
        assert!(w.set_auto("cpu").is_err());
    }
}
