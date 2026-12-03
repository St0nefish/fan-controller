//! `fan-controller probe`: read-only inventory of every sensor and fan the
//! controller can see, with the selectors to put in the config.

use std::fmt::Write as _;
use std::sync::Arc;

use serde::Serialize;

use crate::config::NvidiaConfig;
use crate::nvidia::{self, NvidiaGpu};
use crate::runner::CommandRunner;
use crate::sysfs::{read_number, read_trimmed, HwmonChip, Sysfs};

#[derive(Debug, Serialize)]
pub struct Reading {
    pub channel: String,
    pub label: Option<String>,
    pub value: Option<f64>,
    pub unit: &'static str,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Pwm {
    pub channel: String,
    pub value: Option<u32>,
    pub enable: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct Chip {
    pub hwmon: String,
    pub name: String,
    pub device_path: String,
    pub readings: Vec<Reading>,
    pub pwms: Vec<Pwm>,
}

#[derive(Debug, Serialize)]
pub struct Amdgpu {
    pub pci: String,
    pub card: String,
    pub hwmon: String,
}

#[derive(Debug, Serialize)]
pub struct Nvidia {
    pub source: Option<String>,
    pub gpus: Vec<NvidiaGpu>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CommandProbe {
    pub command: String,
    pub output: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub hwmon: Vec<Chip>,
    pub amdgpu: Vec<Amdgpu>,
    pub nvidia: Option<Nvidia>,
    pub commands: Vec<CommandProbe>,
}

pub struct Options {
    pub nvidia: bool,
    /// Also run `ipmitool sdr type Fan` and `ipmitool sdr type Temperature`.
    pub ipmi: bool,
    /// Also run `framework_tool --thermal`.
    pub framework_tool: bool,
}

fn unit_and_scale(channel: &str) -> (&'static str, f64) {
    let prefix: String = channel
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    match prefix.as_str() {
        "temp" => ("celsius", 0.001),
        "fan" => ("rpm", 1.0),
        "in" => ("volts", 0.001),
        "curr" => ("amps", 0.001),
        "power" => ("watts", 1e-6),
        "energy" => ("joules", 1e-6),
        "freq" => ("hertz", 1.0),
        "humidity" => ("percent", 0.001),
        _ => ("raw", 1.0),
    }
}

fn probe_chip(c: &HwmonChip) -> Chip {
    let readings = c
        .channels()
        .into_iter()
        .map(|ch| {
            let (unit, scale) = unit_and_scale(&ch);
            let avg = c.file(&format!("{ch}_average"));
            let path = if avg.exists() {
                avg
            } else {
                c.file(&format!("{ch}_input"))
            };
            let (value, error) = match read_number(&path) {
                Ok(v) => (Some(v * scale), None),
                Err(e) => (None, Some(format!("{:#}", e.root_cause()))),
            };
            Reading {
                label: c.label(&ch),
                channel: ch,
                value,
                unit,
                error,
            }
        })
        .collect();
    let pwms = c
        .pwms()
        .into_iter()
        .map(|n| Pwm {
            channel: format!("pwm{n}"),
            value: read_trimmed(&c.file(&format!("pwm{n}")))
                .ok()
                .and_then(|s| s.parse().ok()),
            enable: read_trimmed(&c.file(&format!("pwm{n}_enable")))
                .ok()
                .and_then(|s| s.parse().ok()),
        })
        .collect();
    Chip {
        hwmon: c.hwmon.clone(),
        name: c.name.clone(),
        device_path: c.device_path.clone(),
        readings,
        pwms,
    }
}

fn command(runner: &dyn CommandRunner, program: &str, args: &[&str]) -> CommandProbe {
    let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let (output, error) = match runner.run_ok(program, &a) {
        Ok(o) => (Some(o), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    CommandProbe {
        command: format!("{program} {}", args.join(" ")),
        output,
        error,
    }
}

pub fn probe(
    sysfs: &Sysfs,
    runner: Arc<dyn CommandRunner>,
    nv: &NvidiaConfig,
    opts: &Options,
) -> Report {
    let hwmon = sysfs.hwmons().iter().map(probe_chip).collect();
    let amdgpu = sysfs
        .amdgpus()
        .into_iter()
        .map(|g| Amdgpu {
            pci: g.pci,
            card: g.card,
            hwmon: g.hwmon.hwmon,
        })
        .collect();
    let nvidia = opts.nvidia.then(|| match nvidia::open(nv, runner.clone()) {
        Ok(mut q) => {
            let source = Some(q.source().to_string());
            match q.snapshot() {
                Ok(gpus) => Nvidia {
                    source,
                    gpus,
                    error: None,
                },
                Err(e) => Nvidia {
                    source,
                    gpus: Vec::new(),
                    error: Some(format!("{e:#}")),
                },
            }
        }
        Err(e) => Nvidia {
            source: None,
            gpus: Vec::new(),
            error: Some(format!("{e:#}")),
        },
    });
    let mut commands = Vec::new();
    if opts.ipmi {
        commands.push(command(
            runner.as_ref(),
            "ipmitool",
            &["sdr", "type", "Fan"],
        ));
        commands.push(command(
            runner.as_ref(),
            "ipmitool",
            &["sdr", "type", "Temperature"],
        ));
    }
    if opts.framework_tool {
        commands.push(command(runner.as_ref(), "framework_tool", &["--thermal"]));
    }
    Report {
        hwmon,
        amdgpu,
        nvidia,
        commands,
    }
}

fn fmt_opt(v: Option<f64>) -> String {
    v.map(|x| {
        format!("{x:.3}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    })
    .unwrap_or_else(|| "-".into())
}

impl Report {
    pub fn to_text(&self) -> String {
        let mut o = String::new();
        let _ = writeln!(
            o,
            "# hwmon (match by name + devicePath substring, never by hwmonN)"
        );
        for c in &self.hwmon {
            let _ = writeln!(o, "{} name={} device={}", c.hwmon, c.name, c.device_path);
            for r in &c.readings {
                let label = r
                    .label
                    .as_deref()
                    .map(|l| format!(" label={l:?}"))
                    .unwrap_or_default();
                match &r.error {
                    None => {
                        let _ = writeln!(
                            o,
                            "  {:<10}{label} {} {}",
                            r.channel,
                            fmt_opt(r.value),
                            r.unit
                        );
                    }
                    Some(e) => {
                        let _ = writeln!(o, "  {:<10}{label} unreadable: {e}", r.channel);
                    }
                }
            }
            for p in &c.pwms {
                let _ = writeln!(
                    o,
                    "  {:<10} value={} enable={} (pwm-capable; not written by probe)",
                    p.channel,
                    p.value.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                    p.enable
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".into())
                );
            }
        }
        if self.hwmon.iter().all(|c| c.pwms.is_empty()) {
            let _ = writeln!(
                o,
                "  (no pwm-capable hwmon chip: hwmon-pwm backend has nothing to drive)"
            );
        }
        let _ = writeln!(o, "\n# amdgpu (select with pciBusId)");
        if self.amdgpu.is_empty() {
            let _ = writeln!(o, "  none");
        }
        for g in &self.amdgpu {
            let _ = writeln!(o, "  pciBusId={} {} {}", g.pci, g.card, g.hwmon);
        }
        if let Some(n) = &self.nvidia {
            let _ = writeln!(
                o,
                "\n# nvidia (source: {})",
                n.source.as_deref().unwrap_or("unavailable")
            );
            if let Some(e) = &n.error {
                let _ = writeln!(o, "  error: {e}");
            }
            for g in &n.gpus {
                let _ = writeln!(
                    o,
                    "  index={} pciBusId={} uuid={} {:?} temp={}C power={}W util={}% fan={}%",
                    g.index,
                    g.pci_bus_id,
                    g.uuid,
                    g.name,
                    fmt_opt(g.temp_c),
                    fmt_opt(g.power_w),
                    fmt_opt(g.util_pct),
                    fmt_opt(g.fan_pct)
                );
            }
        }
        for c in &self.commands {
            let _ = writeln!(o, "\n# {}", c.command);
            match (&c.output, &c.error) {
                (Some(out), _) => o.push_str(out),
                (None, Some(e)) => {
                    let _ = writeln!(o, "  error: {e}");
                }
                _ => {}
            }
        }
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NvidiaSource;
    use crate::runner::MockRunner;
    use crate::sysfs::fake::FakeSysfs;

    #[test]
    fn probes_fake_tree_read_only() {
        let f = FakeSysfs::new();
        let hw = f.hwmon(
            "hwmon2",
            "platform/asus-ec-sensors",
            "asusec",
            &[
                ("temp1_input", "58000"),
                ("temp1_label", "Chipset"),
                ("fan1_input", "1625"),
                ("fan1_label", "Chipset"),
                ("in0_input", "1100"),
            ],
        );
        f.hwmon(
            "hwmon4",
            "platform/nct6775.656",
            "nct6798",
            &[("pwm2", "153"), ("pwm2_enable", "5"), ("fan2_input", "900")],
        );
        f.amdgpu(
            "card1",
            "0000:03:00.0",
            "hwmon6",
            &[("temp1_input", "40000"), ("power1_average", "61000000")],
        );
        let m = Arc::new(MockRunner::new());
        m.on(
            &["nvidia-smi"],
            "0, 00000000:0A:00.0, GPU-a, 34, 30.47, 0, 0, NVIDIA GeForce RTX 3080 Ti\n",
        );
        let nv = NvidiaConfig {
            source: NvidiaSource::NvidiaSmi,
            ..Default::default()
        };
        let opts = Options {
            nvidia: true,
            ipmi: false,
            framework_tool: true,
        };
        let r = probe(&f.sysfs(), m.clone(), &nv, &opts);
        let asus = r.hwmon.iter().find(|c| c.name == "asusec").unwrap();
        assert_eq!(asus.readings.len(), 3);
        let t = asus.readings.iter().find(|x| x.channel == "temp1").unwrap();
        assert_eq!((t.value, t.label.as_deref()), (Some(58.0), Some("Chipset")));
        let nct = r.hwmon.iter().find(|c| c.name == "nct6798").unwrap();
        assert_eq!(nct.pwms[0].enable, Some(5));
        let amd = r.hwmon.iter().find(|c| c.name == "amdgpu").unwrap();
        assert_eq!(
            amd.readings
                .iter()
                .find(|x| x.channel == "power1")
                .unwrap()
                .value,
            Some(61.0)
        );
        assert_eq!(r.amdgpu[0].pci, "0000:03:00.0");
        assert_eq!(r.nvidia.as_ref().unwrap().gpus[0].power_w, Some(30.47));
        let text = r.to_text();
        assert!(text.contains("label=\"Chipset\" 58 celsius"), "{text}");
        assert!(text.contains("pwm2"));
        assert!(serde_json::to_string(&r)
            .unwrap()
            .contains("\"device_path\""));
        // unchanged and only read commands run
        assert_eq!(
            fs::read_to_string(hw.join("temp1_input")).unwrap().trim(),
            "58000"
        );
        assert_eq!(m.calls().len(), 2);
        assert!(m.calls()[1].ends_with("--thermal"));
    }

    use std::fs;
}
