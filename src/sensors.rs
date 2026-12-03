//! Reads the configured sensors (hwmon, file, nvidia, amdgpu) into values in
//! degrees C or watts. Read-only. Resolved sysfs paths are cached as canonical
//! device paths (never through a `hwmonN` or `cardN` symlink) and re-resolved
//! after a read error: when a device goes away its canonical path disappears,
//! so a reused hwmonN index cannot feed another device's value. A reading
//! that is non-finite or outside the sensor's valid range is a read error.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Result};

use crate::config::{
    Config, GpuMetric, NvidiaConfig, NvidiaSource, SensorConfig, SensorKind, Unit,
};
use crate::nvidia::{self, NvidiaGpu, NvidiaQuery};
use crate::runner::CommandRunner;
use crate::sysfs::{pci_eq, read_number, AmdGpu, HwmonChip, Sysfs};

/// A resolved sysfs file and the factor that converts its value to C or W.
#[derive(Debug, Clone)]
struct Resolved {
    path: PathBuf,
    scale: f64,
}

type NvidiaOpener = Box<dyn FnMut() -> Result<Box<dyn NvidiaQuery>>>;

/// Consecutive failed NVIDIA snapshots before the source is closed and
/// re-opened (NVML re-initialised) on the next poll.
pub const NVIDIA_REOPEN_AFTER: u32 = 3;
/// In `auto`, after falling back to nvidia-smi, try NVML again every this many polls.
pub const NVML_RETRY_POLLS: u64 = 60;

pub struct SensorReader {
    sysfs: Sysfs,
    nvidia_cfg: NvidiaConfig,
    nvidia_open: NvidiaOpener,
    nvidia: Option<Box<dyn NvidiaQuery>>,
    nvidia_errors: u32,
    nvidia_polls: u64,
    cache: BTreeMap<String, Resolved>,
}

impl SensorReader {
    pub fn new(cfg: &Config, sysfs: Sysfs, runner: Arc<dyn CommandRunner>) -> SensorReader {
        let ncfg = cfg.nvidia.clone();
        SensorReader {
            sysfs,
            nvidia_cfg: cfg.nvidia.clone(),
            nvidia_open: Box::new(move || nvidia::open(&ncfg, runner.clone())),
            nvidia: None,
            nvidia_errors: 0,
            nvidia_polls: 0,
            cache: BTreeMap::new(),
        }
    }

    /// Inject an NVIDIA source (tests).
    pub fn with_nvidia(mut self, q: Box<dyn NvidiaQuery>) -> SensorReader {
        self.nvidia = Some(q);
        self
    }

    /// Inject how the NVIDIA source is (re)opened (tests).
    pub fn with_nvidia_opener(mut self, f: NvidiaOpener) -> SensorReader {
        self.nvidia_open = f;
        self
    }

