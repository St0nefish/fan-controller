//! The poll loop, mode gating, failure handling, heartbeat and `restore`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

use crate::backend::{ControlToken, FanReader, TachReader, WritableBackend};
use crate::config::{Config, Mode};
use crate::control::{Decision, Engine, GroupState};
use crate::metrics::{self, FanMetric, GroupMetric, SensorMetric, Snapshot};
use crate::notify;
use crate::runner::CommandRunner;
use crate::sensors::SensorReader;
use crate::sysfs::Sysfs;

/// What the daemon may do to fans. `ReadOnly` holds nothing that can write;
/// `Writable` exists only in control mode (see `ControlToken`).
pub enum Actuator {
    ReadOnly,
    Writable(WritableBackend),
}

impl Actuator {
    pub fn for_config(
        cfg: &Config,
        sysfs: Sysfs,
        runner: Arc<dyn CommandRunner>,
    ) -> Result<Actuator> {
        Ok(match ControlToken::for_mode(cfg.mode) {
            None => Actuator::ReadOnly,
            Some(t) => Actuator::Writable(WritableBackend::open(cfg, t, sysfs, runner)?),
        })
    }
}

/// Consecutive polls with a failed write before writes are suspended.
pub const FAIL_STREAK_LIMIT: u32 = 3;
/// First suspension, seconds; doubles on each further failure, up to `BACKOFF_MAX`.
pub const BACKOFF_BASE: f64 = 60.0;
pub const BACKOFF_MAX: f64 = 3600.0;

pub struct Daemon {
    cfg: Config,
    engine: Engine,
    sensors: SensorReader,
    tach: Box<dyn FanReader>,
    actuator: Actuator,
    fan_group: BTreeMap<String, String>,
    group_state: BTreeMap<String, GroupState>,
    failsafe: u64,
    backend_errors: u64,
    fail_streak: u32,
    backoff_level: u32,
    /// While set and in the future, nothing is written: every group stays on
    /// firmware auto (persistent write failure).
    suspended_until: Option<f64>,
}

pub struct PollResult {
    /// Every hand-back to firmware auto this cycle succeeded (gates the
    /// watchdog ping and READY). A failed duty write whose hand-back succeeded
    /// is counted and logged but leaves this true: the fans are confirmed on
    /// firmware auto, and a restart would only cycle them again.
    pub ok: bool,
    pub snapshot: Snapshot,
}

fn backend_error() -> Decision {
    Decision {
        state: GroupState::BackendError,
        duty: None,
        driver: None,
    }
}

/// Hand `fans` back to firmware auto; false if any hand-back failed.
fn hand_back(w: &mut WritableBackend, fans: &[String], errors: &mut u64) -> bool {
    let mut ok = true;
    for f in fans {
        if let Err(e) = w.set_auto(f) {
            tracing::error!("fan {f}: set_auto failed: {e:#}");
            *errors += 1;
            ok = false;
        }
    }
    ok
}

impl Daemon {
    pub fn new(
        cfg: Config,
        sensors: SensorReader,
        tach: Box<dyn FanReader>,
        actuator: Actuator,
    ) -> Result<Daemon> {
        if matches!(actuator, Actuator::Writable(_)) && cfg.mode != Mode::Control {
            if let Actuator::Writable(w) = actuator {
                w.discard();
            }
            bail!(
                "a writable backend in mode {}: only control mode may write",
                cfg.mode
            );
        }
        let floor = match &actuator {
            Actuator::Writable(w) => w.floor().max(cfg.backend.floor()),
            Actuator::ReadOnly => cfg.backend.floor(),
        };
        let engine = Engine::new(&cfg, floor)?;
        let fan_group = cfg
            .groups
            .iter()
            .flat_map(|(g, gc)| gc.fans.iter().map(move |f| (f.clone(), g.clone())))
            .collect();
        Ok(Daemon {
            cfg,
            engine,
            sensors,
            tach,
            actuator,
            fan_group,
            group_state: BTreeMap::new(),
            failsafe: 0,
            backend_errors: 0,
            fail_streak: 0,
            backoff_level: 0,
            suspended_until: None,
        })
    }

