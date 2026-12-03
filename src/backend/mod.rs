//! Fan backends.
//!
//! The read side (`FanReader`: list fans, read RPM) is available in every mode.
//! The write side (`FanWriter`: take control, set duty, hand back to firmware
//! auto) can only be reached through a `WritableBackend`, and the only way to
//! build one is `WritableBackend::open`, which consumes a `ControlToken`.
//! `ControlToken::for_mode` returns `None` for `monitor` and `dry-run`, and the
//! writer types' constructors are private to this module tree, so monitor and
//! dry-run code cannot obtain anything that writes.

pub mod framework_ec;
pub mod hwmon_pwm;
pub mod ipmi;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};

use crate::config::{BackendKind, Config, FanConfig, Mode};
use crate::runner::CommandRunner;
use crate::sysfs::{read_number, Sysfs};

/// Read-only view of the fans: never changes fan state.
pub trait FanReader {
    fn list_fans(&self) -> Vec<String>;
    /// Called once at the start of each poll (lets shell-out readers cache).
    fn begin_poll(&mut self) {}
    /// RPM readings for a fan, labelled by tach (an IPMI zone has several).
    fn read_rpm(&mut self, fan: &str) -> Result<Vec<(String, f64)>>;
}

/// Write side of a backend. Implemented only by types in this module tree.
pub trait FanWriter {
    fn kind(&self) -> BackendKind;
    /// Lowest duty the backend accepts; `WritableBackend` never goes below it.
    fn floor(&self) -> f64;
    /// True if handing one fan back to auto hands back all of them (IPMI fan
    /// mode is board-global).
    fn auto_is_global(&self) -> bool {
        false
    }
    /// Take manual control of a fan (record its current mode first).
    fn take(&mut self, fan: &str) -> Result<()>;
    fn set_duty(&mut self, fan: &str, duty: f64) -> Result<()>;
    /// Return the fan to firmware automatic control. Must be idempotent and
    /// must not depend on in-process state (the `restore` command calls it in a
    /// fresh process).
    fn set_auto(&mut self, fan: &str) -> Result<()>;
    /// Hand every fan back with one command, if the backend has one (IPMI
    /// Optimal mode, bare `framework_tool --autofanctrl`). `None`: no such form.
    fn set_auto_global(&mut self) -> Option<Result<()>> {
        None
    }
    /// Called once per poll after the poll's writes (IPMI latch read-back).
    fn verify(&mut self) -> Result<()> {
        Ok(())
    }
    /// Times the backend detected and undid a firmware override.
    fn recoveries(&self) -> u64 {
        0
    }
}

/// Permission to write fans. Only `control` mode yields one.
#[derive(Debug)]
pub struct ControlToken {
    _private: (),
}

impl ControlToken {
    /// The `identify` subcommand is itself the owner's explicit request to write a
    /// fan, whatever the configured mode. Nothing else may call this.
    pub fn for_identify() -> ControlToken {
        ControlToken { _private: () }
    }

    pub fn for_mode(mode: Mode) -> Option<ControlToken> {
        match mode {
            Mode::Control => Some(ControlToken { _private: () }),
            Mode::Monitor | Mode::DryRun => None,
        }
    }
}

/// What this process knows about a fan's mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FanState {
    /// Not written by this process yet: a previous run, a crash or a manual
    /// procedure may have left it in manual mode.
    Unknown,
    Taken,
    Auto,
}

/// Total time `release_all` may spend before it stops starting new commands,
/// so the `restore` in `ExecStopPost` finishes inside the unit's
/// `TimeoutStopSec` even when every command runs into the runner timeout.
pub const RELEASE_BUDGET: Duration = Duration::from_secs(20);

/// The only handle that can write fans. On drop it hands every configured fan
/// back to firmware auto control unless `release_all` already did.
pub struct WritableBackend {
    inner: Box<dyn FanWriter>,
    fans: Vec<String>,
    state: BTreeMap<String, FanState>,
    released: bool,
    release_budget: Duration,
}

