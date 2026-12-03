use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};

use fan_controller::backend::{FanReader, TachReader};
use fan_controller::config::{Config, NvidiaConfig};
use fan_controller::runner::SystemRunner;
use fan_controller::sensors::SensorReader;
use fan_controller::sysfs::Sysfs;
use fan_controller::{daemon, identify, probe};

#[derive(Parser)]
#[command(
    version,
    about = "Config-driven fan controller; any failure ends in firmware auto control"
)]
struct Cli {
    /// Treat this directory as `/` for sysfs reads (testing against a fake tree).
    #[arg(long, global = true, hide = true, default_value = "/")]
    sysfs_root: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the poll loop in the configured mode.
    Run {
        #[arg(long)]
        config: PathBuf,
    },
    /// Read-only inventory of sensors and fans.
    Probe {
        #[arg(long)]
        json: bool,
        /// Skip NVIDIA (NVML / nvidia-smi).
        #[arg(long)]
        no_nvidia: bool,
        /// Also run read-only `ipmitool sdr type Fan|Temperature`.
        #[arg(long)]
        ipmi: bool,
        /// Also run read-only `framework_tool --thermal`.
        #[arg(long)]
        framework_tool: bool,
    },
    /// Hand every configured fan back to firmware auto control (ExecStopPost).
    /// Idempotent; a no-op unless mode is "control".
    Restore {
        #[arg(long)]
        config: PathBuf,
    },
    /// Owner-attended: hold all fans low, ramp ONE fan to 100%, print every RPM, then
    /// restore firmware control. Writes fans even in monitor mode.
    Identify {
        #[arg(long)]
        config: PathBuf,
        /// Fan name (from the config) to ramp.
        #[arg(long)]
        fan: String,
        #[arg(long, default_value_t = 30.0)]
        low: f64,
        #[arg(long, default_value_t = 10)]
        settle_secs: u64,
        #[arg(long, default_value_t = 20)]
        hold_secs: u64,
        /// Restore firmware control if any temperature sensor reaches this (C).
        #[arg(long, default_value_t = 90.0)]
        max_temp: f64,
    },
    /// Validate a config; with --resolve, also read each sensor and fan once.
    CheckConfig {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        resolve: bool,
    },
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    if let Err(e) = real_main() {
        tracing::error!("{e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let cli = Cli::parse();
    let sysfs = Sysfs::new(&cli.sysfs_root);
    let runner = Arc::new(SystemRunner::default());
    match cli.cmd {
        Cmd::Run { config } => daemon::run(Config::load(&config)?, sysfs, runner),
        Cmd::Restore { config } => daemon::restore(&Config::load(&config)?, sysfs, runner),
        Cmd::Probe {
            json,
            no_nvidia,
            ipmi,
            framework_tool,
        } => {
            let opts = probe::Options {
                nvidia: !no_nvidia,
                ipmi,
                framework_tool,
            };
            let r = probe::probe(&sysfs, runner, &NvidiaConfig::default(), &opts);
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print!("{}", r.to_text());
            }
            Ok(())
        }
        Cmd::Identify {
            config,
            fan,
            low,
            settle_secs,
            hold_secs,
            max_temp,
        } => {
            let cfg = Config::load(&config)?;
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())?;
            signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;
            let opts = identify::Options {
                fan: fan.clone(),
                low,
                settle: std::time::Duration::from_secs(settle_secs),
                hold: std::time::Duration::from_secs(hold_secs),
                max_temp,
            };
            let o = identify::run(&cfg, sysfs, runner, &opts, stop)?;
            println!("ramped {fan} to 100% (others held at {low}%); RPM per fan:");
            for (name, base, peak) in &o.rows {
                println!("  {name}: {base:.0} -> peak {peak:.0}");
            }
            match o.aborted {
                Some(why) => anyhow::bail!("aborted: {why} (firmware control restored)"),
                None => println!("firmware automatic control restored"),
            }
            Ok(())
        }
        Cmd::CheckConfig { config, resolve } => {
            let cfg = Config::load(&config)?;
            println!(
                "{}: valid (mode={}, backend={}, {} sensors, {} fans, {} groups)",
                config.display(),
                cfg.mode,
                cfg.backend.kind,
                cfg.sensors.len(),
                cfg.fans.len(),
                cfg.groups.len()
            );
            if resolve {
                let mut ok = true;
                let mut sr = SensorReader::new(&cfg, sysfs.clone(), runner.clone());
                for (name, v) in sr.read_all(&cfg.sensors) {
                    match v {
                        Ok(x) => println!("  sensor {name}: {x:.2} {}", cfg.sensors[&name].unit()),
                        Err(e) => {
                            ok = false;
                            println!("  sensor {name}: ERROR {e:#}");
                        }
                    }
                }
                let mut tach = TachReader::new(&cfg, sysfs, runner);
                tach.begin_poll();
                for fan in tach.list_fans() {
                    match tach.read_rpm(&fan) {
                        Ok(r) if r.is_empty() => println!("  fan {fan}: no RPM source"),
                        Ok(r) => println!("  fan {fan}: {r:?}"),
                        Err(e) => {
                            ok = false;
                            println!("  fan {fan}: ERROR {e:#}");
                        }
                    }
                }
                if !ok {
                    anyhow::bail!("some sensors or fans could not be read");
                }
            }
            Ok(())
        }
    }
}