    /// One cycle. `now` is monotonic seconds, `wall` is unix time for metrics.
    pub fn poll(&mut self, now: f64, wall: f64) -> PollResult {
        let readings = self.sensors.read_all(&self.cfg.sensors);
        for (n, r) in &readings {
            if let Err(e) = r {
                tracing::debug!("sensor {n}: {e:#}");
            }
        }
        self.engine.ingest(&readings, now);

        self.tach.begin_poll();
        let mut fans: Vec<FanMetric> = self
            .tach
            .list_fans()
            .into_iter()
            .map(|fan| {
                let rpms = self.tach.read_rpm(&fan).unwrap_or_else(|e| {
                    tracing::debug!("fan {fan} rpm: {e:#}");
                    Vec::new()
                });
                FanMetric {
                    group: self.fan_group.get(&fan).cloned(),
                    fan,
                    rpms,
                    duty: None,
                    applied: false,
                }
            })
            .collect();

        let mut decisions = match self.cfg.mode {
            Mode::Monitor => BTreeMap::new(),
            Mode::DryRun | Mode::Control => self.engine.decide(now),
        };

        let mut ok = true;
        let mut applied: BTreeMap<String, bool> = BTreeMap::new();
        let mut suspended = false;
        if let Actuator::Writable(w) = &mut self.actuator {
            match self.suspended_until {
                Some(t) if now < t => {
                    suspended = true;
                    for (g, d) in decisions.iter_mut() {
                        if d.duty.is_some() {
                            *d = backend_error();
                            self.engine.release_group(g);
                        }
                    }
                }
                Some(_) => {
                    tracing::info!("retrying fan writes after the backoff");
                    self.suspended_until = None;
                }
                None => {}
            }
            // IPMI fan mode is board-wide: if any group must go to firmware
            // auto, all of them do.
            if w.auto_is_global() {
                if let Some(cause) = decisions
                    .values()
                    .find(|d| d.duty.is_none())
                    .map(|d| d.state)
                {
                    for (g, d) in decisions.iter_mut() {
                        if d.duty.is_some() {
                            *d = Decision {
                                state: cause,
                                duty: None,
                                driver: None,
                            };
                            self.engine.release_group(g);
                        }
                    }
                }
            }
            let mut write_failed = false;
            // Set when a board-wide backend fails: nothing more is written this
            // poll and every group is handed back.
            let mut abort_all = false;
            for (g, d) in decisions.iter_mut() {
                let group_fans = self.cfg.groups[g].fans.clone();
                match d.duty {
                    Some(_) if abort_all => {}
                    Some(duty) => {
                        let mut failed = None;
                        for f in &group_fans {
                            if let Err(e) = w.set_duty(f, duty) {
                                failed = Some(format!("{f}: {e:#}"));
                                break;
                            }
                        }
                        match failed {
                            None => {
                                applied.insert(g.clone(), true);
                            }
                            Some(e) => {
                                tracing::error!("group {g}: backend write failed ({e}); handing back to firmware auto");
                                self.backend_errors += 1;
                                write_failed = true;
                                if w.auto_is_global() {
                                    abort_all = true;
                                } else {
                                    ok &= hand_back(w, &group_fans, &mut self.backend_errors);
                                    self.engine.release_group(g);
                                    *d = backend_error();
                                }
                            }
                        }
                    }
                    None => {
                        if group_fans.iter().any(|f| w.needs_auto(f)) {
                            ok &= hand_back(w, &group_fans, &mut self.backend_errors);
                        }
                    }
                }
            }
            if !abort_all && !applied.is_empty() {
                if let Err(e) = w.verify() {
                    tracing::error!("backend check after writing failed: {e:#}");
                    self.backend_errors += 1;
                    write_failed = true;
                    abort_all = true;
                }
            }
            if abort_all {
                tracing::error!("handing every group back to firmware auto");
                if let Err(e) = w.release_all() {
                    tracing::error!("set_auto failed: {e:#}");
                    self.backend_errors += 1;
                    ok = false;
                }
                for (g, d) in decisions.iter_mut() {
                    if d.duty.is_some() {
                        self.engine.release_group(g);
                        *d = backend_error();
                    }
                }
                applied.clear();
            }
            if write_failed {
                self.fail_streak += 1;
                if self.fail_streak >= FAIL_STREAK_LIMIT {
                    let wait =
                        (BACKOFF_BASE * 2f64.powi(self.backoff_level as i32)).min(BACKOFF_MAX);
                    tracing::error!(
                        "fan writes failed on {} consecutive polls; fans stay on firmware auto, next attempt in {wait} s",
                        self.fail_streak
                    );
                    self.suspended_until = Some(now + wait);
                    self.backoff_level = (self.backoff_level + 1).min(16);
                    // one more failure after the pause suspends again at once
                    self.fail_streak = FAIL_STREAK_LIMIT - 1;
                }
            } else if !applied.is_empty() {
                self.fail_streak = 0;
                self.backoff_level = 0;
            }
        }

        for (g, d) in &decisions {
            let prev = self.group_state.insert(g.clone(), d.state);
            if prev != Some(d.state) {
                if d.state.is_failure() {
                    self.failsafe += 1;
                    tracing::warn!(
                        "group {g}: {} -> firmware auto/loss duty ({:?})",
                        d.state.label(),
                        d.duty
                    );
                } else {
                    tracing::info!("group {g}: state {}", d.state.label());
                }
            }
            tracing::debug!(
                "group {g}: {:?} duty {:?} driver {:?}",
                d.state,
                d.duty,
                d.driver
            );
        }
        for f in &mut fans {
            if let Some(g) = &f.group {
                if let Some(d) = decisions.get(g) {
                    f.duty = d.duty;
                    f.applied = applied.get(g).copied().unwrap_or(false);
                }
            }
        }

        let snapshot = Snapshot {
            mode: self.cfg.mode,
            backend: self.cfg.backend.kind.to_string(),
            last_poll_unix: wall,
            sensors: self
                .engine
                .sensors
                .iter()
                .map(|(n, s)| SensorMetric {
                    name: n.clone(),
                    unit: s.unit.to_string(),
                    // a stale sensor exports no value: a flat last-good line
                    // would hide that it is dead
                    raw: s.raw.filter(|_| !self.engine.is_stale(n, now)),
                    smoothed: s.smoothed.filter(|_| !self.engine.is_stale(n, now)),
                    stale: self.engine.is_stale(n, now),
                    age: s.age(now),
                    errors: s.errors,
                })
                .collect(),
            fans,
            groups: decisions
                .iter()
                .map(|(g, d)| GroupMetric {
                    group: g.clone(),
                    state: d.state,
                    duty: d.duty,
                })
                .collect(),
            override_active: self.engine.override_trigger(now).is_some()
                && self.cfg.mode != Mode::Monitor,
            failsafe_activations: self.failsafe,
            backend_errors: self.backend_errors,
            backend_suspended: suspended,
            backend_recoveries: match &self.actuator {
                Actuator::Writable(w) => w.recoveries(),
                Actuator::ReadOnly => 0,
            },
        };
        if let (true, Some(dir)) = (self.cfg.metrics.enable, &self.cfg.metrics.textfile_dir) {
            if let Err(e) =
                metrics::write_atomic(dir, &self.cfg.metrics.file_name, &snapshot.render())
            {
                tracing::warn!("writing metrics: {e:#}");
            }
        }
        PollResult { ok, snapshot }
    }