impl WritableBackend {
    /// Build the configured writer. Consumes the token.
    pub fn open(
        cfg: &Config,
        _token: ControlToken,
        sysfs: Sysfs,
        runner: Arc<dyn CommandRunner>,
    ) -> Result<WritableBackend> {
        let fans: BTreeMap<String, FanConfig> = cfg
            .controlled_fans()
            .into_iter()
            .filter_map(|f| cfg.fans.get(&f).map(|c| (f.clone(), c.clone())))
            .collect();
        let inner: Box<dyn FanWriter> = match cfg.backend.kind {
            BackendKind::None => return Err(anyhow!("backend \"none\" cannot write")),
            BackendKind::HwmonPwm => {
                let w = hwmon_pwm::HwmonPwmWriter::new(
                    fans.clone(),
                    sysfs,
                    cfg.state_dir.clone(),
                    cfg.backend.floor(),
                );
                w.check_distinct()?;
                Box::new(w)
            }
            BackendKind::Ipmi => Box::new(ipmi::IpmiWriter::new(
                &cfg.backend.ipmi,
                fans.clone(),
                // every configured fan's sensors, grouped or not
                cfg.fans
                    .values()
                    .flat_map(|f| f.rpm_sensors.iter().cloned())
                    .collect(),
                runner,
                Box::new(|s| std::thread::sleep(Duration::from_secs_f64(s))),
            )),
            BackendKind::FrameworkEc => Box::new(framework_ec::FrameworkEcWriter::new(
                &cfg.backend.framework_ec,
                fans.clone(),
                runner,
            )),
        };
        Ok(WritableBackend::from_writer(
            inner,
            fans.into_keys().collect(),
        ))
    }

    fn from_writer(inner: Box<dyn FanWriter>, fans: Vec<String>) -> WritableBackend {
        WritableBackend {
            inner,
            state: fans
                .iter()
                .map(|f| (f.clone(), FanState::Unknown))
                .collect(),
            fans,
            released: false,
            release_budget: RELEASE_BUDGET,
        }
    }

    /// Drop a backend that must not be used. If it never took a fan nothing is
    /// written; otherwise the fans it took are handed back as on any drop.
    pub fn discard(mut self) {
        if !self.state.values().any(|s| *s == FanState::Taken) {
            self.released = true;
        }
    }

    pub fn floor(&self) -> f64 {
        self.inner.floor()
    }

    pub fn auto_is_global(&self) -> bool {
        self.inner.auto_is_global()
    }

    pub fn recoveries(&self) -> u64 {
        self.inner.recoveries()
    }

    pub fn is_taken(&self, fan: &str) -> bool {
        self.state.get(fan) == Some(&FanState::Taken)
    }

    /// True unless this process has seen the fan handed back to firmware
    /// auto: a fan it took, or one it has not touched yet (a previous run may
    /// have left it in manual mode).
    pub fn needs_auto(&self, fan: &str) -> bool {
        matches!(
            self.state.get(fan),
            Some(FanState::Taken | FanState::Unknown)
        )
    }

    /// Write a duty (taking control first if needed), never below the floor.
    pub fn set_duty(&mut self, fan: &str, duty: f64) -> Result<()> {
        if !self.is_taken(fan) {
            self.inner.take(fan)?;
            self.state.insert(fan.to_string(), FanState::Taken);
        }
        self.released = false;
        let d = duty.clamp(self.inner.floor(), 100.0);
        self.inner.set_duty(fan, d)
    }

    /// The backend's per-poll check of what it wrote (only while it holds fans).
    pub fn verify(&mut self) -> Result<()> {
        if self.state.values().any(|s| *s == FanState::Taken) {
            self.inner.verify()
        } else {
            Ok(())
        }
    }

    fn mark_all_auto(&mut self) {
        for s in self.state.values_mut() {
            *s = FanState::Auto;
        }
    }

    pub fn set_auto(&mut self, fan: &str) -> Result<()> {
        let r = self.inner.set_auto(fan);
        if r.is_ok() {
            if self.inner.auto_is_global() {
                self.mark_all_auto();
            } else if let Some(s) = self.state.get_mut(fan) {
                *s = FanState::Auto;
            }
        }
        r
    }

    /// Hand every configured fan back to firmware auto. The backend's global
    /// form goes first (one command); per-fan forms follow only if it is
    /// missing or failed. Tries every fan even if some fail, but starts no new
    /// command once `RELEASE_BUDGET` is spent, and reports the failures.
    pub fn release_all(&mut self) -> Result<()> {
        let start = Instant::now();
        let mut errs = Vec::new();
        let mut done = false;
        if let Some(r) = self.inner.set_auto_global() {
            match r {
                Ok(()) => {
                    self.mark_all_auto();
                    done = true;
                }
                Err(e) => errs.push(format!("all fans: {e:#}")),
            }
        }
        if !done {
            for fan in self.fans.clone() {
                if start.elapsed() >= self.release_budget {
                    errs.push(format!(
                        "{fan}: not attempted, restore time budget {:?} spent",
                        self.release_budget
                    ));
                    continue;
                }
                match self.set_auto(&fan) {
                    Ok(()) if self.inner.auto_is_global() => {
                        errs.clear();
                        break;
                    }
                    Ok(()) => {}
                    Err(e) => errs.push(format!("{fan}: {e:#}")),
                }
            }
        }
        self.released = true;
        if errs.is_empty() {
            Ok(())
        } else {
            Err(anyhow!("set_auto failed: {}", errs.join("; ")))
        }
    }
}

