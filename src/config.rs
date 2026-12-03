//! TOML configuration: schema, defaults and validation.
//!
//! Keys are camelCase so the NixOS module (`nix/module.nix`) can render its
//! options into this file without renaming. Unknown keys are rejected.

// `!(x > 0.0)` style checks are deliberate: they also reject NaN.
#![allow(clippy::neg_cmp_op_on_partial_ord)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// What the controller is allowed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Read sensors and fans, export metrics. Never writes.
    #[default]
    Monitor,
    /// Also compute and export the duty it would set. Never writes.
    DryRun,
    /// Writes duty to the backend.
    Control,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Mode::Monitor => "monitor",
            Mode::DryRun => "dry-run",
            Mode::Control => "control",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    #[default]
    None,
    HwmonPwm,
    Ipmi,
    FrameworkEc,
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BackendKind::None => "none",
            BackendKind::HwmonPwm => "hwmon-pwm",
            BackendKind::Ipmi => "ipmi",
            BackendKind::FrameworkEc => "framework-ec",
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub mode: Mode,
    /// Seconds between polls.
    #[serde(default = "default_poll_interval")]
    pub poll_interval: f64,
    #[serde(default)]
    pub smoothing: Smoothing,
    #[serde(default)]
    pub backend: BackendConfig,
    #[serde(default)]
    pub sensors: BTreeMap<String, SensorConfig>,
    #[serde(default)]
    pub fans: BTreeMap<String, FanConfig>,
    #[serde(default)]
    pub curves: BTreeMap<String, CurveConfig>,
    #[serde(default)]
    pub groups: BTreeMap<String, GroupConfig>,
    #[serde(default)]
    pub safety: SafetyConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
    #[serde(default)]
    pub nvidia: NvidiaConfig,
    /// Runtime state (control lock, hwmon-pwm original enable values).
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
}

