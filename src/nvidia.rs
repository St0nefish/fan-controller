//! NVIDIA GPU telemetry. NVML (dlopen of libnvidia-ml, via `nvml-wrapper`) is
//! the primary source; one `nvidia-smi` CSV query per poll is the fallback for
//! when NVML cannot be loaded. Both produce the same `NvidiaGpu` snapshot, so
//! sensor selection is source-independent and tested on fixtures.

use std::ffi::OsStr;
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use nvml_wrapper::Nvml;
use serde::Serialize;

use crate::config::{NvidiaConfig, NvidiaSource, SensorConfig};
use crate::runner::CommandRunner;
use crate::sysfs::pci_eq;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NvidiaGpu {
    pub index: u32,
    pub pci_bus_id: String,
    pub uuid: String,
    pub name: String,
    pub temp_c: Option<f64>,
    pub power_w: Option<f64>,
    pub util_pct: Option<f64>,
    pub fan_pct: Option<f64>,
}

impl NvidiaGpu {
    /// A GPU NVML listed but could not be queried: every value unknown.
    pub fn lost(index: u32) -> NvidiaGpu {
        NvidiaGpu {
            index,
            pci_bus_id: String::new(),
            uuid: String::new(),
            name: String::new(),
            temp_c: None,
            power_w: None,
            util_pct: None,
            fan_pct: None,
        }
    }
}

/// One entry per device index; a device that fails is recorded as `lost`
/// instead of failing the whole snapshot, so the other cards keep reading.
pub fn collect_devices(n: u32, mut device: impl FnMut(u32) -> Result<NvidiaGpu>) -> Vec<NvidiaGpu> {
    (0..n)
        .map(|i| {
            device(i).unwrap_or_else(|e| {
                tracing::warn!("NVIDIA GPU {i}: {e:#}");
                NvidiaGpu::lost(i)
            })
        })
        .collect()
}

pub trait NvidiaQuery {
    /// "nvml" or "nvidia-smi".
    fn source(&self) -> &'static str;
    fn snapshot(&mut self) -> Result<Vec<NvidiaGpu>>;
}

/// Default NVML locations: the loader path, then the NixOS driver path
/// (`hardware.graphics` links the driver's libraries there).
pub const NVML_DEFAULT_PATHS: &[&str] = &[
    "libnvidia-ml.so.1",
    "/run/opengl-driver/lib/libnvidia-ml.so.1",
];

pub struct NvmlQuery {
    nvml: Nvml,
}

impl NvmlQuery {
    pub fn open(library: Option<&str>) -> Result<NvmlQuery> {
        let candidates: Vec<&str> = match library {
            Some(l) => vec![l],
            None => NVML_DEFAULT_PATHS.to_vec(),
        };
        let mut errs = Vec::new();
        for c in candidates {
            match Nvml::builder().lib_path(OsStr::new(c)).init() {
                Ok(nvml) => return Ok(NvmlQuery { nvml }),
                Err(e) => errs.push(format!("{c}: {e}")),
            }
        }
        bail!("NVML init failed ({})", errs.join("; "))
    }
}

impl NvidiaQuery for NvmlQuery {
    fn source(&self) -> &'static str {
        "nvml"
    }

    fn snapshot(&mut self) -> Result<Vec<NvidiaGpu>> {
        let n = self.nvml.device_count()?;
        let nvml = &self.nvml;
        Ok(collect_devices(n, |i| {
            let d = nvml.device_by_index(i)?;
            let pci = d.pci_info().map(|p| p.bus_id).unwrap_or_default();
            Ok(NvidiaGpu {
                index: i,
                pci_bus_id: pci,
                uuid: d.uuid().unwrap_or_default(),
                name: d.name().unwrap_or_default(),
                temp_c: d.temperature(TemperatureSensor::Gpu).ok().map(f64::from),
                // NVML reports milliwatts.
                power_w: d.power_usage().ok().map(|mw| f64::from(mw) / 1000.0),
                util_pct: d.utilization_rates().ok().map(|u| f64::from(u.gpu)),
                fan_pct: d.fan_speed(0).ok().map(f64::from),
            })
        }))
    }
}