impl Drop for WritableBackend {
    fn drop(&mut self) {
        if !self.released {
            if let Err(e) = self.release_all() {
                tracing::error!("restoring firmware auto control on drop: {e:#}");
            }
        }
    }
}

/// RPM reader for every backend: a fan's RPM comes from a hwmon tach if it has
/// `chip`+`tach`, else from the backend (IPMI sensors, framework_tool).
pub struct TachReader {
    fans: BTreeMap<String, FanConfig>,
    kind: BackendKind,
    sysfs: Sysfs,
    runner: Arc<dyn CommandRunner>,
    ipmitool: String,
    framework_tool: String,
    framework_cache: Option<Result<Vec<(String, f64)>, String>>,
}

impl TachReader {
    pub fn new(cfg: &Config, sysfs: Sysfs, runner: Arc<dyn CommandRunner>) -> TachReader {
        TachReader {
            fans: cfg.fans.clone(),
            kind: cfg.backend.kind,
            sysfs,
            runner,
            ipmitool: cfg.backend.ipmi.ipmitool.clone(),
            framework_tool: cfg.backend.framework_ec.framework_tool.clone(),
            framework_cache: None,
        }
    }
}

impl FanReader for TachReader {
    fn list_fans(&self) -> Vec<String> {
        self.fans.keys().cloned().collect()
    }

    fn begin_poll(&mut self) {
        self.framework_cache = None;
    }

    fn read_rpm(&mut self, fan: &str) -> Result<Vec<(String, f64)>> {
        let f = self
            .fans
            .get(fan)
            .ok_or_else(|| anyhow!("unknown fan {fan:?}"))?
            .clone();
        if let (Some(chip), Some(t)) = (&f.chip, f.tach) {
            let c = self.sysfs.find_chip(chip, f.device_path.as_deref())?;
            let v = read_number(&c.file(&format!("fan{t}_input")))?;
            return Ok(vec![(format!("fan{t}"), v)]);
        }
        match self.kind {
            BackendKind::Ipmi if !f.rpm_sensors.is_empty() => {
                let mut args = vec!["sensor".to_string(), "get".to_string()];
                args.extend(f.rpm_sensors.iter().cloned());
                let out = self.runner.run_ok(&self.ipmitool, &args)?;
                Ok(ipmi::parse_sensor_get(&out))
            }
            BackendKind::FrameworkEc if f.index.is_some() => {
                if self.framework_cache.is_none() {
                    let r = self
                        .runner
                        .run_ok(&self.framework_tool, &["--thermal".to_string()])
                        .map(|o| framework_ec::parse_thermal_rpms(&o))
                        .map_err(|e| format!("{e:#}"));
                    self.framework_cache = Some(r);
                }
                let all = self
                    .framework_cache
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .map_err(|e| anyhow!("{e}"))?;
                let i = f.index.unwrap() as usize;
                all.get(i)
                    .cloned()
                    .map(|x| vec![x])
                    .ok_or_else(|| anyhow!("framework_tool --thermal shows no RPM line #{i}"))
            }
            _ => Ok(Vec::new()),
        }
    }
}

#[cfg(test)]
pub mod testing {
    //! A recording writer for controller tests.
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct Log {
        pub events: Mutex<Vec<String>>,
        pub fail_set_duty: Mutex<bool>,
        /// Fans whose `set_duty` fails (in addition to `fail_set_duty`).
        pub fail_fans: Mutex<BTreeSet<String>>,
        pub fail_set_auto: Mutex<bool>,
        /// Seconds each `set_auto` takes.
        pub auto_delay: Mutex<f64>,
    }

    pub struct RecordingWriter {
        pub log: Arc<Log>,
        pub floor: f64,
        pub global_auto: bool,
    }