    /// Hand every configured fan back to firmware auto (control mode only).
    pub fn shutdown(&mut self) -> Result<()> {
        match &mut self.actuator {
            Actuator::Writable(w) => {
                tracing::info!("restoring firmware automatic fan control");
                w.release_all()
            }
            Actuator::ReadOnly => Ok(()),
        }
    }
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

/// Single-writer lock for control mode.
fn acquire_lock(cfg: &Config) -> Result<File> {
    fs::create_dir_all(&cfg.state_dir)
        .with_context(|| format!("creating {}", cfg.state_dir.display()))?;
    let p = cfg.state_dir.join("control.lock");
    let f = File::create(&p).with_context(|| format!("opening {}", p.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!(
                "another fan-controller holds {}; refusing to start a second writer",
                p.display()
            )
        }
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", p.display()))
        }
    }
}

/// `fan-controller run`.
pub fn run(cfg: Config, sysfs: Sysfs, runner: Arc<dyn CommandRunner>) -> Result<()> {
    let term = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, term.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, term.clone())?;

    let _lock = match cfg.mode {
        Mode::Control => Some(acquire_lock(&cfg)?),
        Mode::Monitor | Mode::DryRun => None,
    };
    let interval = Duration::from_secs_f64(cfg.poll_interval);
    if let Some(wd) = notify::watchdog_interval() {
        if wd < interval * 2 {
            tracing::warn!("WatchdogSec ({wd:?}) is under twice pollInterval ({interval:?})");
        }
    }
    tracing::info!(
        "starting: mode={} backend={} sensors={} fans={} groups={}",
        cfg.mode,
        cfg.backend.kind,
        cfg.sensors.len(),
        cfg.fans.len(),
        cfg.groups.len()
    );

    let sensors = SensorReader::new(&cfg, sysfs.clone(), runner.clone());
    let tach = Box::new(TachReader::new(&cfg, sysfs.clone(), runner.clone()));
    let actuator = Actuator::for_config(&cfg, sysfs, runner)?;
    let mut d = Daemon::new(cfg, sensors, tach, actuator)?;

    let start = Instant::now();
    let mut ready = false;
    while !term.load(Ordering::Relaxed) {
        let tick = Instant::now();
        let r = d.poll(start.elapsed().as_secs_f64(), unix_now());
        if r.ok {
            if !ready {
                let _ = notify::notify("READY=1");
                ready = true;
            }
            let _ = notify::notify("WATCHDOG=1");
        }
        while !term.load(Ordering::Relaxed) && tick.elapsed() < interval {
            std::thread::sleep(Duration::from_millis(100).min(interval));
        }
    }
    let _ = notify::notify("STOPPING=1");
    tracing::info!("signal received, shutting down");
    d.shutdown()
}

