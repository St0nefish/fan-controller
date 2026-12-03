use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};

use fan_controller::backend::{FanReader, TachReader};
use fan_controller::config::{Config, NvidiaConfig};
use fan_controller::runner::SystemRunner;
use fan_controller::sensors::SensorReader;
use fan_controller::sysfs::Sysfs;
use fan_controller::{daemon, probe};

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