    pub fn nvidia_source(&self) -> Option<&'static str> {
        self.nvidia.as_ref().map(|q| q.source())
    }

    fn nvidia_snapshot(&mut self) -> Result<Vec<NvidiaGpu>> {
        self.nvidia_polls += 1;
        let fell_back = self.nvidia_cfg.source == NvidiaSource::Auto
            && self.nvidia_source() == Some("nvidia-smi");
        if fell_back && self.nvidia_polls.is_multiple_of(NVML_RETRY_POLLS) {
            self.nvidia = None;
        }
        if self.nvidia.is_none() {
            let q = (self.nvidia_open)()?;
            tracing::info!("NVIDIA source: {}", q.source());
            self.nvidia = Some(q);
        }
        let r = self.nvidia.as_mut().unwrap().snapshot();
        match &r {
            Ok(_) => self.nvidia_errors = 0,
            Err(e) => {
                self.nvidia_errors += 1;
                if self.nvidia_errors >= NVIDIA_REOPEN_AFTER {
                    tracing::warn!("NVIDIA source failing ({e:#}); re-opening it");
                    self.nvidia = None;
                    self.nvidia_errors = 0;
                }
            }
        }
        r
    }

    /// Read every configured sensor once.
    pub fn read_all(
        &mut self,
        sensors: &BTreeMap<String, SensorConfig>,
    ) -> BTreeMap<String, Result<f64>> {
        let mut out = BTreeMap::new();
        let needs_nvidia = sensors.values().any(|s| s.kind == SensorKind::Nvidia);
        let snapshot = if needs_nvidia {
            Some(self.nvidia_snapshot().map_err(|e| format!("{e:#}")))
        } else {
            None
        };
        for (name, s) in sensors {
            let v = match s.kind {
                SensorKind::Nvidia => match snapshot.as_ref().unwrap() {
                    Ok(gpus) => read_nvidia(gpus, s),
                    Err(e) => Err(anyhow!("{e}")),
                },
                _ => self.read_sysfs(name, s),
            };
            let (lo, hi) = s.valid_range();
            let v = v.and_then(|x| {
                if !x.is_finite() {
                    Err(anyhow!("non-finite reading"))
                } else if !(lo..=hi).contains(&x) {
                    Err(anyhow!(
                        "reading {x} {} is outside the valid range {lo}..{hi} (validMin/validMax)",
                        s.unit()
                    ))
                } else {
                    Ok(x)
                }
            });
            out.insert(name.clone(), v);
        }
        out
    }

    fn read_sysfs(&mut self, name: &str, s: &SensorConfig) -> Result<f64> {
        let r = match self.cache.get(name) {
            Some(r) => r.clone(),
            None => {
                let r = self.resolve(s)?;
                self.cache.insert(name.to_string(), r.clone());
                r
            }
        };
        match read_number(&r.path) {
            Ok(v) => Ok(v * r.scale),
            Err(e) => {
                self.cache.remove(name);
                Err(e)
            }
        }
    }

    fn resolve(&self, s: &SensorConfig) -> Result<Resolved> {
        match s.kind {
            SensorKind::File => Ok(Resolved {
                path: s
                    .path
                    .clone()
                    .ok_or_else(|| anyhow!("file sensor without path"))?,
                scale: s.scale.unwrap_or(1.0),
            }),
            SensorKind::Hwmon => {
                let chip = self.sysfs.find_chip(
                    s.chip.as_deref().unwrap_or_default(),
                    s.device_path.as_deref(),
                )?;
                let (prefix, unit) = match s.unit() {
                    Unit::Celsius => ("temp", Unit::Celsius),
                    Unit::Watts => ("power", Unit::Watts),
                };
                let ch = match (&s.channel, &s.label) {
                    (Some(c), _) => c.clone(),
                    (None, Some(l)) => chip.channel_by_label(prefix, l)?,
                    (None, None) => return Err(anyhow!("hwmon sensor needs label or channel")),
                };
                Ok(channel_file(&chip, &ch, unit))
            }
            SensorKind::Amdgpu => {
                let gpus = self.sysfs.amdgpus();
                let gpu = select_amdgpu(&gpus, s)?;
                let metric = s
                    .metric
                    .ok_or_else(|| anyhow!("amdgpu sensor needs metric"))?;
                let chip = &gpu.hwmon;
                Ok(match metric {
                    GpuMetric::Power => channel_file(chip, "power1", Unit::Watts),
                    m => {
                        let (label, fallback) = match m {
                            GpuMetric::Edge => ("edge", "temp1"),
                            GpuMetric::Junction => ("junction", "temp2"),
                            _ => ("mem", "temp3"),
                        };
                        let ch = chip
                            .channel_by_label("temp", label)
                            .unwrap_or_else(|_| fallback.to_string());
                        channel_file(chip, &ch, Unit::Celsius)
                    }
                })
            }
            SensorKind::Nvidia => Err(anyhow!("nvidia sensors are not sysfs")),
        }
    }
}

/// The value file for a channel: temperatures in millidegrees (`_input`),
/// power in microwatts (`_average`, else `_input`: newer amdgpu exposes only
/// `power1_input`).
fn channel_file(chip: &HwmonChip, ch: &str, unit: Unit) -> Resolved {
    match unit {
        Unit::Celsius => Resolved {
            path: chip.file(&format!("{ch}_input")),
            scale: 0.001,
        },
        Unit::Watts => {
            let avg = chip.file(&format!("{ch}_average"));
            Resolved {
                path: if avg.exists() {
                    avg
                } else {
                    chip.file(&format!("{ch}_input"))
                },
                scale: 1e-6,
            }
        }
    }
}