/// `fan-controller restore`: hand every configured fan back to firmware auto,
/// from a fresh process. A no-op in monitor and dry-run, which never write.
pub fn restore(cfg: &Config, sysfs: Sysfs, runner: Arc<dyn CommandRunner>) -> Result<()> {
    match ControlToken::for_mode(cfg.mode) {
        None => {
            tracing::info!("mode {}: never writes, nothing to restore", cfg.mode);
            Ok(())
        }
        Some(t) => {
            let mut w = WritableBackend::open(cfg, t, sysfs, runner)?;
            let r = w.release_all();
            if r.is_ok() {
                tracing::info!("firmware automatic fan control restored");
            }
            r
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::testing::recording;
    use crate::runner::MockRunner;
    use crate::sysfs::fake::FakeSysfs;
    use std::path::Path;

    struct Files {
        dir: tempfile::TempDir,
    }
    impl Files {
        fn new() -> Files {
            Files {
                dir: tempfile::tempdir().unwrap(),
            }
        }
        fn set(&self, name: &str, v: &str) {
            fs::write(self.dir.path().join(name), v).unwrap();
        }
        fn rm(&self, name: &str) {
            let _ = fs::remove_file(self.dir.path().join(name));
        }
        fn path(&self) -> &Path {
            self.dir.path()
        }
    }

    fn config(files: &Path, mode: &str, backend: &str, extra: &str) -> Config {
        let text = format!(
            r#"
mode = "{mode}"
smoothing = {{ alpha = 1.0 }}
[backend]
type = "{backend}"
[metrics]
textfileDir = "{dir}"
[sensors.cpu]
type = "file"
path = "{dir}/cpu"
[sensors.hdd]
type = "file"
path = "{dir}/hdd"
[curves.c]
points = [{{ at = 40, duty = 30 }}, {{ at = 80, duty = 100 }}]
{extra}
"#,
            dir = files.display()
        );
        Config::parse(&text).unwrap()
    }

    const TWO_GROUPS: &str = r#"
[fans.a]
chip = "nct6798"
pwm = 1
tach = 1
autoEnable = 5
[fans.b]
chip = "nct6798"
pwm = 2
tach = 2
autoEnable = 5
[groups.cpu]
fans = ["a"]
curve = "c"
inputs = [{ sensor = "cpu" }]
maxStepPerPoll = 100
[groups.disks]
fans = ["b"]
curve = "c"
inputs = [{ sensor = "hdd" }]
maxStepPerPoll = 100
"#;

    const IPMI_GROUPS: &str = r#"
[fans.zone0]
zone = 0
rpmSensors = ["FAN1"]
[fans.zone1]
zone = 1
[groups.cpu]
fans = ["zone0"]
curve = "c"
inputs = [{ sensor = "cpu" }]
[groups.disks]
fans = ["zone1"]
curve = "c"
inputs = [{ sensor = "hdd" }]
"#;

    fn daemon_with(
        cfg: Config,
        sysfs: Sysfs,
        runner: Arc<MockRunner>,
        actuator: Actuator,
    ) -> Daemon {
        let sensors = SensorReader::new(&cfg, sysfs.clone(), runner.clone());
        let tach = Box::new(TachReader::new(&cfg, sysfs, runner));
        Daemon::new(cfg, sensors, tach, actuator).unwrap()
    }

    fn fake_nct() -> FakeSysfs {
        let f = FakeSysfs::new();
        f.hwmon(
            "hwmon4",
            "platform/nct6775.656",
            "nct6798",
            &[
                ("pwm1", "100"),
                ("pwm1_enable", "5"),
                ("fan1_input", "800"),
                ("pwm2", "120"),
                ("pwm2_enable", "5"),
                ("fan2_input", "700"),
            ],
        );
        f
    }

    fn read(p: std::path::PathBuf) -> String {
        fs::read_to_string(p).unwrap().trim().to_string()
    }

    #[test]
    fn dry_run_never_writes_hwmon() {
        let files = Files::new();
        files.set("cpu", "75");
        files.set("hdd", "35");
        let f = fake_nct();
        let mut cfg = config(files.path(), "dry-run", "hwmon-pwm", TWO_GROUPS);
        cfg.state_dir = f.root().join("run");
        let runner = Arc::new(MockRunner::new());
        let act = Actuator::for_config(&cfg, f.sysfs(), runner.clone()).unwrap();
        assert!(matches!(act, Actuator::ReadOnly));
        let mut d = daemon_with(cfg, f.sysfs(), runner.clone(), act);
        for t in 0..5 {
            let r = d.poll(t as f64, 0.0);
            assert!(r.ok);
            let fa = r.snapshot.fans.iter().find(|x| x.fan == "a").unwrap();
            assert!(fa.duty.is_some() && !fa.applied);
            assert_eq!(fa.rpms, vec![("fan1".to_string(), 800.0)]);
        }
        d.shutdown().unwrap();
        let hw = f
            .root()
            .join("sys/devices/platform/nct6775.656/hwmon/hwmon4");
        assert_eq!(read(hw.join("pwm1")), "100");
        assert_eq!(read(hw.join("pwm1_enable")), "5");
        assert_eq!(read(hw.join("pwm2_enable")), "5");
        assert!(!f.root().join("run").exists(), "no state written");
        assert!(runner.calls().is_empty());
        let prom = read(files.path().join("fan-controller.prom"));
        assert!(prom.contains("applied=\"false\""));
    }

    #[test]
    fn monitor_and_dry_run_never_call_ipmi_writes() {
        for mode in ["monitor", "dry-run"] {
            let files = Files::new();
            files.set("cpu", "95");
            files.set("hdd", "35");
            let cfg = config(files.path(), mode, "ipmi", IPMI_GROUPS);
            let runner = Arc::new(MockRunner::new());
            let act = Actuator::for_config(&cfg, Sysfs::default(), runner.clone()).unwrap();
            let mut d = daemon_with(cfg.clone(), Sysfs::default(), runner.clone(), act);
            for t in 0..3 {
                d.poll(t as f64, 0.0);
            }
            d.shutdown().unwrap();
            restore(&cfg, Sysfs::default(), runner.clone()).unwrap();
            for c in runner.calls() {
                assert!(
                    c.starts_with("ipmitool sensor get"),
                    "{mode}: unexpected command {c}"
                );
            }
        }
    }

    #[test]
    fn control_applies_curve_and_restores_on_shutdown() {
        let files = Files::new();
        files.set("cpu", "60");
        files.set("hdd", "40");
        let cfg = config(files.path(), "control", "hwmon-pwm", TWO_GROUPS);
        let (w, log) = recording(&["a", "b"], 20.0, false);
        let mut d = daemon_with(
            cfg,
            Sysfs::default(),
            Arc::new(MockRunner::new()),
            Actuator::Writable(w),
        );
        let r = d.poll(0.0, 0.0);
        assert!(r.ok);
        assert_eq!(
            *log.events.lock().unwrap(),
            vec!["take a", "duty a 65.0", "take b", "duty b 30.0"]
        );
        let r = d.poll(1.0, 0.0);
        assert!(r.snapshot.fans.iter().all(|f| f.applied));
        log.events.lock().unwrap().clear();
        d.shutdown().unwrap();
        assert_eq!(*log.events.lock().unwrap(), vec!["auto a", "auto b"]);
    }

    #[test]
    fn sensor_loss_hands_group_back_and_counts_failsafe() {
        let files = Files::new();
        files.set("cpu", "60");
        files.set("hdd", "40");
        let cfg = config(files.path(), "control", "hwmon-pwm", TWO_GROUPS);
        let (w, log) = recording(&["a", "b"], 20.0, false);
        let mut d = daemon_with(
            cfg,
            Sysfs::default(),
            Arc::new(MockRunner::new()),
            Actuator::Writable(w),
        );
        d.poll(0.0, 0.0);
        files.rm("hdd");
        log.events.lock().unwrap().clear();
        let r = d.poll(16.0, 0.0);
        assert!(r.ok);
        assert_eq!(*log.events.lock().unwrap(), vec!["duty a 65.0", "auto b"]);
        assert_eq!(r.snapshot.failsafe_activations, 1);
        let g = r
            .snapshot
            .groups
            .iter()
            .find(|g| g.group == "disks")
            .unwrap();
        assert_eq!((g.state, g.duty), (GroupState::SensorLoss, None));
        // stays auto without re-sending set_auto every poll
        log.events.lock().unwrap().clear();
        d.poll(17.0, 0.0);
        assert_eq!(*log.events.lock().unwrap(), vec!["duty a 65.0"]);
    }

    #[test]
    fn stale_sensor_exports_no_value() {
        let files = Files::new();
        files.set("cpu", "60");
        files.set("hdd", "40");
        let cfg = config(files.path(), "monitor", "none", "");
        let runner = Arc::new(MockRunner::new());
        let mut d = daemon_with(cfg, Sysfs::default(), runner, Actuator::ReadOnly);
        d.poll(0.0, 0.0);
        let prom = read(files.path().join("fan-controller.prom"));
        assert!(prom.contains("fan_controller_sensor_value{sensor=\"hdd\",unit=\"celsius\"} 40"));
        files.rm("hdd");
        d.poll(16.0, 0.0);
        let prom = read(files.path().join("fan-controller.prom"));
        assert!(!prom.contains("sensor_value{sensor=\"hdd\""), "{prom}");
        assert!(
            !prom.contains("sensor_smoothed_value{sensor=\"hdd\""),
            "{prom}"
        );
        assert!(prom.contains("fan_controller_sensor_stale{sensor=\"hdd\"} 1"));
        assert!(prom.contains("sensor_value{sensor=\"cpu\""));
    }

    #[test]
    fn global_auto_backend_releases_every_group() {
        let files = Files::new();
        files.set("cpu", "60");
        files.set("hdd", "40");
        let cfg = config(files.path(), "control", "hwmon-pwm", TWO_GROUPS);
        let (w, log) = recording(&["a", "b"], 20.0, true);
        let mut d = daemon_with(
            cfg,
            Sysfs::default(),
            Arc::new(MockRunner::new()),
            Actuator::Writable(w),
        );
        d.poll(0.0, 0.0);
        files.rm("hdd");
        log.events.lock().unwrap().clear();
        let r = d.poll(16.0, 0.0);
        assert!(r.snapshot.groups.iter().all(|g| g.duty.is_none()));
        let ev = log.events.lock().unwrap().clone();
        assert!(ev.iter().all(|e| e.starts_with("auto")), "{ev:?}");
    }

    fn control_daemon(
        files: &Files,
        extra: &str,
        global: bool,
    ) -> (Daemon, Arc<crate::backend::testing::Log>) {
        let cfg = config(files.path(), "control", "hwmon-pwm", extra);
        let (w, log) = recording(&["a", "b"], 20.0, global);
        let d = daemon_with(
            cfg,
            Sysfs::default(),
            Arc::new(MockRunner::new()),
            Actuator::Writable(w),
        );
        (d, log)
    }

    fn events(log: &crate::backend::testing::Log) -> Vec<String> {
        std::mem::take(&mut *log.events.lock().unwrap())
    }

    #[test]
    fn backend_error_goes_auto_and_pings_only_if_handback_succeeds() {
        let files = Files::new();
        files.set("cpu", "60");
        files.set("hdd", "40");
        let (mut d, log) = control_daemon(&files, TWO_GROUPS, false);
        assert!(d.poll(0.0, 0.0).ok);
        *log.fail_set_duty.lock().unwrap() = true;
        events(&log);
        let r = d.poll(1.0, 0.0);
        assert!(
            r.ok,
            "fans confirmed on firmware auto: watchdog still pinged"
        );
        assert_eq!(r.snapshot.backend_errors, 2);
        assert!(r
            .snapshot
            .groups
            .iter()
            .all(|g| g.state == GroupState::BackendError));
        assert_eq!(events(&log), vec!["fail a", "auto a", "fail b", "auto b"]);
        // hand-back fails too: no watchdog ping, and every failure is counted
        *log.fail_set_auto.lock().unwrap() = true;
        let r = d.poll(2.0, 0.0);
        assert!(
            !r.ok,
            "no watchdog ping when firmware auto is not confirmed"
        );
        assert_eq!(
            r.snapshot.backend_errors, 6,
            "2 write failures + 2 set_auto failures on top of the earlier 2"
        );
    }

    #[test]
    fn leftover_manual_state_is_cleared_when_group_never_gets_a_duty() {
        // A previous run left the fans in manual mode; this run's sensors
        // never read, so no group ever has a duty. The fans must still be
        // handed back once, and then not on every poll.
        let files = Files::new();
        let (mut d, log) = control_daemon(&files, TWO_GROUPS, false);
        let r = d.poll(0.0, 0.0);
        assert!(r.ok);
        assert_eq!(events(&log), vec!["auto a", "auto b"]);
        d.poll(1.0, 0.0);
        d.poll(20.0, 0.0);
        assert!(events(&log).is_empty());
    }

    #[test]
    fn global_write_failure_hands_back_every_group_and_stops_writing() {
        let files = Files::new();
        files.set("cpu", "60");
        files.set("hdd", "40");
        // first group fails: the second is never taken
        let (mut d, log) = control_daemon(&files, TWO_GROUPS, true);
        log.fail_fans.lock().unwrap().insert("a".into());
        let r = d.poll(0.0, 0.0);
        let ev = events(&log);
        assert!(
            !ev.iter()
                .any(|e| e.ends_with(" b") && !e.starts_with("auto")),
            "{ev:?}"
        );
        assert!(ev.contains(&"auto a".to_string()), "{ev:?}");
        assert!(r
            .snapshot
            .groups
            .iter()
            .all(|g| g.state == GroupState::BackendError && g.duty.is_none()));
        assert!(r.snapshot.fans.iter().all(|f| !f.applied));
        assert_eq!(r.snapshot.backend_errors, 1);

        // second group fails after the first was written: the first is not
        // reported as applied, and both are errored
        let (mut d, log) = control_daemon(&files, TWO_GROUPS, true);
        log.fail_fans.lock().unwrap().insert("b".into());
        let r = d.poll(0.0, 0.0);
        assert_eq!(
            events(&log),
            vec!["take a", "duty a 65.0", "take b", "fail b", "auto a"]
        );
        assert!(r
            .snapshot
            .groups
            .iter()
            .all(|g| g.state == GroupState::BackendError));
        assert!(r.snapshot.fans.iter().all(|f| !f.applied));
    }

    #[test]
    fn persistent_write_failure_suspends_writes_with_backoff() {
        let files = Files::new();
        files.set("cpu", "60");
        files.set("hdd", "40");
        let (mut d, log) = control_daemon(&files, TWO_GROUPS, false);
        *log.fail_set_duty.lock().unwrap() = true;
        for t in 0..FAIL_STREAK_LIMIT {
            d.poll(f64::from(t), 0.0);
        }
        events(&log);
        // suspended: nothing taken or written, fans stay auto, watchdog pinged
        for t in [3.0, 10.0, 59.0] {
            let r = d.poll(t, 0.0);
            assert!(r.ok);
            assert!(r.snapshot.backend_suspended);
            assert!(r
                .snapshot
                .groups
                .iter()
                .all(|g| g.state == GroupState::BackendError));
        }
        assert!(events(&log).is_empty());
        // after the backoff it tries once; failing again doubles the pause
        let r = d.poll(63.0, 0.0);
        assert!(!r.snapshot.backend_suspended);
        assert!(events(&log).iter().any(|e| e == "fail a"));
        assert!(d.poll(64.0, 0.0).snapshot.backend_suspended);
        assert!(d.poll(63.0 + 119.0, 0.0).snapshot.backend_suspended);
        // recovery resets
        *log.fail_set_duty.lock().unwrap() = false;
        let r = d.poll(63.0 + 121.0, 0.0);
        assert!(!r.snapshot.backend_suspended);
        assert!(r.snapshot.fans.iter().all(|f| f.applied));
    }

    #[test]
    fn writable_actuator_outside_control_is_refused() {
        let files = Files::new();
        let cfg = config(files.path(), "dry-run", "hwmon-pwm", TWO_GROUPS);
        let (w, log) = recording(&["a", "b"], 20.0, false);
        let runner = Arc::new(MockRunner::new());
        let sensors = SensorReader::new(&cfg, Sysfs::default(), runner.clone());
        let tach = Box::new(TachReader::new(&cfg, Sysfs::default(), runner));
        assert!(Daemon::new(cfg, sensors, tach, Actuator::Writable(w)).is_err());
        assert!(events(&log).is_empty(), "nothing written in dry-run");
    }

    #[test]
    fn ipmi_latch_check_reads_back_every_zone_per_poll() {
        let files = Files::new();
        files.set("cpu", "60");
        files.set("hdd", "40");
        let extra = format!(
            "[backend.ipmi]\nverifyEvery = 2\nmodeSettleSecs = 0\n{}",
            IPMI_GROUPS
                .replace(
                    "inputs = [{ sensor = \"hdd\" }]",
                    "inputs = [{ sensor = \"hdd\" }]\nmaxStepPerPoll = 100"
                )
                .replace(
                    "inputs = [{ sensor = \"cpu\" }]",
                    "inputs = [{ sensor = \"cpu\" }]\nmaxStepPerPoll = 100"
                )
        );
        let cfg = config(files.path(), "control", "ipmi", &extra);
        let m = Arc::new(MockRunner::new());
        // zone 0 latched at 100% (0x64); zone 1 reads what was commanded (30%)
        m.on(
            &["ipmitool", "raw", "0x30", "0x70", "0x66", "0x00", "0x00"],
            " 64\n",
        );
        m.on(
            &["ipmitool", "raw", "0x30", "0x70", "0x66", "0x00", "0x01"],
            " 1e\n",
        );
        let act = Actuator::for_config(&cfg, Sysfs::default(), m.clone()).unwrap();
        let mut d = daemon_with(cfg, Sysfs::default(), m.clone(), act);
        d.poll(0.0, 0.0);
        let reads = |m: &MockRunner| {
            m.calls()
                .into_iter()
                .filter(|c| c.starts_with("ipmitool raw 0x30 0x70 0x66 0x00"))
                .collect::<Vec<_>>()
        };
        assert!(reads(&m).is_empty(), "poll 1 of 2: no read-back");
        m.clear();
        let r = d.poll(1.0, 0.0);
        assert_eq!(
            reads(&m),
            vec![
                "ipmitool raw 0x30 0x70 0x66 0x00 0x00",
                "ipmitool raw 0x30 0x70 0x66 0x00 0x01"
            ]
        );
        assert_eq!(r.snapshot.backend_recoveries, 1);
    }

    #[test]
    fn restore_in_control_mode_sets_auto_and_is_idempotent() {
        let files = Files::new();
        let f = fake_nct();
        let hw = f
            .root()
            .join("sys/devices/platform/nct6775.656/hwmon/hwmon4");
        fs::write(hw.join("pwm1_enable"), "1").unwrap();
        let mut cfg = config(files.path(), "control", "hwmon-pwm", TWO_GROUPS);
        cfg.state_dir = f.root().join("run");
        let runner = Arc::new(MockRunner::new());
        restore(&cfg, f.sysfs(), runner.clone()).unwrap();
        restore(&cfg, f.sysfs(), runner).unwrap();
        assert_eq!(read(hw.join("pwm1_enable")), "5");
        assert_eq!(read(hw.join("pwm2_enable")), "5");
    }

    #[test]
    fn restore_in_monitor_mode_touches_nothing() {
        let files = Files::new();
        let f = fake_nct();
        let hw = f
            .root()
            .join("sys/devices/platform/nct6775.656/hwmon/hwmon4");
        fs::write(hw.join("pwm1_enable"), "1").unwrap();
        let cfg = config(files.path(), "monitor", "hwmon-pwm", TWO_GROUPS);
        restore(&cfg, f.sysfs(), Arc::new(MockRunner::new())).unwrap();
        assert_eq!(read(hw.join("pwm1_enable")), "1");
    }

    #[test]
    fn control_lock_refuses_second_writer() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config {
            state_dir: d.path().to_path_buf(),
            ..Default::default()
        };
        let _a = acquire_lock(&cfg).unwrap();
        assert!(acquire_lock(&cfg).is_err());
    }
}