    impl FanWriter for RecordingWriter {
        fn kind(&self) -> BackendKind {
            BackendKind::HwmonPwm
        }
        fn floor(&self) -> f64 {
            self.floor
        }
        fn auto_is_global(&self) -> bool {
            self.global_auto
        }
        fn take(&mut self, fan: &str) -> Result<()> {
            self.log.events.lock().unwrap().push(format!("take {fan}"));
            Ok(())
        }
        fn set_duty(&mut self, fan: &str, duty: f64) -> Result<()> {
            if *self.log.fail_set_duty.lock().unwrap()
                || self.log.fail_fans.lock().unwrap().contains(fan)
            {
                self.log.events.lock().unwrap().push(format!("fail {fan}"));
                return Err(anyhow!("injected failure"));
            }
            self.log
                .events
                .lock()
                .unwrap()
                .push(format!("duty {fan} {duty:.1}"));
            Ok(())
        }
        fn set_auto(&mut self, fan: &str) -> Result<()> {
            let delay = *self.log.auto_delay.lock().unwrap();
            if delay > 0.0 {
                std::thread::sleep(Duration::from_secs_f64(delay));
            }
            if *self.log.fail_set_auto.lock().unwrap() {
                self.log
                    .events
                    .lock()
                    .unwrap()
                    .push(format!("auto-fail {fan}"));
                return Err(anyhow!("injected set_auto failure"));
            }
            self.log.events.lock().unwrap().push(format!("auto {fan}"));
            Ok(())
        }
    }

    /// Shorten `release_all`'s time budget (tests).
    pub fn set_release_budget(w: &mut WritableBackend, d: Duration) {
        w.release_budget = d;
    }