pub const SMI_QUERY: &str =
    "--query-gpu=index,pci.bus_id,uuid,temperature.gpu,power.draw,utilization.gpu,fan.speed,name";

pub struct SmiQuery {
    pub runner: Arc<dyn CommandRunner>,
    pub program: String,
}

impl NvidiaQuery for SmiQuery {
    fn source(&self) -> &'static str {
        "nvidia-smi"
    }

    /// nvidia-smi exits non-zero when one GPU cannot be queried but still
    /// prints the others: keep every line that parses.
    fn snapshot(&mut self) -> Result<Vec<NvidiaGpu>> {
        let out = self.runner.run(
            &self.program,
            &[
                SMI_QUERY.to_string(),
                "--format=csv,noheader,nounits".to_string(),
            ],
        )?;
        match parse_smi_csv(&out.stdout) {
            Ok(g) if !g.is_empty() => {
                if out.status != 0 {
                    tracing::warn!(
                        "{} exited {} ({}); using the {} GPU line(s) it printed",
                        self.program,
                        out.status,
                        out.stderr.trim(),
                        g.len()
                    );
                }
                Ok(g)
            }
            r if out.status == 0 => r,
            _ => bail!(
                "{} exited {}: {}",
                self.program,
                out.status,
                out.stderr.trim()
            ),
        }
    }
}

fn opt_num(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok()
}

/// Parse the `SMI_QUERY` CSV (`noheader,nounits`). `[N/A]` fields become None.
/// Lines that do not parse (an error message for one GPU) are skipped; it is
/// an error only if nothing parsed.
pub fn parse_smi_csv(text: &str) -> Result<Vec<NvidiaGpu>> {
    let mut out = Vec::new();
    let mut bad = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let f: Vec<&str> = line.splitn(8, ',').map(str::trim).collect();
        let Some(index) = (f.len() == 8).then(|| f[0].parse::<u32>().ok()).flatten() else {
            bad.push(line);
            continue;
        };
        out.push(NvidiaGpu {
            index,
            pci_bus_id: f[1].to_string(),
            uuid: f[2].to_string(),
            temp_c: opt_num(f[3]),
            power_w: opt_num(f[4]),
            util_pct: opt_num(f[5]),
            fan_pct: opt_num(f[6]),
            name: f[7].to_string(),
        });
    }
    if out.is_empty() && !bad.is_empty() {
        bail!("unexpected nvidia-smi output: {:?}", bad.join("\n"));
    }
    for l in bad {
        tracing::warn!("skipping nvidia-smi line {l:?}");
    }
    Ok(out)
}

/// Open the configured source. In `auto`, NVML failure falls back to nvidia-smi.
pub fn open(cfg: &NvidiaConfig, runner: Arc<dyn CommandRunner>) -> Result<Box<dyn NvidiaQuery>> {
    let smi = || -> Box<dyn NvidiaQuery> {
        Box::new(SmiQuery {
            runner: runner.clone(),
            program: cfg.nvidia_smi.clone(),
        })
    };
    match cfg.source {
        NvidiaSource::NvidiaSmi => Ok(smi()),
        NvidiaSource::Nvml => Ok(Box::new(NvmlQuery::open(cfg.nvml_library.as_deref())?)),
        NvidiaSource::Auto => match NvmlQuery::open(cfg.nvml_library.as_deref()) {
            Ok(q) => Ok(Box::new(q)),
            Err(e) => {
                tracing::warn!("{e:#}; falling back to {}", cfg.nvidia_smi);
                Ok(smi())
            }
        },
    }
}

