//! Read-only sysfs access: hwmon chip discovery and amdgpu card discovery.
//!
//! Chips are matched by their hwmon `name` plus an optional substring of the
//! resolved device path, never by `hwmonN` index (the index is assigned at
//! probe time and changes between boots). All paths go through `Sysfs::root`
//! so tests run against a fake tree in a tempdir.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};

#[derive(Debug, Clone)]
pub struct Sysfs {
    pub root: PathBuf,
}

impl Default for Sysfs {
    fn default() -> Self {
        Sysfs {
            root: PathBuf::from("/"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwmonChip {
    /// `hwmonN` (informational only; never used for matching).
    pub hwmon: String,
    /// Canonical path of the hwmon directory (`.../sys/devices/.../hwmon/hwmonN`),
    /// never the `/sys/class/hwmon/hwmonN` or `drm/cardN` symlink: if the
    /// device goes away this path goes with it, so a cached file path can
    /// never start reading another device that reused the hwmonN index.
    pub dir: PathBuf,
    pub name: String,
    /// Resolved device path, relative to the root (e.g. `/sys/devices/...`).
    pub device_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmdGpu {
    /// PCI address, e.g. `0000:03:00.0`.
    pub pci: String,
    pub card: String,
    pub hwmon: HwmonChip,
}

pub fn read_trimmed(p: &Path) -> Result<String> {
    Ok(fs::read_to_string(p)
        .with_context(|| format!("reading {}", p.display()))?
        .trim()
        .to_string())
}

/// First number in the file (sysfs values; also used by `file` sensors).
pub fn read_number(p: &Path) -> Result<f64> {
    let s = read_trimmed(p)?;
    parse_first_number(&s).ok_or_else(|| anyhow!("{}: no number in {s:?}", p.display()))
}

pub fn parse_first_number(s: &str) -> Option<f64> {
    s.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .find_map(|tok| tok.parse::<f64>().ok())
}

impl Sysfs {
    pub fn new(root: impl Into<PathBuf>) -> Sysfs {
        Sysfs { root: root.into() }
    }

    /// Map an absolute sysfs path onto the root.
    pub fn path(&self, abs: &str) -> PathBuf {
        self.root.join(abs.trim_start_matches('/'))
    }

    fn relative(&self, p: &Path) -> String {
        let root = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        match p.strip_prefix(&root) {
            Ok(r) => format!("/{}", r.display()),
            Err(_) => p.display().to_string(),
        }
    }

    fn chip_at(&self, dir: &Path) -> Option<HwmonChip> {
        let name = read_trimmed(&dir.join("name")).ok()?;
        let canon = fs::canonicalize(dir).ok()?;
        Some(HwmonChip {
            hwmon: dir.file_name()?.to_string_lossy().into_owned(),
            dir: canon.clone(),
            name,
            device_path: self.relative(&canon),
        })
    }

    /// Every hwmon chip, sorted by device path.
    pub fn hwmons(&self) -> Vec<HwmonChip> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(self.path("/sys/class/hwmon")) {
            for ent in rd.flatten() {
                if let Some(c) = self.chip_at(&ent.path()) {
                    out.push(c);
                }
            }
        }
        out.sort_by(|a, b| a.device_path.cmp(&b.device_path));
        out
    }

    /// The single chip with this name (and device-path substring, if given).
    pub fn find_chip(&self, name: &str, device_path: Option<&str>) -> Result<HwmonChip> {
        let matches: Vec<HwmonChip> = self
            .hwmons()
            .into_iter()
            .filter(|c| c.name == name)
            .filter(|c| device_path.is_none_or(|d| c.device_path.contains(d)))
            .collect();
        match matches.len() {
            0 => bail!(
                "no hwmon chip named {name:?}{}",
                device_path
                    .map(|d| format!(" with device path containing {d:?}"))
                    .unwrap_or_default()
            ),
            1 => Ok(matches.into_iter().next().unwrap()),
            _ => bail!(
                "{} hwmon chips named {name:?} match; set devicePath to one of: {}",
                matches.len(),
                matches
                    .iter()
                    .map(|c| c.device_path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// amdgpu cards with a hwmon, sorted by PCI address.
    pub fn amdgpus(&self) -> Vec<AmdGpu> {
        let mut out: Vec<AmdGpu> = Vec::new();
        let Ok(rd) = fs::read_dir(self.path("/sys/class/drm")) else {
            return out;
        };
        for ent in rd.flatten() {
            let card = ent.file_name().to_string_lossy().into_owned();
            if !card.starts_with("card") || card.contains('-') {
                continue;
            }
            let dev = ent.path().join("device");
            let Ok(canon) = fs::canonicalize(&dev) else {
                continue;
            };
            let pci = canon
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Ok(hw) = fs::read_dir(dev.join("hwmon")) else {
                continue;
            };
            for h in hw.flatten() {
                if let Some(chip) = self.chip_at(&h.path()) {
                    if chip.name == "amdgpu" && !out.iter().any(|g| g.pci == pci) {
                        out.push(AmdGpu {
                            pci: pci.clone(),
                            card: card.clone(),
                            hwmon: chip,
                        });
                    }
                }
            }
        }
        out.sort_by(|a, b| a.pci.cmp(&b.pci));
        out
    }
}

impl HwmonChip {
    /// Channel (e.g. `temp3`) whose `<prefix>N_label` equals `label`.
    pub fn channel_by_label(&self, prefix: &str, label: &str) -> Result<String> {
        let mut found = Vec::new();
        for ent in fs::read_dir(&self.dir)?.flatten() {
            let f = ent.file_name().to_string_lossy().into_owned();
            if let Some(ch) = f.strip_suffix("_label") {
                if ch.starts_with(prefix) && ch[prefix.len()..].chars().all(|c| c.is_ascii_digit())
                {
                    if let Ok(l) = read_trimmed(&ent.path()) {
                        if l == label {
                            found.push(ch.to_string());
                        }
                    }
                }
            }
        }
        found.sort();
        match found.len() {
            0 => bail!(
                "{} ({}): no {prefix}*_label {label:?}",
                self.name,
                self.hwmon
            ),
            1 => Ok(found.remove(0)),
            _ => bail!(
                "{} ({}): label {label:?} is ambiguous: {}",
                self.name,
                self.hwmon,
                found.join(", ")
            ),
        }
    }

    pub fn file(&self, f: &str) -> PathBuf {
        self.dir.join(f)
    }

    /// `<channel>_label`, if present.
    pub fn label(&self, channel: &str) -> Option<String> {
        read_trimmed(&self.file(&format!("{channel}_label"))).ok()
    }

    /// Channels with an `_input` (or `_average`) file, sorted naturally.
    pub fn channels(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Ok(rd) = fs::read_dir(&self.dir) {
            for ent in rd.flatten() {
                let f = ent.file_name().to_string_lossy().into_owned();
                let ch = f
                    .strip_suffix("_input")
                    .or_else(|| f.strip_suffix("_average"));
                if let Some(ch) = ch {
                    if !out.iter().any(|c| c == ch) {
                        out.push(ch.to_string());
                    }
                }
            }
        }
        out.sort_by_key(|c| natural_key(c));
        out
    }

    /// pwmN channels present (pwm files are bare `pwmN`).
    pub fn pwms(&self) -> Vec<u32> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(&self.dir) {
            for ent in rd.flatten() {
                let f = ent.file_name().to_string_lossy().into_owned();
                if let Some(n) = f.strip_prefix("pwm").and_then(|n| n.parse::<u32>().ok()) {
                    out.push(n);
                }
            }
        }
        out.sort();
        out
    }
}

pub fn natural_key(s: &str) -> (String, u64) {
    let split = s.find(|c: char| c.is_ascii_digit()).unwrap_or(s.len());
    let (a, b) = s.split_at(split);
    (a.to_string(), b.parse().unwrap_or(0))
}

/// Compare PCI addresses loosely: domain optional, case-insensitive, and the
/// 8-digit domain nvidia-smi prints equals the 4-digit one sysfs uses.
pub fn pci_eq(a: &str, b: &str) -> bool {
    fn parse(s: &str) -> Option<(u32, u32, u32, u32)> {
        let s = s.trim().to_ascii_lowercase();
        let (dom, rest) = match s.matches(':').count() {
            2 => {
                let (d, r) = s.split_once(':')?;
                (u32::from_str_radix(d, 16).ok()?, r.to_string())
            }
            1 => (0, s.clone()),
            _ => return None,
        };
        let (bus, df) = rest.split_once(':')?;
        let (dev, func) = df.split_once('.')?;
        Some((
            dom,
            u32::from_str_radix(bus, 16).ok()?,
            u32::from_str_radix(dev, 16).ok()?,
            u32::from_str_radix(func, 16).ok()?,
        ))
    }
    matches!((parse(a), parse(b)), (Some(x), Some(y)) if x == y)
}

#[cfg(test)]
pub mod fake {
    //! Builders for a fake sysfs tree in a tempdir.
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    pub struct FakeSysfs {
        pub dir: tempfile::TempDir,
    }

    impl Default for FakeSysfs {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FakeSysfs {
        pub fn new() -> FakeSysfs {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir_all(dir.path().join("sys/class/hwmon")).unwrap();
            fs::create_dir_all(dir.path().join("sys/class/drm")).unwrap();
            FakeSysfs { dir }
        }

        pub fn root(&self) -> &Path {
            self.dir.path()
        }

        pub fn sysfs(&self) -> super::Sysfs {
            super::Sysfs::new(self.dir.path())
        }

        /// Create `/sys/devices/<devpath>/hwmon/<hwmon>` with a `name` and the
        /// given files, linked from `/sys/class/hwmon/<hwmon>`.
        pub fn hwmon(
            &self,
            hwmon: &str,
            devpath: &str,
            name: &str,
            files: &[(&str, &str)],
        ) -> PathBuf {
            let real = self
                .root()
                .join("sys/devices")
                .join(devpath)
                .join("hwmon")
                .join(hwmon);
            fs::create_dir_all(&real).unwrap();
            fs::write(real.join("name"), format!("{name}\n")).unwrap();
            for (f, v) in files {
                fs::write(real.join(f), format!("{v}\n")).unwrap();
            }
            symlink(&real, self.root().join("sys/class/hwmon").join(hwmon)).unwrap();
            real
        }

        /// An amdgpu card at PCI address `pci` with an amdgpu hwmon.
        pub fn amdgpu(
            &self,
            card: &str,
            pci: &str,
            hwmon: &str,
            files: &[(&str, &str)],
        ) -> PathBuf {
            let devpath = format!("pci0000:00/0000:00:03.1/{pci}");
            let real = self.hwmon(hwmon, &devpath, "amdgpu", files);
            let dev = self.root().join("sys/devices").join(&devpath);
            let card_dir = self.root().join("sys/class/drm").join(card);
            fs::create_dir_all(&card_dir).unwrap();
            symlink(&dev, card_dir.join("device")).unwrap();
            real
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeSysfs;
    use super::*;

    #[test]
    fn finds_chip_by_name_not_index() {
        let f = FakeSysfs::new();
        f.hwmon(
            "hwmon3",
            "pci0000:00/0000:00:18.3",
            "k10temp",
            &[("temp1_input", "50000"), ("temp1_label", "Tctl")],
        );
        f.hwmon("hwmon0", "platform/asus-ec-sensors", "asusec", &[]);
        let s = f.sysfs();
        let c = s.find_chip("k10temp", None).unwrap();
        assert_eq!(c.hwmon, "hwmon3");
        assert!(c
            .device_path
            .starts_with("/sys/devices/pci0000:00/0000:00:18.3"));
        assert_eq!(c.channel_by_label("temp", "Tctl").unwrap(), "temp1");
        assert!(s.find_chip("nct6775", None).is_err());
    }

    #[test]
    fn ambiguous_chips_need_device_path() {
        let f = FakeSysfs::new();
        f.hwmon(
            "hwmon0",
            "pci0000:00/0000:00:01.1/0000:01:00.0/nvme/nvme0",
            "nvme",
            &[],
        );
        f.hwmon(
            "hwmon5",
            "pci0000:00/0000:00:01.2/0000:02:00.0/nvme/nvme1",
            "nvme",
            &[],
        );
        let s = f.sysfs();
        let err = s.find_chip("nvme", None).unwrap_err().to_string();
        assert!(err.contains("set devicePath"), "{err}");
        assert_eq!(s.find_chip("nvme", Some("nvme1")).unwrap().hwmon, "hwmon5");
    }

    #[test]
    fn discovers_amdgpus_sorted_by_pci() {
        let f = FakeSysfs::new();
        f.amdgpu(
            "card1",
            "0000:43:00.0",
            "hwmon7",
            &[("temp1_input", "40000")],
        );
        f.amdgpu(
            "card0",
            "0000:03:00.0",
            "hwmon6",
            &[("temp1_input", "41000")],
        );
        let g = f.sysfs().amdgpus();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].pci, "0000:03:00.0");
        assert_eq!(g[1].hwmon.hwmon, "hwmon7");
    }

    #[test]
    fn pci_addresses_compare_loosely() {
        assert!(pci_eq("00000000:0A:00.0", "0000:0a:00.0"));
        assert!(pci_eq("0a:00.0", "0000:0a:00.0"));
        assert!(!pci_eq("0000:0b:00.0", "0000:0a:00.0"));
        assert!(!pci_eq("garbage", "0000:0a:00.0"));
    }

    #[test]
    fn first_number_parsing() {
        assert_eq!(parse_first_number("45000\n"), Some(45000.0));
        assert_eq!(parse_first_number("temp: 41.5 C"), Some(41.5));
        assert_eq!(parse_first_number("n/a"), None);
    }
}