pub fn select_amdgpu<'a>(gpus: &'a [AmdGpu], s: &SensorConfig) -> Result<&'a AmdGpu> {
    let found = if let Some(p) = &s.pci_bus_id {
        gpus.iter().find(|g| pci_eq(&g.pci, p))
    } else if let Some(d) = &s.device_path {
        let m: Vec<&AmdGpu> = gpus
            .iter()
            .filter(|g| g.hwmon.device_path.contains(d.as_str()))
            .collect();
        if m.len() > 1 {
            return Err(anyhow!("devicePath {d:?} matches {} amdgpu cards", m.len()));
        }
        m.into_iter().next()
    } else if let Some(i) = s.gpu_index {
        gpus.get(i as usize)
    } else {
        None
    };
    found.ok_or_else(|| {
        anyhow!(
            "no amdgpu card matches (have: {})",
            gpus.iter()
                .map(|g| g.pci.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

fn read_nvidia(gpus: &[NvidiaGpu], s: &SensorConfig) -> Result<f64> {
    let g = nvidia::select(gpus, s)?;
    let v = match s.metric {
        Some(GpuMetric::Power) => g.power_w,
        _ => g.temp_c,
    };
    v.ok_or_else(|| anyhow!("GPU {} reports no value for {:?}", g.pci_bus_id, s.metric))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::MockRunner;
    use crate::sysfs::fake::FakeSysfs;

    struct FakeNv(Vec<NvidiaGpu>);
    impl NvidiaQuery for FakeNv {
        fn source(&self) -> &'static str {
            "fake"
        }
        fn snapshot(&mut self) -> Result<Vec<NvidiaGpu>> {
            Ok(self.0.clone())
        }
    }

    fn cfg(text: &str) -> Config {
        Config::parse(text).unwrap()
    }

    const SENSORS: &str = r#"
[sensors.tctl]
type = "hwmon"
chip = "k10temp"
label = "Tctl"
[sensors.chipset]
type = "hwmon"
chip = "asusec"
label = "Chipset"
[sensors.nvme]
type = "hwmon"
chip = "nvme"
label = "Composite"
devicePath = "nvme0"
[sensors.amd_edge]
type = "amdgpu"
metric = "edge"
pciBusId = "0000:03:00.0"
[sensors.amd_hot]
type = "amdgpu"
metric = "junction"
gpuIndex = 1
[sensors.amd_power]
type = "amdgpu"
metric = "power"
pciBusId = "0000:43:00.0"
[sensors.nv_power]
type = "nvidia"
metric = "power"
pciBusId = "0000:0a:00.0"
[sensors.nv_temp]
type = "nvidia"
metric = "temperature"
gpuIndex = 0
[sensors.f]
type = "file"
path = "PLACEHOLDER"
scale = 0.001
"#;

    fn fake_tree() -> FakeSysfs {
        let f = FakeSysfs::new();
        f.hwmon(
            "hwmon1",
            "pci0000:00/0000:00:18.3",
            "k10temp",
            &[
                ("temp1_input", "78000"),
                ("temp1_label", "Tctl"),
                ("temp3_input", "77000"),
                ("temp3_label", "Tccd1"),
            ],
        );
        f.hwmon(
            "hwmon2",
            "platform/asus-ec-sensors",
            "asusec",
            &[
                ("temp1_input", "58000"),
                ("temp1_label", "Chipset"),
                ("fan1_input", "1625"),
                ("fan1_label", "Chipset"),
            ],
        );
        f.hwmon(
            "hwmon0",
            "pci0000:00/0000:00:01.1/0000:01:00.0/nvme/nvme0",
            "nvme",
            &[("temp1_input", "43850"), ("temp1_label", "Composite")],
        );
        f.hwmon(
            "hwmon9",
            "pci0000:00/0000:00:01.2/0000:02:00.0/nvme/nvme1",
            "nvme",
            &[("temp1_input", "30000"), ("temp1_label", "Composite")],
        );
        f.amdgpu(
            "card0",
            "0000:03:00.0",
            "hwmon5",
            &[
                ("temp1_input", "45000"),
                ("temp1_label", "edge"),
                ("temp2_input", "52000"),
                ("temp2_label", "junction"),
                ("power1_average", "61000000"),
            ],
        );
        // second card: no labels, power only as power1_input
        f.amdgpu(
            "card1",
            "0000:43:00.0",
            "hwmon6",
            &[
                ("temp1_input", "40000"),
                ("temp2_input", "47000"),
                ("power1_input", "250500000"),
            ],
        );
        f
    }

    #[test]
    fn reads_every_sensor_kind() {
        let f = fake_tree();
        let file = f.root().join("x550");
        std::fs::write(&file, "55000\n").unwrap();
        let c = cfg(&SENSORS.replace("PLACEHOLDER", file.to_str().unwrap()));
        let nv = FakeNv(vec![NvidiaGpu {
            index: 0,
            pci_bus_id: "00000000:0A:00.0".into(),
            uuid: "GPU-x".into(),
            name: "RTX".into(),
            temp_c: Some(34.0),
            power_w: Some(30.47),
            util_pct: None,
            fan_pct: None,
        }]);
        let mut r =
            SensorReader::new(&c, f.sysfs(), Arc::new(MockRunner::new())).with_nvidia(Box::new(nv));
        let v = r.read_all(&c.sensors);
        let get = |k: &str| *v[k].as_ref().unwrap();
        assert_eq!(get("tctl"), 78.0);
        assert_eq!(get("chipset"), 58.0);
        assert_eq!(get("nvme"), 43.85);
        assert_eq!(get("amd_edge"), 45.0);
        assert_eq!(get("amd_hot"), 47.0); // card1 by ordinal, unlabelled temp2
        assert_eq!(get("amd_power"), 250.5);
        assert_eq!(get("nv_power"), 30.47);
        assert_eq!(get("nv_temp"), 34.0);
        assert_eq!(get("f"), 55.0);
    }

    #[test]
    fn reresolves_after_hwmon_renumbering() {
        let f = fake_tree();
        let c = cfg("[sensors.tctl]\ntype = \"hwmon\"\nchip = \"k10temp\"\nlabel = \"Tctl\"\n");
        let mut r = SensorReader::new(&c, f.sysfs(), Arc::new(MockRunner::new()));
        assert_eq!(*r.read_all(&c.sensors)["tctl"].as_ref().unwrap(), 78.0);
        // driver reload: hwmon1 disappears, the chip comes back as hwmon11
        std::fs::remove_file(f.root().join("sys/class/hwmon/hwmon1")).unwrap();
        std::fs::remove_dir_all(f.root().join("sys/devices/pci0000:00/0000:00:18.3")).unwrap();
        assert!(r.read_all(&c.sensors)["tctl"].is_err());
        f.hwmon(
            "hwmon11",
            "pci0000:00/0000:00:18.3",
            "k10temp",
            &[("temp1_input", "60000"), ("temp1_label", "Tctl")],
        );
        assert_eq!(*r.read_all(&c.sensors)["tctl"].as_ref().unwrap(), 60.0);
    }

    #[test]
    fn out_of_range_readings_are_errors() {
        let f = FakeSysfs::new();
        f.hwmon(
            "hwmon2",
            "platform/asus-ec-sensors",
            "asusec",
            &[
                ("temp1_input", "-63000"),
                ("temp1_label", "T_Sensor"),
                ("temp2_input", "127000"),
                ("temp2_label", "Floating"),
                ("temp3_input", "58000"),
                ("temp3_label", "Chipset"),
                ("temp4_input", "140000"),
                ("temp4_label", "Hot"),
            ],
        );
        let c = cfg(r#"
[sensors.t]
type = "hwmon"
chip = "asusec"
label = "T_Sensor"
[sensors.floating]
type = "hwmon"
chip = "asusec"
label = "Floating"
[sensors.chipset]
type = "hwmon"
chip = "asusec"
label = "Chipset"
[sensors.hot]
type = "hwmon"
chip = "asusec"
label = "Hot"
validMax = 150
"#);
        let mut r = SensorReader::new(&c, f.sysfs(), Arc::new(MockRunner::new()));
        let v = r.read_all(&c.sensors);
        assert!(v["t"].is_err(), "-63 C: unconnected thermistor");
        assert!(v["floating"].is_err(), "127 C: floating input");
        assert_eq!(*v["chipset"].as_ref().unwrap(), 58.0);
        assert_eq!(*v["hot"].as_ref().unwrap(), 140.0, "validMax raised");
        let w = cfg("[sensors.p]\ntype = \"file\"\nunit = \"watts\"\npath = \"/x\"\n");
        let p = f.root().join("p");
        std::fs::write(&p, "2500").unwrap();
        let mut w2 = w.clone();
        w2.sensors.get_mut("p").unwrap().path = Some(p);
        let mut r = SensorReader::new(&w2, f.sysfs(), Arc::new(MockRunner::new()));
        assert!(r.read_all(&w2.sensors)["p"].is_err(), "2500 W");
    }

    #[test]
    fn cached_path_does_not_follow_a_reused_hwmon_index() {
        let f = fake_tree();
        let c = cfg("[sensors.tctl]\ntype = \"hwmon\"\nchip = \"k10temp\"\nlabel = \"Tctl\"\n");
        let mut r = SensorReader::new(&c, f.sysfs(), Arc::new(MockRunner::new()));
        assert_eq!(*r.read_all(&c.sensors)["tctl"].as_ref().unwrap(), 78.0);
        // k10temp goes away and another device registers as hwmon1 with a
        // temp1_input of its own
        std::fs::remove_file(f.root().join("sys/class/hwmon/hwmon1")).unwrap();
        std::fs::remove_dir_all(f.root().join("sys/devices/pci0000:00/0000:00:18.3")).unwrap();
        f.hwmon(
            "hwmon1",
            "pci0000:00/0000:00:01.3/0000:05:00.0",
            "r8169",
            &[("temp1_input", "30000")],
        );
        assert!(
            r.read_all(&c.sensors)["tctl"].is_err(),
            "not the NIC's 30 C"
        );
    }

    struct Failing;
    impl NvidiaQuery for Failing {
        fn source(&self) -> &'static str {
            "nvml"
        }
        fn snapshot(&mut self) -> Result<Vec<NvidiaGpu>> {
            Err(anyhow!("GPU is lost"))
        }
    }

    #[test]
    fn nvidia_source_is_reopened_after_repeated_errors() {
        let opens = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let o = opens.clone();
        let c = cfg("[sensors.n]\ntype = \"nvidia\"\nmetric = \"power\"\ngpuIndex = 0\n");
        let mut r = SensorReader::new(&c, FakeSysfs::new().sysfs(), Arc::new(MockRunner::new()))
            .with_nvidia_opener(Box::new(move || {
                o.set(o.get() + 1);
                Ok(Box::new(Failing) as Box<dyn NvidiaQuery>)
            }));
        for _ in 0..NVIDIA_REOPEN_AFTER {
            assert!(r.read_all(&c.sensors)["n"].is_err());
        }
        assert_eq!(opens.get(), 1);
        r.read_all(&c.sensors);
        assert_eq!(
            opens.get(),
            2,
            "re-opened after {NVIDIA_REOPEN_AFTER} errors"
        );
    }

    #[test]
    fn auto_retries_nvml_after_falling_back_to_smi() {
        struct Smi;
        impl NvidiaQuery for Smi {
            fn source(&self) -> &'static str {
                "nvidia-smi"
            }
            fn snapshot(&mut self) -> Result<Vec<NvidiaGpu>> {
                Ok(vec![])
            }
        }
        let opens = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let o = opens.clone();
        let c = cfg("[sensors.n]\ntype = \"nvidia\"\nmetric = \"power\"\ngpuIndex = 0\n");
        let mut r = SensorReader::new(&c, FakeSysfs::new().sysfs(), Arc::new(MockRunner::new()))
            .with_nvidia_opener(Box::new(move || {
                o.set(o.get() + 1);
                Ok(Box::new(Smi) as Box<dyn NvidiaQuery>)
            }));
        for _ in 0..NVML_RETRY_POLLS {
            r.read_all(&c.sensors);
        }
        assert_eq!(opens.get(), 2);
    }

    #[test]
    fn missing_values_are_errors_not_zero() {
        let f = FakeSysfs::new();
        let c = cfg("[sensors.n]\ntype = \"nvidia\"\nmetric = \"power\"\ngpuIndex = 0\n[sensors.k]\ntype = \"hwmon\"\nchip = \"k10temp\"\nlabel = \"Tctl\"\n");
        let nv = FakeNv(vec![NvidiaGpu {
            index: 0,
            pci_bus_id: "0000:0a:00.0".into(),
            uuid: String::new(),
            name: String::new(),
            temp_c: Some(30.0),
            power_w: None,
            util_pct: None,
            fan_pct: None,
        }]);
        let mut r =
            SensorReader::new(&c, f.sysfs(), Arc::new(MockRunner::new())).with_nvidia(Box::new(nv));
        let v = r.read_all(&c.sensors);
        assert!(v["n"].is_err());
        assert!(v["k"].is_err());
    }
}
