//! `framework-ec`: Framework EC fans through `framework_tool`.
//!
//! Commands are from framework-system's EXAMPLES.md: `--fansetduty [id] <pct>`,
//! `--autofanctrl [id]`. The EC has no watchdog, so the controller rewrites the
//! duty on every poll and `restore` (ExecStopPost) hands control back. Duty
//! floor is 20%.
//!
//! UNVERIFIED: `framework_tool` output formats (the RPM read path parses
//! `--thermal`), and whether the per-fan `--autofanctrl <id>` form is accepted
//! (on failure `set_auto` falls back to the bare, all-fans form). Tests use a
//! mock runner; no command here has been run against a real EC.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{anyhow, Result};

use super::FanWriter;
use crate::config::{BackendKind, FanConfig, FrameworkEcConfig, FRAMEWORK_EC_MIN_FLOOR};
use crate::runner::CommandRunner;

/// RPM lines of `framework_tool --thermal`, in order, labelled by their prefix.
pub fn parse_thermal_rpms(s: &str) -> Vec<(String, f64)> {
    s.lines()
        .filter(|l| l.contains("RPM"))
        .filter_map(|l| {
            let (label, rest) = l.split_once(':')?;
            let n = rest.split_whitespace().next()?.parse::<f64>().ok()?;
            Some((label.trim().to_string(), n))
        })
        .collect()
}

pub struct FrameworkEcWriter {
    tool: String,
    fans: BTreeMap<String, FanConfig>,
    runner: Arc<dyn CommandRunner>,
    floor: f64,
}

impl FrameworkEcWriter {
    pub(super) fn new(
        c: &FrameworkEcConfig,
        fans: BTreeMap<String, FanConfig>,
        runner: Arc<dyn CommandRunner>,
    ) -> FrameworkEcWriter {
        FrameworkEcWriter {
            tool: c.framework_tool.clone(),
            fans,
            runner,
            floor: c.floor.max(FRAMEWORK_EC_MIN_FLOOR),
        }
    }

    fn index(&self, fan: &str) -> Result<u8> {
        self.fans
            .get(fan)
            .and_then(|f| f.index)
            .ok_or_else(|| anyhow!("fan {fan}: no EC fan index"))
    }
}

impl FanWriter for FrameworkEcWriter {
    fn kind(&self) -> BackendKind {
        BackendKind::FrameworkEc
    }

    fn floor(&self) -> f64 {
        self.floor
    }

    fn take(&mut self, fan: &str) -> Result<()> {
        self.index(fan).map(|_| ())
    }

    fn set_duty(&mut self, fan: &str, duty: f64) -> Result<()> {
        let i = self.index(fan)?;
        let d = duty.clamp(self.floor, 100.0).round() as u8;
        self.runner.run_ok(
            &self.tool,
            &["--fansetduty".into(), i.to_string(), d.to_string()],
        )?;
        Ok(())
    }

    fn set_auto(&mut self, fan: &str) -> Result<()> {
        let i = self.index(fan)?;
        match self
            .runner
            .run_ok(&self.tool, &["--autofanctrl".into(), i.to_string()])
        {
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::warn!(
                    "--autofanctrl {i} failed ({e:#}); trying --autofanctrl for all fans"
                );
                self.runner.run_ok(&self.tool, &["--autofanctrl".into()])?;
                Ok(())
            }
        }
    }

    /// The bare, documented all-fans form: one command for `release_all`.
    fn set_auto_global(&mut self) -> Option<Result<()>> {
        Some(
            self.runner
                .run_ok(&self.tool, &["--autofanctrl".into()])
                .map(|_| ()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::MockRunner;

    fn writer(m: Arc<MockRunner>, floor: f64) -> FrameworkEcWriter {
        let mut fans = BTreeMap::new();
        for i in 0..3u8 {
            fans.insert(
                format!("fan{i}"),
                FanConfig {
                    index: Some(i),
                    ..Default::default()
                },
            );
        }
        FrameworkEcWriter::new(
            &FrameworkEcConfig {
                framework_tool: "framework_tool".into(),
                floor,
            },
            fans,
            m,
        )
    }

    #[test]
    fn duty_and_auto_commands() {
        let m = Arc::new(MockRunner::new());
        let mut w = writer(m.clone(), 0.0);
        assert_eq!(
            w.floor(),
            20.0,
            "configured floor cannot go below the EC floor"
        );
        w.set_duty("fan1", 5.0).unwrap();
        w.set_duty("fan2", 55.4).unwrap();
        w.set_auto("fan1").unwrap();
        assert_eq!(
            m.calls(),
            vec![
                "framework_tool --fansetduty 1 20",
                "framework_tool --fansetduty 2 55",
                "framework_tool --autofanctrl 1",
            ]
        );
    }

    #[test]
    fn set_auto_falls_back_to_all_fans_form() {
        let m = Arc::new(MockRunner::new());
        m.on_status(&["framework_tool", "--autofanctrl", "0"], 2);
        let mut w = writer(m.clone(), 20.0);
        w.set_auto("fan0").unwrap();
        assert_eq!(
            m.calls(),
            vec![
                "framework_tool --autofanctrl 0",
                "framework_tool --autofanctrl"
            ]
        );
    }

    #[test]
    fn unknown_fan_errors_without_running_anything() {
        let m = Arc::new(MockRunner::new());
        let mut w = writer(m.clone(), 20.0);
        assert!(w.set_duty("nope", 50.0).is_err());
        assert!(m.calls().is_empty());
    }

    #[test]
    fn thermal_parser() {
        let s = "  F75303_Local: 43 C\n  APU Fan: 1234 RPM\n  Fan Speed:  0 RPM\n";
        assert_eq!(
            parse_thermal_rpms(s),
            vec![
                ("APU Fan".to_string(), 1234.0),
                ("Fan Speed".to_string(), 0.0)
            ]
        );
    }
}