fn default_poll_interval() -> f64 {
    5.0
}
fn default_state_dir() -> PathBuf {
    PathBuf::from("/run/fan-controller")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Smoothing {
    /// EWMA weight of the newest sample, in (0, 1]. 1 disables smoothing.
    #[serde(default = "default_alpha")]
    pub alpha: f64,
}

impl Default for Smoothing {
    fn default() -> Self {
        Smoothing {
            alpha: default_alpha(),
        }
    }
}
fn default_alpha() -> f64 {
    0.3
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackendConfig {
    #[serde(rename = "type", default)]
    pub kind: BackendKind,
    #[serde(default)]
    pub hwmon_pwm: HwmonPwmConfig,
    #[serde(default)]
    pub ipmi: IpmiConfig,
    #[serde(default)]
    pub framework_ec: FrameworkEcConfig,
}

impl BackendConfig {
    /// Lowest duty the backend may be commanded to.
    pub fn floor(&self) -> f64 {
        match self.kind {
            BackendKind::None => 0.0,
            BackendKind::HwmonPwm => self.hwmon_pwm.floor,
            BackendKind::Ipmi => self.ipmi.floor,
            BackendKind::FrameworkEc => self.framework_ec.floor.max(FRAMEWORK_EC_MIN_FLOOR),
        }
    }
}

/// The Framework EC duty floor; configurable upward only.
pub const FRAMEWORK_EC_MIN_FLOOR: f64 = 20.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HwmonPwmConfig {
    /// Lowest duty, percent. Fans can stall below their start duty.
    #[serde(default = "default_hwmon_floor")]
    pub floor: f64,
}
impl Default for HwmonPwmConfig {
    fn default() -> Self {
        HwmonPwmConfig {
            floor: default_hwmon_floor(),
        }
    }
}
fn default_hwmon_floor() -> f64 {
    20.0
}

/// IPMI backend. The default command set is the Supermicro H12-style one the
/// legacy Python IPMI script used; it is UNVERIFIED on any other board.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IpmiConfig {
    #[serde(default = "default_ipmitool")]
    pub ipmitool: String,
    /// Named command set; individual commands below override it.
    #[serde(default)]
    pub profile: IpmiProfile,
    /// Args put the BMC in manual (Full) fan mode.
    pub manual_mode_command: Option<Vec<String>>,
    /// Args return the BMC to automatic fan control.
    pub auto_mode_command: Option<Vec<String>>,
    /// Args set a zone's duty; `{zone}`, `{duty}` and `{duty_hex}` are substituted.
    pub set_duty_command: Option<Vec<String>>,
    /// Args read a zone's duty back (hex byte on stdout); `{zone}` is substituted.
    pub get_duty_command: Option<Vec<String>>,
    /// If set, lower each fan's BMC Lower Critical RPM threshold to this value
    /// before taking control (`sensor thresh <name> lcr <value>`).
    pub lower_critical_rpm: Option<u32>,
    /// Read back the zone duty every N writes; re-take control if the BMC overrode it.
    #[serde(default = "default_verify_every")]
    pub verify_every: u32,
    /// Seconds to wait after a fan mode change.
    #[serde(default = "default_mode_settle")]
    pub mode_settle_secs: f64,
    #[serde(default = "default_ipmi_floor")]
    pub floor: f64,
}
impl Default for IpmiConfig {
    fn default() -> Self {
        IpmiConfig {
            ipmitool: default_ipmitool(),
            profile: IpmiProfile::default(),
            manual_mode_command: None,
            auto_mode_command: None,
            set_duty_command: None,
            get_duty_command: None,
            lower_critical_rpm: None,
            verify_every: default_verify_every(),
            mode_settle_secs: default_mode_settle(),
            floor: default_ipmi_floor(),
        }
    }
}
fn default_ipmitool() -> String {
    "ipmitool".into()
}
fn default_verify_every() -> u32 {
    6
}
fn default_mode_settle() -> f64 {
    3.0
}
fn default_ipmi_floor() -> f64 {
    25.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IpmiProfile {
    /// Supermicro X10/X11/H11/H12-style OEM commands (raw 0x30 0x45 / 0x30 0x70 0x66).
    #[default]
    SupermicroH12,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrameworkEcConfig {
    #[serde(default = "default_framework_tool")]
    pub framework_tool: String,
    /// Percent; values below 20 are raised to the EC floor of 20.
    #[serde(default = "default_framework_floor")]
    pub floor: f64,
}
impl Default for FrameworkEcConfig {
    fn default() -> Self {
        FrameworkEcConfig {
            framework_tool: default_framework_tool(),
            floor: default_framework_floor(),
        }
    }
}
fn default_framework_tool() -> String {
    "framework_tool".into()
}
fn default_framework_floor() -> f64 {
    FRAMEWORK_EC_MIN_FLOOR
}

/// How NVIDIA GPUs are read. NVML (dlopen of libnvidia-ml) is primary; the
/// `nvidia-smi` CSV query is the fallback when NVML cannot be loaded.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NvidiaConfig {
    #[serde(default)]
    pub source: NvidiaSource,
    /// libnvidia-ml to dlopen. Unset tries `libnvidia-ml.so.1` on the loader
    /// path, then `/run/opengl-driver/lib/libnvidia-ml.so.1` (NixOS).
    pub nvml_library: Option<String>,
    #[serde(default = "default_nvidia_smi")]
    pub nvidia_smi: String,
}
impl Default for NvidiaConfig {
    fn default() -> Self {
        NvidiaConfig {
            source: NvidiaSource::default(),
            nvml_library: None,
            nvidia_smi: default_nvidia_smi(),
        }
    }
}
fn default_nvidia_smi() -> String {
    "nvidia-smi".into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NvidiaSource {
    /// NVML, falling back to nvidia-smi if NVML fails to initialise.
    #[default]
    Auto,
    Nvml,
    NvidiaSmi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SensorKind {
    Hwmon,
    File,
    Nvidia,
    Amdgpu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Unit {
    #[default]
    Celsius,
    Watts,
}

impl fmt::Display for Unit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Unit::Celsius => "celsius",
            Unit::Watts => "watts",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GpuMetric {
    /// nvidia: temperature.gpu
    Temperature,
    /// nvidia: power.draw; amdgpu: power1_average (or power1_input)
    Power,
    /// amdgpu temp1 (edge)
    Edge,
    /// amdgpu temp2 (junction / hotspot)
    Junction,
    /// amdgpu temp3 (mem)
    Mem,
}

/// One sensor. Which fields apply depends on `type`; see `validate_sensor`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SensorConfig {
    #[serde(rename = "type")]
    pub kind: SensorKind,
    /// hwmon/file: unit of the value. GPU sensors derive it from `metric`.
    pub unit: Option<Unit>,
    /// hwmon: the chip's `name` (e.g. k10temp, asusec, nvme).
    pub chip: Option<String>,
    /// hwmon: exact `tempN_label` / `powerN_label` to match.
    pub label: Option<String>,
    /// hwmon: explicit channel (e.g. `temp1`, `power1`) for unlabelled chips.
    pub channel: Option<String>,
    /// hwmon/amdgpu: substring of the resolved sysfs device path, to tell apart
    /// chips with the same name (two NVMe drives, two GPUs).
    pub device_path: Option<String>,
    /// file: path to read; the first number in it is used.
    pub path: Option<PathBuf>,
    /// file: multiplier applied to the number read (0.001 for millidegrees).
    pub scale: Option<f64>,
    /// nvidia/amdgpu: which metric.
    pub metric: Option<GpuMetric>,
    /// nvidia/amdgpu: PCI address (e.g. `0000:0a:00.0`). Preferred selector.
    pub pci_bus_id: Option<String>,
    /// nvidia: GPU UUID.
    pub uuid: Option<String>,
    /// nvidia/amdgpu: ordinal (nvidia-smi index; amdgpu by PCI address order).
    /// Unstable across hardware changes; prefer `pciBusId`.
    pub gpu_index: Option<u32>,
    /// Per-sensor EWMA weight; overrides `smoothing.alpha`.
    pub alpha: Option<f64>,
    /// Raw value above which the max-temp override fires. Celsius sensors
    /// default to `safety.maxTempOverride.temp`; watts sensors have none unless set.
    pub override_above: Option<f64>,
    /// Plausible range of a reading; a value outside it is a read error (it
    /// never feeds a curve or the override, and the sensor goes stale).
    /// Defaults: celsius `CELSIUS_VALID`, watts `WATTS_VALID`.
    pub valid_min: Option<f64>,
    pub valid_max: Option<f64>,
}

/// Default plausible range for celsius sensors. Catches unconnected inputs
/// (asusec T_Sensor reads -40/-63 C) and floating Super I/O inputs at the
/// 127/-128 rails. Rationale is OPEN in docs/design.md.
pub const CELSIUS_VALID: (f64, f64) = (-20.0, 125.0);
/// Default plausible range for watts sensors.
pub const WATTS_VALID: (f64, f64) = (0.0, 2000.0);

impl SensorConfig {
    pub fn unit(&self) -> Unit {
        match (self.kind, self.metric) {
            (SensorKind::Nvidia | SensorKind::Amdgpu, Some(GpuMetric::Power)) => Unit::Watts,
            (SensorKind::Nvidia | SensorKind::Amdgpu, _) => Unit::Celsius,
            _ => self.unit.unwrap_or_default(),
        }
    }

    /// Inclusive plausible range of a reading.
    pub fn valid_range(&self) -> (f64, f64) {
        let (lo, hi) = match self.unit() {
            Unit::Celsius => CELSIUS_VALID,
            Unit::Watts => WATTS_VALID,
        };
        (self.valid_min.unwrap_or(lo), self.valid_max.unwrap_or(hi))
    }

    /// Threshold for the max-temp override, if any.
    pub fn override_threshold(&self, safety: &SafetyConfig) -> Option<f64> {
        self.override_above.or(match self.unit() {
            Unit::Celsius => safety.max_temp_override.as_ref().map(|o| o.temp),
            Unit::Watts => None,
        })
    }
}

/// A fan (or fan zone) as the backend addresses it. Fields depend on the backend.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FanConfig {
    /// hwmon chip name holding `pwm`/`tach` (any backend may read a hwmon tach).
    pub chip: Option<String>,
    /// Substring of the hwmon chip's resolved device path.
    pub device_path: Option<String>,
    /// hwmon-pwm: N in `pwmN`.
    pub pwm: Option<u32>,
    /// N in `fanN_input` for the RPM reading.
    pub tach: Option<u32>,
    /// hwmon-pwm: `pwmN_enable` value that means automatic, used by `restore`
    /// when the value recorded at takeover is unavailable. Chip-specific.
    pub auto_enable: Option<u32>,
    /// ipmi: fan zone number.
    pub zone: Option<u8>,
    /// ipmi: BMC fan sensor names in this zone (RPM reads, threshold changes).
    #[serde(default)]
    pub rpm_sensors: Vec<String>,
    /// framework-ec: EC fan index.
    pub index: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CurvePoint {
    /// Input value (degrees C or watts, per the curve's unit).
    pub at: f64,
    /// Duty percent.
    pub duty: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CurveConfig {
    pub points: Vec<CurvePoint>,
    /// Input must fall this far below the value that raised the duty before it drops.
    #[serde(default)]
    pub hysteresis: f64,
    /// Unit of `at`; must match the unit of every sensor the curve is applied to.
    #[serde(default)]
    pub unit: Unit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GroupInput {
    pub sensor: String,
    /// Curve for this input; defaults to the group's `curve`.
    pub curve: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GroupConfig {
    pub fans: Vec<String>,
    pub inputs: Vec<GroupInput>,
    /// Default curve for inputs that name none.
    pub curve: Option<String>,
    #[serde(default = "default_min_duty")]
    pub min_duty: f64,
    #[serde(default = "default_max_duty")]
    pub max_duty: f64,
    /// Largest decrease per poll, percentage points.
    #[serde(default = "default_max_step")]
    pub max_step_per_poll: f64,
    /// Largest increase per poll; unset means unlimited. The override ignores it.
    pub max_step_up_per_poll: Option<f64>,
    /// Duty assumed when control is (re)taken, so the rate limit ramps down from
    /// it. Defaults to `maxDuty`.
    pub initial_duty: Option<f64>,
}
fn default_min_duty() -> f64 {
    30.0
}
fn default_max_duty() -> f64 {
    100.0
}
fn default_max_step() -> f64 {
    10.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SafetyConfig {
    /// Any sensor over its threshold forces every group to this duty.
    #[serde(default = "default_override")]
    pub max_temp_override: Option<MaxTempOverride>,
    #[serde(default)]
    pub sensor_loss: SensorLossConfig,
    /// Only "auto" is accepted: every failure ends in firmware automatic control.
    #[serde(default)]
    pub fail_safe: FailSafe,
}
impl Default for SafetyConfig {
    fn default() -> Self {
        SafetyConfig {
            max_temp_override: default_override(),
            sensor_loss: SensorLossConfig::default(),
            fail_safe: FailSafe::Auto,
        }
    }
}
fn default_override() -> Option<MaxTempOverride> {
    Some(MaxTempOverride {
        temp: 90.0,
        duty: 100.0,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MaxTempOverride {
    pub temp: f64,
    pub duty: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailSafe {
    #[default]
    Auto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SensorLossConfig {
    /// Seconds without a valid reading before a sensor counts as failed.
    #[serde(default = "default_stale_after")]
    pub stale_after: f64,
    /// "auto" (firmware control for the group) or "duty:N".
    #[serde(default = "default_loss_action")]
    pub action: String,
}
impl Default for SensorLossConfig {
    fn default() -> Self {
        SensorLossConfig {
            stale_after: default_stale_after(),
            action: default_loss_action(),
        }
    }
}
fn default_stale_after() -> f64 {
    15.0
}
fn default_loss_action() -> String {
    "auto".into()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LossAction {
    Auto,
    Duty(f64),
}

impl SensorLossConfig {
    pub fn parsed_action(&self) -> Result<LossAction> {
        let a = self.action.trim();
        if a == "auto" {
            return Ok(LossAction::Auto);
        }
        if let Some(n) = a.strip_prefix("duty:") {
            let d: f64 = n
                .trim()
                .parse()
                .with_context(|| format!("safety.sensorLoss.action {a:?}: bad duty"))?;
            return Ok(LossAction::Duty(d));
        }
        anyhow::bail!("safety.sensorLoss.action must be \"auto\" or \"duty:N\", got {a:?}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetricsConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Directory for the Prometheus textfile.
    #[serde(default = "default_textfile_dir")]
    pub textfile_dir: Option<PathBuf>,
    #[serde(default = "default_textfile_name")]
    pub file_name: String,
}
impl Default for MetricsConfig {
    fn default() -> Self {
        MetricsConfig {
            enable: true,
            textfile_dir: default_textfile_dir(),
            file_name: default_textfile_name(),
        }
    }
}
fn default_true() -> bool {
    true
}
fn default_textfile_dir() -> Option<PathBuf> {
    Some(PathBuf::from("/var/lib/node_exporter/textfile"))
}
fn default_textfile_name() -> String {
    "fan-controller.prom".into()
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let cfg = Config::parse(&text).with_context(|| format!("config {}", path.display()))?;
        Ok(cfg)
    }

    /// Parse and validate.
    pub fn parse(text: &str) -> Result<Config> {
        let cfg: Config = toml::from_str(text)?;
        let errs = cfg.validate();
        if !errs.is_empty() {
            anyhow::bail!("invalid config:\n  - {}", errs.join("\n  - "));
        }
        Ok(cfg)
    }

    /// Fans that belong to a group, i.e. the only fans ever written.
    pub fn controlled_fans(&self) -> BTreeSet<String> {
        self.groups
            .values()
            .flat_map(|g| g.fans.iter().cloned())
            .collect()
    }

    /// All problems found; empty means valid.
    pub fn validate(&self) -> Vec<String> {
        let mut e = Vec::new();
        if !(self.poll_interval.is_finite() && self.poll_interval >= 0.5) {
            e.push(format!(
                "pollInterval must be >= 0.5 s, got {}",
                self.poll_interval
            ));
        }
        if !(self.smoothing.alpha > 0.0 && self.smoothing.alpha <= 1.0) {
            e.push(format!(
                "smoothing.alpha must be in (0, 1], got {}",
                self.smoothing.alpha
            ));
        }
        for (name, s) in &self.sensors {
            validate_sensor(name, s, &mut e);
        }
        for (name, c) in &self.curves {
            validate_curve(name, c, &mut e);
        }
        let floor = self.backend.floor();
        self.validate_backend(&mut e);
        for (name, f) in &self.fans {
            if f.pwm.is_some() && f.chip.is_none() {
                e.push(format!("fans.{name}: pwm needs chip"));
            }
            if f.tach.is_some() && f.chip.is_none() {
                e.push(format!("fans.{name}: tach needs chip"));
            }
            if f.device_path.is_some() && f.chip.is_none() {
                e.push(format!("fans.{name}: devicePath needs chip"));
            }
            let allowed: &[&str] = match self.backend.kind {
                BackendKind::None => &["chip", "devicePath", "tach"],
                BackendKind::HwmonPwm => &["chip", "devicePath", "pwm", "tach", "autoEnable"],
                BackendKind::Ipmi => &["chip", "devicePath", "tach", "zone", "rpmSensors"],
                BackendKind::FrameworkEc => &["chip", "devicePath", "tach", "index"],
            };
            for (field, set) in [
                ("pwm", f.pwm.is_some()),
                ("autoEnable", f.auto_enable.is_some()),
                ("zone", f.zone.is_some()),
                ("rpmSensors", !f.rpm_sensors.is_empty()),
                ("index", f.index.is_some()),
            ] {
                if set && !allowed.contains(&field) {
                    e.push(format!(
                        "fans.{name}: {field} does not apply to the {} backend",
                        self.backend.kind
                    ));
                }
            }
            if f.auto_enable == Some(1) {
                e.push(format!(
                    "fans.{name}: autoEnable must not be 1: pwmN_enable = 1 is manual mode, so a restore would leave the fan at its last manual duty"
                ));
            }
        }

        let mut writers: BTreeMap<String, String> = BTreeMap::new();
        // (fan, actuator key, hwmon devicePath); a missing devicePath matches
        // any, and two that contain one another may name the same chip.
        let mut actuators: Vec<(String, String, Option<String>)> = Vec::new();
        for (gname, g) in &self.groups {
            let p = format!("groups.{gname}");
            if g.fans.is_empty() {
                e.push(format!("{p}: fans is empty"));
            }
            if g.inputs.is_empty() {
                e.push(format!("{p}: inputs is empty"));
            }
            for fan in &g.fans {
                match self.fans.get(fan) {
                    None => e.push(format!("{p}: unknown fan {fan:?}")),
                    Some(f) => {
                        match writers.insert(fan.clone(), gname.clone()) {
                            Some(prev) if prev == *gname => {
                                e.push(format!("{p}: fan {fan:?} is listed twice"))
                            }
                            Some(prev) => e.push(format!(
                                "fan {fan:?} is written by two groups ({prev}, {gname})"
                            )),
                            None => {}
                        }
                        match self.actuator_key(f) {
                            Ok(key) => {
                                let dp = match self.backend.kind {
                                    BackendKind::HwmonPwm => f.device_path.clone(),
                                    _ => None,
                                };
                                for (other, k2, dp2) in &actuators {
                                    let overlap = match (&dp, dp2) {
                                        (Some(a), Some(b)) => {
                                            a.contains(b.as_str()) || b.contains(a.as_str())
                                        }
                                        _ => true,
                                    };
                                    if other != fan && *k2 == key && overlap {
                                        e.push(format!(
                                            "fans {other:?} and {fan:?} may drive the same actuator ({key}): duplicate writers"
                                        ));
                                    }
                                }
                                actuators.push((fan.clone(), key, dp));
                            }
                            Err(msg) => e.push(format!("fans.{fan}: {msg}")),
                        }
                    }
                }
            }
            if let Some(c) = &g.curve {
                if !self.curves.contains_key(c) {
                    e.push(format!("{p}: unknown curve {c:?}"));
                }
            }
            for inp in &g.inputs {
                let sensor = self.sensors.get(&inp.sensor);
                if sensor.is_none() {
                    e.push(format!("{p}: unknown sensor {:?}", inp.sensor));
                }
                match inp.curve.as_ref().or(g.curve.as_ref()) {
                    None => e.push(format!(
                        "{p}: input {:?} has no curve and the group has no default curve",
                        inp.sensor
                    )),
                    Some(c) => match self.curves.get(c) {
                        None => e.push(format!("{p}: unknown curve {c:?}")),
                        Some(curve) => {
                            if let Some(s) = sensor {
                                if s.unit() != curve.unit {
                                    e.push(format!(
                                        "{p}: sensor {:?} is in {} but curve {c:?} is in {}",
                                        inp.sensor,
                                        s.unit(),
                                        curve.unit
                                    ));
                                }
                            }
                        }
                    },
                }
            }
            if !(0.0..=100.0).contains(&g.min_duty) || !(0.0..=100.0).contains(&g.max_duty) {
                e.push(format!("{p}: minDuty/maxDuty must be within 0..100"));
            }
            if g.min_duty > g.max_duty {
                e.push(format!(
                    "{p}: minDuty {} > maxDuty {}",
                    g.min_duty, g.max_duty
                ));
            }
            if g.min_duty < floor {
                e.push(format!(
                    "{p}: minDuty {} is below the {} backend floor {}",
                    g.min_duty, self.backend.kind, floor
                ));
            }
            if !(g.max_step_per_poll > 0.0 && g.max_step_per_poll.is_finite()) {
                e.push(format!("{p}: maxStepPerPoll must be finite and > 0"));
            }
            if let Some(up) = g.max_step_up_per_poll {
                if !(up > 0.0 && up.is_finite()) {
                    e.push(format!("{p}: maxStepUpPerPoll must be finite and > 0"));
                }
            }
            if let Some(i) = g.initial_duty {
                if !(i >= g.min_duty && i <= 100.0) {
                    e.push(format!("{p}: initialDuty must be within minDuty..100"));
                }
            }
        }

        if let Some(o) = &self.safety.max_temp_override {
            if !o.temp.is_finite() {
                e.push("safety.maxTempOverride.temp must be finite".into());
            }
            if !(o.duty >= floor && o.duty <= 100.0) {
                e.push(format!(
                    "safety.maxTempOverride.duty must be within {floor}..100"
                ));
            }
        }
        let st = self.safety.sensor_loss.stale_after;
        if !(st > 0.0 && st.is_finite()) {
            e.push("safety.sensorLoss.staleAfter must be finite and > 0".into());
        }
        match self.safety.sensor_loss.parsed_action() {
            Ok(LossAction::Duty(d)) if !(d >= floor && d <= 100.0) => e.push(format!(
                "safety.sensorLoss.action duty must be within {floor}..100"
            )),
            Ok(_) => {}
            Err(err) => e.push(err.to_string()),
        }

        match self.mode {
            Mode::Control if self.backend.kind == BackendKind::None => {
                e.push("mode \"control\" needs a backend other than \"none\"".into())
            }
            Mode::Control | Mode::DryRun if self.groups.is_empty() => e.push(format!(
                "mode {:?} needs at least one group",
                self.mode.to_string()
            )),
            _ => {}
        }
        e
    }

    fn validate_backend(&self, e: &mut Vec<String>) {
        let b = &self.backend;
        match b.kind {
            BackendKind::HwmonPwm => {
                if !(0.0..=100.0).contains(&b.hwmon_pwm.floor) {
                    e.push("backend.hwmonPwm.floor must be within 0..100".into());
                }
            }
            BackendKind::Ipmi => {
                let i = &b.ipmi;
                if !(0.0..=100.0).contains(&i.floor) {
                    e.push("backend.ipmi.floor must be within 0..100".into());
                }
                if i.verify_every == 0 {
                    e.push("backend.ipmi.verifyEvery must be >= 1".into());
                }
                if !(i.mode_settle_secs >= 0.0 && i.mode_settle_secs <= 30.0) {
                    e.push("backend.ipmi.modeSettleSecs must be within 0..30".into());
                }
                for (n, c) in [
                    ("manualModeCommand", &i.manual_mode_command),
                    ("autoModeCommand", &i.auto_mode_command),
                    ("setDutyCommand", &i.set_duty_command),
                    ("getDutyCommand", &i.get_duty_command),
                ] {
                    if matches!(c, Some(v) if v.is_empty()) {
                        e.push(format!("backend.ipmi.{n} must not be empty"));
                    }
                }
            }
            BackendKind::FrameworkEc => {
                if !(0.0..=100.0).contains(&b.framework_ec.floor) {
                    e.push("backend.frameworkEc.floor must be within 0..100".into());
                }
            }
            BackendKind::None => {}
        }
    }

    /// Identity of the physical thing a fan writes, for duplicate-writer checks;
    /// also checks the fan has the fields its backend needs to be written.
    fn actuator_key(&self, f: &FanConfig) -> Result<String, String> {
        match self.backend.kind {
            BackendKind::None => Ok(format!("none:{}", fan_identity(f))),
            BackendKind::HwmonPwm => match (&f.chip, f.pwm) {
                _ if f.auto_enable.is_none() => Err(
                    "hwmon-pwm fans in a group need autoEnable (the chip's automatic pwmN_enable value, used if the value recorded at takeover is lost)"
                        .into(),
                ),
                (Some(chip), Some(pwm)) => Ok(format!("hwmon:{chip}:pwm{pwm}")),
                _ => Err("hwmon-pwm fans in a group need chip and pwm".into()),
            },
            BackendKind::Ipmi => f
                .zone
                .map(|z| format!("ipmi:zone{z}"))
                .ok_or_else(|| "ipmi fans in a group need zone".into()),
            BackendKind::FrameworkEc => f
                .index
                .map(|i| format!("ec:fan{i}"))
                .ok_or_else(|| "framework-ec fans in a group need index".into()),
        }
    }
}

fn fan_identity(f: &FanConfig) -> String {
    format!(
        "{}:{}:{:?}:{:?}:{:?}:{:?}",
        f.chip.as_deref().unwrap_or(""),
        f.device_path.as_deref().unwrap_or(""),
        f.pwm,
        f.tach,
        f.zone,
        f.index
    )
}

fn validate_sensor(name: &str, s: &SensorConfig, e: &mut Vec<String>) {
    let p = format!("sensors.{name}");
    let mut allowed: Vec<&str> = vec!["alpha", "overrideAbove", "validMin", "validMax"];
    match s.kind {
        SensorKind::Hwmon => {
            allowed.extend(["unit", "chip", "label", "channel", "devicePath"]);
            if s.chip.is_none() {
                e.push(format!("{p}: hwmon sensors need chip"));
            }
            if s.label.is_some() == s.channel.is_some() {
                e.push(format!(
                    "{p}: hwmon sensors need exactly one of label, channel"
                ));
            }
            if let Some(ch) = &s.channel {
                let prefix = match s.unit() {
                    Unit::Celsius => "temp",
                    Unit::Watts => "power",
                };
                let ok = ch
                    .strip_prefix(prefix)
                    .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
                if !ok {
                    e.push(format!("{p}: channel must look like {prefix}N, got {ch:?}"));
                }
            }
        }
        SensorKind::File => {
            allowed.extend(["unit", "path", "scale"]);
            if s.path.is_none() {
                e.push(format!("{p}: file sensors need path"));
            }
            if matches!(s.scale, Some(x) if !(x.is_finite() && x != 0.0)) {
                e.push(format!("{p}: scale must be finite and non-zero"));
            }
        }
        SensorKind::Nvidia => {
            allowed.extend(["metric", "pciBusId", "uuid", "gpuIndex"]);
            match s.metric {
                Some(GpuMetric::Temperature | GpuMetric::Power) => {}
                Some(m) => e.push(format!(
                    "{p}: nvidia metric must be temperature or power, got {m:?}"
                )),
                None => e.push(format!("{p}: nvidia sensors need metric")),
            }
            let n = [
                s.pci_bus_id.is_some(),
                s.uuid.is_some(),
                s.gpu_index.is_some(),
            ]
            .iter()
            .filter(|x| **x)
            .count();
            if n != 1 {
                e.push(format!(
                    "{p}: nvidia sensors need exactly one of pciBusId, uuid, gpuIndex"
                ));
            }
        }
        SensorKind::Amdgpu => {
            allowed.extend(["metric", "pciBusId", "gpuIndex", "devicePath"]);
            match s.metric {
                Some(GpuMetric::Temperature) => e.push(format!(
                    "{p}: amdgpu metric must be edge, junction, mem or power"
                )),
                Some(_) => {}
                None => e.push(format!("{p}: amdgpu sensors need metric")),
            }
            let n = [
                s.pci_bus_id.is_some(),
                s.gpu_index.is_some(),
                s.device_path.is_some(),
            ]
            .iter()
            .filter(|x| **x)
            .count();
            if n != 1 {
                e.push(format!(
                    "{p}: amdgpu sensors need exactly one of pciBusId, devicePath, gpuIndex"
                ));
            }
        }
    }
    let present = [
        ("unit", s.unit.is_some()),
        ("chip", s.chip.is_some()),
        ("label", s.label.is_some()),
        ("channel", s.channel.is_some()),
        ("devicePath", s.device_path.is_some()),
        ("path", s.path.is_some()),
        ("scale", s.scale.is_some()),
        ("metric", s.metric.is_some()),
        ("pciBusId", s.pci_bus_id.is_some()),
        ("uuid", s.uuid.is_some()),
        ("gpuIndex", s.gpu_index.is_some()),
    ];
    for (field, set) in present {
        if set && !allowed.contains(&field) {
            e.push(format!(
                "{p}: {field} does not apply to {:?} sensors",
                s.kind
            ));
        }
    }
    if let Some(a) = s.alpha {
        if !(a > 0.0 && a <= 1.0) {
            e.push(format!("{p}: alpha must be in (0, 1]"));
        }
    }
    if matches!(s.override_above, Some(x) if !x.is_finite()) {
        e.push(format!("{p}: overrideAbove must be finite"));
    }
    for (field, v) in [("validMin", s.valid_min), ("validMax", s.valid_max)] {
        if matches!(v, Some(x) if !x.is_finite()) {
            e.push(format!("{p}: {field} must be finite"));
        }
    }
    let (lo, hi) = s.valid_range();
    if !(lo < hi) {
        e.push(format!("{p}: validMin {lo} must be below validMax {hi}"));
    }
}

fn validate_curve(name: &str, c: &CurveConfig, e: &mut Vec<String>) {
    let p = format!("curves.{name}");
    if c.points.is_empty() {
        e.push(format!("{p}: needs at least one point"));
    }
    for w in c.points.windows(2) {
        if !(w[1].at > w[0].at) {
            e.push(format!(
                "{p}: points must be strictly increasing in `at` ({} then {})",
                w[0].at, w[1].at
            ));
        }
        if w[1].duty < w[0].duty {
            e.push(format!(
                "{p}: duty must not decrease as the input rises ({} then {})",
                w[0].duty, w[1].duty
            ));
        }
    }
    for pt in &c.points {
        if !(pt.at.is_finite() && (0.0..=100.0).contains(&pt.duty)) {
            e.push(format!(
                "{p}: point duty must be within 0..100 and at finite"
            ));
        }
    }
    if !(c.hysteresis >= 0.0 && c.hysteresis.is_finite()) {
        e.push(format!("{p}: hysteresis must be >= 0"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
mode = "control"
pollInterval = 5
[backend]
type = "hwmon-pwm"
[sensors.cpu]
type = "hwmon"
chip = "k10temp"
label = "Tctl"
[sensors.gpu_power]
type = "nvidia"
metric = "power"
pciBusId = "00000000:0A:00.0"
[fans.front]
chip = "nct6798"
pwm = 2
tach = 2
autoEnable = 5
[curves.cpu]
points = [{ at = 40, duty = 30 }, { at = 80, duty = 100 }]
hysteresis = 3
[curves.gpu_w]
unit = "watts"
points = [{ at = 100, duty = 30 }, { at = 350, duty = 100 }]
[groups.case]
fans = ["front"]
curve = "cpu"
inputs = [{ sensor = "cpu" }, { sensor = "gpu_power", curve = "gpu_w" }]
"#;

    #[test]
    fn parses_good_config() {
        let c = Config::parse(GOOD).unwrap();
        assert_eq!(c.mode, Mode::Control);
        assert_eq!(c.sensors["gpu_power"].unit(), Unit::Watts);
        assert_eq!(c.groups["case"].min_duty, 30.0);
        assert_eq!(
            c.safety.sensor_loss.parsed_action().unwrap(),
            LossAction::Auto
        );
        assert_eq!(c.controlled_fans().len(), 1);
    }

    #[test]
    fn defaults_are_monitor_and_auto() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.mode, Mode::Monitor);
        assert_eq!(c.backend.kind, BackendKind::None);
        assert_eq!(c.safety.fail_safe, FailSafe::Auto);
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(Config::parse("bogus = 1").is_err());
        assert!(Config::parse("[safety]\nfailSafe = \"duty:50\"").is_err());
    }

    fn errs(text: &str) -> String {
        let c: Config = toml::from_str(text).unwrap();
        c.validate().join("\n")
    }

    #[test]
    fn rejects_unknown_refs() {
        let t = GOOD.replace("sensor = \"cpu\"", "sensor = \"cpux\"");
        assert!(errs(&t).contains("unknown sensor \"cpux\""));
        let t = GOOD.replace("curve = \"gpu_w\"", "curve = \"nope\"");
        assert!(errs(&t).contains("unknown curve \"nope\""));
        let t = GOOD.replace("fans = [\"front\"]", "fans = [\"rear\"]");
        assert!(errs(&t).contains("unknown fan \"rear\""));
    }

    #[test]
    fn rejects_non_increasing_curve() {
        let t = GOOD.replace("{ at = 80, duty = 100 }", "{ at = 40, duty = 100 }");
        assert!(errs(&t).contains("strictly increasing"));
        let t = GOOD.replace("{ at = 80, duty = 100 }", "{ at = 80, duty = 10 }");
        assert!(errs(&t).contains("must not decrease"));
    }

    #[test]
    fn rejects_min_duty_below_floor() {
        let t = GOOD.replace("inputs = [", "minDuty = 10\ninputs = [");
        assert!(errs(&t).contains("below the hwmon-pwm backend floor"));
        let fw = GOOD
            .replace(
                "type = \"hwmon-pwm\"",
                "type = \"framework-ec\"\n[backend.frameworkEc]\nfloor = 5",
            )
            .replace("pwm = 2", "index = 0")
            .replace("chip = \"nct6798\"", "chip = \"cros_ec\"")
            .replace("inputs = [", "minDuty = 15\ninputs = [");
        assert!(errs(&fw).contains("framework-ec backend floor 20"));
    }

    #[test]
    fn rejects_duplicate_writers() {
        let t = format!(
            "{GOOD}\n[fans.front2]\nchip = \"nct6798\"\npwm = 2\nautoEnable = 5\n[groups.other]\nfans = [\"front2\", \"front\"]\ncurve = \"cpu\"\ninputs = [{{ sensor = \"cpu\" }}]\n"
        );
        let e = errs(&t);
        assert!(e.contains("written by two groups"), "{e}");
        assert!(e.contains("drive the same actuator"), "{e}");
    }

    #[test]
    fn rejects_auto_enable_manual() {
        let t = GOOD.replace("autoEnable = 5", "autoEnable = 1");
        assert!(
            errs(&t).contains("autoEnable must not be 1"),
            "{}",
            errs(&t)
        );
    }

    #[test]
    fn rejects_unit_mismatch() {
        let t = GOOD.replace("curve = \"gpu_w\"", "curve = \"cpu\"");
        assert!(errs(&t).contains("is in watts but curve \"cpu\" is in celsius"));
    }

    #[test]
    fn rejects_control_on_none_backend() {
        let t = GOOD.replace("type = \"hwmon-pwm\"", "type = \"none\"");
        assert!(errs(&t).contains("needs a backend other than"));
    }

    #[test]
    fn rejects_bad_sensor_shapes() {
        let t = GOOD.replace("label = \"Tctl\"", "label = \"Tctl\"\npath = \"/x\"");
        assert!(errs(&t).contains("path does not apply"));
        let t = GOOD.replace(
            "pciBusId = \"00000000:0A:00.0\"",
            "gpuIndex = 0\nuuid = \"GPU-1\"",
        );
        assert!(errs(&t).contains("exactly one of pciBusId"));
        let t = GOOD.replace("metric = \"power\"", "metric = \"edge\"");
        assert!(errs(&t).contains("nvidia metric must be"));
    }

    #[test]
    fn rejects_non_finite_values() {
        for (from, to, msg) in [
            (
                "pollInterval = 5",
                "pollInterval = 5\n[safety]\nmaxTempOverride = { temp = nan, duty = 100 }",
                "maxTempOverride.temp must be finite",
            ),
            (
                "pollInterval = 5",
                "pollInterval = 5\n[safety]\nsensorLoss = { staleAfter = inf }",
                "staleAfter must be finite",
            ),
            (
                "label = \"Tctl\"",
                "label = \"Tctl\"\noverrideAbove = nan",
                "overrideAbove must be finite",
            ),
            (
                "label = \"Tctl\"",
                "label = \"Tctl\"\nvalidMax = inf",
                "validMax must be finite",
            ),
            (
                "inputs = [",
                "initialDuty = nan\ninputs = [",
                "initialDuty must be within",
            ),
            (
                "inputs = [",
                "maxStepPerPoll = inf\ninputs = [",
                "maxStepPerPoll must be finite",
            ),
            (
                "inputs = [",
                "maxStepUpPerPoll = inf\ninputs = [",
                "maxStepUpPerPoll must be finite",
            ),
        ] {
            let t = GOOD.replacen(from, to, 1);
            assert!(errs(&t).contains(msg), "{msg}: {}", errs(&t));
        }
        let t = GOOD.replace(
            "type = \"hwmon-pwm\"",
            "type = \"framework-ec\"\n[backend.frameworkEc]\nfloor = nan",
        );
        assert!(errs(&t).contains("frameworkEc.floor must be within"));
    }

    #[test]
    fn rejects_fan_fields_for_other_backends() {
        let t = GOOD.replace("autoEnable = 5", "autoEnable = 5\nzone = 0\nindex = 1");
        let e = errs(&t);
        assert!(
            e.contains("fans.front: zone does not apply to the hwmon-pwm backend"),
            "{e}"
        );
        assert!(e.contains("fans.front: index does not apply"), "{e}");
        let t = format!("{GOOD}\n[fans.x]\ndevicePath = \"nvme0\"\n");
        assert!(errs(&t).contains("fans.x: devicePath needs chip"));
    }

    #[test]
    fn duplicate_writer_with_and_without_device_path() {
        let t = format!(
            "{GOOD}\n[fans.front2]\nchip = \"nct6798\"\ndevicePath = \"nct6775.656\"\npwm = 2\nautoEnable = 5\n[groups.other]\nfans = [\"front2\"]\ncurve = \"cpu\"\ninputs = [{{ sensor = \"cpu\" }}]\n"
        );
        assert!(
            errs(&t).contains("may drive the same actuator"),
            "{}",
            errs(&t)
        );
        // two distinct chips of the same name, told apart by devicePath, are fine
        let t = GOOD.replace(
            "chip = \"nct6798\"",
            "chip = \"nct6798\"\ndevicePath = \"nct6775.656\"",
        );
        let t = format!(
            "{t}\n[fans.front2]\nchip = \"nct6798\"\ndevicePath = \"nct6775.2592\"\npwm = 2\nautoEnable = 5\n[groups.other]\nfans = [\"front2\"]\ncurve = \"cpu\"\ninputs = [{{ sensor = \"cpu\" }}]\n"
        );
        assert!(!errs(&t).contains("same actuator"), "{}", errs(&t));
    }

    #[test]
    fn same_fan_twice_in_a_group_is_named_as_such() {
        let t = GOOD.replace("fans = [\"front\"]", "fans = [\"front\", \"front\"]");
        let e = errs(&t);
        assert!(
            e.contains("groups.case: fan \"front\" is listed twice"),
            "{e}"
        );
        assert!(!e.contains("two groups"), "{e}");
    }

    #[test]
    fn sensor_valid_range_defaults_and_overrides() {
        let c = Config::parse(GOOD).unwrap();
        assert_eq!(c.sensors["cpu"].valid_range(), CELSIUS_VALID);
        assert_eq!(c.sensors["gpu_power"].valid_range(), WATTS_VALID);
        let t = GOOD.replace(
            "label = \"Tctl\"",
            "label = \"Tctl\"\nvalidMin = 10\nvalidMax = 5",
        );
        assert!(errs(&t).contains("validMin 10 must be below validMax 5"));
    }

    #[test]
    fn loss_action_parsing() {
        let mut s = SensorLossConfig {
            action: "duty:70".into(),
            ..Default::default()
        };
        assert_eq!(s.parsed_action().unwrap(), LossAction::Duty(70.0));
        s.action = "off".into();
        assert!(s.parsed_action().is_err());
    }
}