    pub fn recording(fans: &[&str], floor: f64, global_auto: bool) -> (WritableBackend, Arc<Log>) {
        let log = Arc::new(Log::default());
        let w = RecordingWriter {
            log: log.clone(),
            floor,
            global_auto,
        };
        (
            WritableBackend::from_writer(Box::new(w), fans.iter().map(|s| s.to_string()).collect()),
            log,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::testing::recording;
    use super::*;
    use crate::runner::MockRunner;
    use crate::sysfs::fake::FakeSysfs;

    #[test]
    fn only_control_mode_yields_a_token() {
        assert!(ControlToken::for_mode(Mode::Monitor).is_none());
        assert!(ControlToken::for_mode(Mode::DryRun).is_none());
        assert!(ControlToken::for_mode(Mode::Control).is_some());
    }

    #[test]
    fn writable_backend_takes_once_and_enforces_floor() {
        let (mut w, log) = recording(&["a"], 20.0, false);
        w.set_duty("a", 5.0).unwrap();
        w.set_duty("a", 50.0).unwrap();
        assert_eq!(
            *log.events.lock().unwrap(),
            vec!["take a", "duty a 20.0", "duty a 50.0"]
        );
        w.release_all().unwrap();
        drop(w);
        assert_eq!(log.events.lock().unwrap().last().unwrap(), "auto a");
        // released explicitly: drop did not add a second restore
        assert_eq!(
            log.events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| *e == "auto a")
                .count(),
            1
        );
    }

    #[test]
    fn drop_restores_auto() {
        let (mut w, log) = recording(&["a", "b"], 0.0, false);
        w.set_duty("a", 40.0).unwrap();
        drop(w);
        let ev = log.events.lock().unwrap();
        assert!(ev.contains(&"auto a".to_string()));
        assert!(ev.contains(&"auto b".to_string()));
    }

    #[test]
    fn drop_restores_auto_on_panic() {
        let (w, log) = recording(&["a"], 0.0, false);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut w = w;
            w.set_duty("a", 40.0).unwrap();
            panic!("controller bug");
        }));
        assert!(r.is_err());
        assert_eq!(log.events.lock().unwrap().last().unwrap(), "auto a");
    }

    fn control(text: &str) -> Config {
        Config::parse(&format!("mode = \"control\"\n{text}")).unwrap()
    }

    #[test]
    fn release_all_sends_the_global_form_once() {
        let groups = "[curves.c]\npoints = [{ at = 40, duty = 30 }]\n[sensors.s]\ntype = \"file\"\npath = \"/x\"\n";
        let m = Arc::new(MockRunner::new());
        let cfg = control(&format!("[backend]\ntype = \"ipmi\"\n[fans.z0]\nzone = 0\n[fans.z1]\nzone = 1\n{groups}[groups.a]\nfans = [\"z0\"]\ncurve = \"c\"\ninputs = [{{ sensor = \"s\" }}]\nminDuty = 30\n[groups.b]\nfans = [\"z1\"]\ncurve = \"c\"\ninputs = [{{ sensor = \"s\" }}]\nminDuty = 30\n"));
        let t = ControlToken::for_mode(Mode::Control).unwrap();
        let mut w = WritableBackend::open(&cfg, t, Sysfs::default(), m.clone()).unwrap();
        w.release_all().unwrap();
        assert_eq!(m.calls(), vec!["ipmitool raw 0x30 0x45 0x01 0x02"]);
        drop(w);
        assert_eq!(m.calls().len(), 1, "released: drop adds nothing");

        let m = Arc::new(MockRunner::new());
        let cfg = control(&format!("[backend]\ntype = \"framework-ec\"\n[fans.f0]\nindex = 0\n[fans.f1]\nindex = 1\n[fans.f2]\nindex = 2\n{groups}[groups.a]\nfans = [\"f0\", \"f1\", \"f2\"]\ncurve = \"c\"\ninputs = [{{ sensor = \"s\" }}]\nminDuty = 30\n"));
        let t = ControlToken::for_mode(Mode::Control).unwrap();
        let mut w = WritableBackend::open(&cfg, t, Sysfs::default(), m.clone()).unwrap();
        w.release_all().unwrap();
        assert_eq!(m.calls(), vec!["framework_tool --autofanctrl"]);
        // bare form failing: per-fan forms follow
        let m = Arc::new(MockRunner::new());
        m.on_status(&["framework_tool", "--autofanctrl"], 1);
        let t = ControlToken::for_mode(Mode::Control).unwrap();
        let mut w = WritableBackend::open(&cfg, t, Sysfs::default(), m.clone()).unwrap();
        assert!(w.release_all().is_err());
        assert!(m
            .calls()
            .contains(&"framework_tool --autofanctrl 2".to_string()));
    }

    #[test]
    fn release_all_stops_starting_commands_after_its_budget() {
        let (mut w, log) = recording(&["a", "b", "c", "d"], 0.0, false);
        *log.auto_delay.lock().unwrap() = 0.05;
        super::testing::set_release_budget(&mut w, Duration::from_millis(80));
        let t = Instant::now();
        let e = w.release_all().unwrap_err().to_string();
        assert!(
            t.elapsed() < Duration::from_millis(200),
            "{:?}",
            t.elapsed()
        );
        assert!(e.contains("budget"), "{e}");
        assert_eq!(log.events.lock().unwrap().len(), 2);
    }

    #[test]
    fn open_refuses_none_backend() {
        let cfg = Config::parse("").unwrap();
        let t = ControlToken::for_mode(Mode::Control).unwrap();
        assert!(
            WritableBackend::open(&cfg, t, Sysfs::default(), Arc::new(MockRunner::new())).is_err()
        );
    }

    #[test]
    fn tach_reader_reads_hwmon_ipmi_and_framework() {
        let f = FakeSysfs::new();
        f.hwmon(
            "hwmon2",
            "platform/asus-ec-sensors",
            "asusec",
            &[("fan1_input", "1625")],
        );
        let cfg = Config::parse("[fans.chipset]\nchip = \"asusec\"\ntach = 1\n").unwrap();
        let mut r = TachReader::new(&cfg, f.sysfs(), Arc::new(MockRunner::new()));
        assert_eq!(
            r.read_rpm("chipset").unwrap(),
            vec![("fan1".to_string(), 1625.0)]
        );

        let m = Arc::new(MockRunner::new());
        m.on(&["ipmitool", "sensor", "get"], "Sensor ID              : FAN1 (0x41)\n Sensor Reading        : 1400 (+/- 140) RPM\nSensor ID              : FAN2 (0x42)\n Sensor Reading        : No Reading\n");
        let cfg = Config::parse("[backend]\ntype = \"ipmi\"\n[fans.zone0]\nzone = 0\nrpmSensors = [\"FAN1\", \"FAN2\"]\n").unwrap();
        let mut r = TachReader::new(&cfg, Sysfs::default(), m.clone());
        assert_eq!(
            r.read_rpm("zone0").unwrap(),
            vec![("FAN1".to_string(), 1400.0)]
        );
        assert_eq!(m.calls(), vec!["ipmitool sensor get FAN1 FAN2"]);

        let m = Arc::new(MockRunner::new());
        m.on(
            &["framework_tool", "--thermal"],
            "  APU: 50 C\n  Fan Speed:  1200 RPM\n  Fan Speed:  900 RPM\n",
        );
        let cfg = Config::parse(
            "[backend]\ntype = \"framework-ec\"\n[fans.f0]\nindex = 0\n[fans.f1]\nindex = 1\n",
        )
        .unwrap();
        let mut r = TachReader::new(&cfg, Sysfs::default(), m.clone());
        r.begin_poll();
        assert_eq!(r.read_rpm("f1").unwrap()[0].1, 900.0);
        assert_eq!(r.read_rpm("f0").unwrap()[0].1, 1200.0);
        assert_eq!(m.calls().len(), 1, "one framework_tool call per poll");
        for c in m.calls() {
            assert!(!c.contains("--fanset") && !c.contains("--autofanctrl"));
        }
    }
}