/// The GPU a sensor selects (by PCI bus id, UUID or index).
pub fn select<'a>(gpus: &'a [NvidiaGpu], s: &SensorConfig) -> Result<&'a NvidiaGpu> {
    let found = if let Some(p) = &s.pci_bus_id {
        gpus.iter().find(|g| pci_eq(&g.pci_bus_id, p))
    } else if let Some(u) = &s.uuid {
        gpus.iter().find(|g| g.uuid.eq_ignore_ascii_case(u))
    } else if let Some(i) = s.gpu_index {
        gpus.iter().find(|g| g.index == i)
    } else {
        None
    };
    found.ok_or_else(|| {
        anyhow!(
            "no NVIDIA GPU matches (have: {})",
            gpus.iter()
                .map(|g| format!("{} {}", g.index, g.pci_bus_id))
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GpuMetric, SensorKind};
    use crate::runner::MockRunner;

    const CSV: &str =
        "0, 00000000:0A:00.0, GPU-aaaa, 34, 30.47, 0, 0, NVIDIA GeForce RTX 3080 Ti\n\
                       1, 00000000:0B:00.0, GPU-bbbb, 41.5, [N/A], 3, [N/A], Some, Odd, Name\n";

    fn sensor() -> SensorConfig {
        toml::from_str::<SensorConfig>("type = \"nvidia\"\nmetric = \"temperature\"").unwrap()
    }

    #[test]
    fn parses_csv_with_na_and_commas_in_name() {
        let g = parse_smi_csv(CSV).unwrap();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].temp_c, Some(34.0));
        assert_eq!(g[0].power_w, Some(30.47));
        assert_eq!(g[1].power_w, None);
        assert_eq!(g[1].fan_pct, None);
        assert_eq!(g[1].name, "Some, Odd, Name");
        assert!(parse_smi_csv("garbage").is_err());
    }

    #[test]
    fn selects_by_pci_uuid_index() {
        let g = parse_smi_csv(CSV).unwrap();
        let mut s = sensor();
        assert_eq!(s.kind, SensorKind::Nvidia);
        assert_eq!(s.metric, Some(GpuMetric::Temperature));
        s.pci_bus_id = Some("0000:0b:00.0".into());
        assert_eq!(select(&g, &s).unwrap().index, 1);
        s.pci_bus_id = None;
        s.uuid = Some("gpu-AAAA".into());
        assert_eq!(select(&g, &s).unwrap().index, 0);
        s.uuid = None;
        s.gpu_index = Some(7);
        assert!(select(&g, &s).is_err());
    }

    #[test]
    fn smi_query_uses_runner() {
        let m = Arc::new(MockRunner::new());
        m.on(&["nvidia-smi"], CSV);
        let mut q = SmiQuery {
            runner: m.clone(),
            program: "nvidia-smi".into(),
        };
        assert_eq!(q.snapshot().unwrap().len(), 2);
        assert!(m.calls()[0].contains("--format=csv,noheader,nounits"));
    }

    #[test]
    fn one_lost_gpu_does_not_fail_the_others() {
        let g = collect_devices(2, |i| {
            if i == 0 {
                Err(anyhow!("GPU is lost"))
            } else {
                Ok(parse_smi_csv(CSV).unwrap().remove(1))
            }
        });
        assert_eq!(g[0], NvidiaGpu::lost(0));
        assert_eq!(g[1].temp_c, Some(41.5));
    }

    #[test]
    fn smi_partial_output_keeps_the_healthy_gpu() {
        let m = Arc::new(MockRunner::new());
        m.on_output(
            &["nvidia-smi"],
            15,
            "0, 00000000:0A:00.0, GPU-aaaa, 34, 30.47, 0, 0, NVIDIA GeForce RTX 3080 Ti\nUnable to determine the device handle for GPU 0000:0B:00.0: Unknown Error\n",
        );
        let mut q = SmiQuery {
            runner: m,
            program: "nvidia-smi".into(),
        };
        let g = q.snapshot().unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].temp_c, Some(34.0));
        // nothing usable and a failure status is an error
        let m = Arc::new(MockRunner::new());
        m.on_output(&["nvidia-smi"], 9, "NVIDIA-SMI has failed\n");
        let mut q = SmiQuery {
            runner: m,
            program: "nvidia-smi".into(),
        };
        assert!(q.snapshot().is_err());
    }

    #[test]
    fn forced_smi_source_never_touches_nvml() {
        let m = Arc::new(MockRunner::new());
        let cfg = NvidiaConfig {
            source: NvidiaSource::NvidiaSmi,
            ..Default::default()
        };
        assert_eq!(open(&cfg, m).unwrap().source(), "nvidia-smi");
    }

    #[test]
    fn nvml_bad_library_errors() {
        assert!(NvmlQuery::open(Some("/nonexistent/libnvidia-ml.so.1")).is_err());
    }
}
