#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-systemd-oomd: userspace OOM daemon pressure model.
//!
//! - PSI (Pressure Stall Information) parser for
//!   `/proc/pressure/{cpu,io,memory}` — `some`/`full` lines with
//!   avg10/avg60/avg300/total.
//! - cgroup v2 `memory.pressure` + `memory.current`/`memory.max`
//!   readers under `/sys/fs/cgroup`.
//! - `systemd-oomd` ManagedOOM* properties via `systemctl show`.
//! - Kill-candidate selection: highest `memory.current` leaf cgroup
//!   under pressure.
//!
//! Env: `SIGMAOS_CGROUP_ROOT`, `SIGMAOS_PROC_PRESSURE`, `SIGMAOS_SYSTEMCTL`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

fn cgroup_root() -> PathBuf {
    std::env::var("SIGMAOS_CGROUP_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/sys/fs/cgroup"))
}

fn proc_pressure_dir() -> PathBuf {
    std::env::var("SIGMAOS_PROC_PRESSURE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/proc/pressure"))
}

fn systemctl_bin() -> String {
    std::env::var("SIGMAOS_SYSTEMCTL").unwrap_or_else(|_| "systemctl".into())
}

/// One PSI line: `some avg10=… avg60=… avg300=… total=…`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PsiLine {
    /// Percentage of time some tasks stalled (avg10).
    pub some_avg10: f64,
    /// avg60 for some.
    pub some_avg60: f64,
    /// avg300 for some.
    pub some_avg300: f64,
    /// Total stall microseconds (some).
    pub some_total: u64,
    /// avg10 for full.
    pub full_avg10: f64,
    /// avg60 for full.
    pub full_avg60: f64,
    /// avg300 for full.
    pub full_avg300: f64,
    /// Total stall microseconds (full).
    pub full_total: u64,
}

impl PsiLine {
    /// Parse a `some`/`full` pair of lines.
    pub fn from_lines(some: &str, full: &str) -> Option<Self> {
        let sp = parse_psi_line(some)?;
        let fp = parse_psi_line(full)?;
        Some(Self {
            some_avg10: sp.avg10,
            some_avg60: sp.avg60,
            some_avg300: sp.avg300,
            some_total: sp.total,
            full_avg10: fp.avg10,
            full_avg60: fp.avg60,
            full_avg300: fp.avg300,
            full_total: fp.total,
        })
    }
    /// Combined some+full avg10 (full ⊆ some; some is the broader signal).
    pub fn pressure_avg10(&self) -> f64 {
        self.some_avg10.max(self.full_avg10)
    }
}

struct PsiParts {
    avg10: f64,
    avg60: f64,
    avg300: f64,
    total: u64,
}

fn parse_psi_line(line: &str) -> Option<PsiParts> {
    let mut p = PsiParts {
        avg10: 0.0,
        avg60: 0.0,
        avg300: 0.0,
        total: 0,
    };
    for tok in line.split_whitespace().skip(1) {
        let (k, v) = tok.split_once('=')?;
        match k {
            "avg10" => p.avg10 = v.parse().ok()?,
            "avg60" => p.avg60 = v.parse().ok()?,
            "avg300" => p.avg300 = v.parse().ok()?,
            "total" => p.total = v.parse().ok()?,
            _ => {}
        }
    }
    Some(p)
}

/// Parse a `/proc/pressure/<res>` file (two lines: some, full).
pub fn parse_pressure(text: &str) -> Option<PsiLine> {
    let mut lines = text.lines();
    let some = lines.next()?;
    let full = lines.next()?;
    if !some.starts_with("some") || !full.starts_with("full") {
        return None;
    }
    PsiLine::from_lines(some, full)
}

/// Load pressure for a resource (`memory`, `cpu`, `io`).
pub fn load_pressure(resource: &str) -> io::Result<Option<PsiLine>> {
    let path = proc_pressure_dir().join(resource);
    match fs::read_to_string(&path) {
        Ok(t) => Ok(parse_pressure(&t)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// cgroup memory usage at a path (bytes); `memory.max` may be "max".
#[derive(Debug, Clone)]
pub struct CgroupMemory {
    /// Current usage bytes.
    pub current: u64,
    /// Peak usage bytes (0 if unreadable).
    pub peak: u64,
    /// Limit bytes (u64::MAX if "max").
    pub max: u64,
    /// PSI some/full avg10 for this cgroup.
    pub psi: Option<PsiLine>,
}

impl CgroupMemory {
    /// Usage fraction 0.0–1.0 (1.0 if unlimited).
    pub fn usage_frac(&self) -> f64 {
        if self.max == u64::MAX || self.max == 0 {
            0.0
        } else {
            (self.current as f64 / self.max as f64).min(1.0)
        }
    }
}

/// Read cgroup memory files for a cgroup path (absolute or relative to root).
pub fn cgroup_memory(path: &str) -> io::Result<CgroupMemory> {
    let base = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        cgroup_root().join(path.trim_start_matches('/'))
    };
    let read_u64 = |name: &str| -> io::Result<u64> {
        fs::read_to_string(base.join(name))
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", base.join(name).display())))?
            .trim()
            .parse::<u64>()
            .map_err(|e| io::Error::other(format!("{name}: {e}")))
    };
    let current = read_u64("memory.current")?;
    let peak = read_u64("memory.peak").unwrap_or(0);
    let max = match fs::read_to_string(base.join("memory.max")) {
        Ok(t) => match t.trim() {
            "max" => u64::MAX,
            v => v.parse().unwrap_or(u64::MAX),
        },
        Err(_) => u64::MAX,
    };
    let psi = match fs::read_to_string(base.join("memory.pressure")) {
        Ok(t) => parse_pressure(&t),
        Err(_) => None,
    };
    Ok(CgroupMemory {
        current,
        peak,
        max,
        psi,
    })
}

/// A kill candidate: cgroup under memory pressure.
#[derive(Debug, Clone)]
pub struct KillCandidate {
    /// Cgroup path (absolute).
    pub path: PathBuf,
    /// memory.current bytes.
    pub current: u64,
    /// PSI some avg10 for the cgroup.
    pub psi_avg10: f64,
    /// Combined score = psi_avg10 * log2(current).
    pub score: f64,
}

/// Score a cgroup: pressure × size. Higher = better kill candidate.
pub fn candidate_score(current: u64, psi_avg10: f64) -> f64 {
    psi_avg10 * ((current as f64) / (1u64 << 20) as f64).ln_1p()
}

/// Find memory-pressure kill candidates among cgroup children.
/// `parent` is a cgroup dir (absolute); scans its immediate subdirs plus
/// itself for `memory.pressure` some avg10 above `threshold`.
pub fn find_candidates(parent: &Path, threshold: f64, depth: usize) -> Vec<KillCandidate> {
    let mut out = Vec::new();
    let mut stack = vec![(parent.to_path_buf(), 0usize)];
    while let Some((dir, d)) = stack.pop() {
        if let Ok(text) = fs::read_to_string(dir.join("memory.pressure")) {
            if let Some(psi) = parse_pressure(&text) {
                let avg = psi.pressure_avg10();
                if avg >= threshold {
                    if let Ok(mem) = cgroup_memory(dir.to_string_lossy().as_ref()) {
                        out.push(KillCandidate {
                            score: candidate_score(mem.current, avg),
                            path: dir.clone(),
                            current: mem.current,
                            psi_avg10: avg,
                        });
                    }
                }
            }
        }
        if d < depth {
            if let Ok(rd) = fs::read_dir(&dir) {
                for e in rd.flatten() {
                    if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        stack.push((e.path(), d + 1));
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

/// `systemctl show` properties for systemd-oomd (or any unit).
pub fn unit_props(unit: &str, props: &[&str]) -> io::Result<BTreeMap<String, String>> {
    let out = Command::new(systemctl_bin())
        .args(["show", unit, "--no-pager"])
        .args(props.iter().flat_map(|p| ["-p", p]))
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!("systemctl show {unit} failed")));
    }
    let mut map = BTreeMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    Ok(map)
}

/// ManagedOOM config extracted from a unit's properties.
#[derive(Debug, Clone, Default)]
pub struct ManagedOomConfig {
    /// ManagedOOMSwap= value.
    pub swap: Option<String>,
    /// ManagedOOMMemoryPressure= value.
    pub memory_pressure: Option<String>,
    /// ManagedOOMMemoryPressureLimit= percent.
    pub memory_pressure_limit: Option<String>,
    /// ManagedOOMPreference=.
    pub preference: Option<String>,
}

/// Read ManagedOOM* properties for a unit.
pub fn managed_oom_config(unit: &str) -> io::Result<ManagedOomConfig> {
    let props = unit_props(
        unit,
        &[
            "ManagedOOMSwap",
            "ManagedOOMMemoryPressure",
            "ManagedOOMMemoryPressureLimit",
            "ManagedOOMPreference",
        ],
    )?;
    Ok(ManagedOomConfig {
        swap: props.get("ManagedOOMSwap").cloned(),
        memory_pressure: props.get("ManagedOOMMemoryPressure").cloned(),
        memory_pressure_limit: props.get("ManagedOOMMemoryPressureLimit").cloned(),
        preference: props.get("ManagedOOMPreference").cloned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parse_psi_pair() {
        let text = "some avg10=1.50 avg60=2.00 avg300=0.50 total=12345\nfull avg10=0.25 avg60=0.30 avg300=0.10 total=6789\n";
        let p = parse_pressure(text).unwrap();
        assert_eq!(p.some_avg10, 1.5);
        assert_eq!(p.full_avg10, 0.25);
        assert_eq!(p.pressure_avg10(), 1.5);
        assert_eq!(p.some_total, 12345);
    }

    #[test]
    fn parse_psi_rejects_bad() {
        assert!(parse_pressure("garbage\n").is_none());
        assert!(parse_pressure("some avg10=x\nfull avg10=0\n").is_none());
    }

    #[test]
    fn candidate_score_orders() {
        // bigger current + more pressure → higher score
        assert!(candidate_score(1 << 30, 10.0) > candidate_score(1 << 20, 10.0));
        assert!(candidate_score(1 << 30, 10.0) > candidate_score(1 << 30, 1.0));
    }

    #[test]
    fn live_proc_pressure() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for res in ["memory", "cpu", "io"] {
            if let Ok(Some(p)) = load_pressure(res) {
                eprintln!(
                    "{res}: some_avg10={:.2} full_avg10={:.2}",
                    p.some_avg10, p.full_avg10
                );
            }
        }
        // cgroup root pressure
        let root = cgroup_root();
        if root.join("memory.pressure").exists() {
            match cgroup_memory("/") {
                Ok(m) => eprintln!(
                    "cgroup /: current={} max={} usage={:.1}%",
                    m.current,
                    m.max,
                    m.usage_frac() * 100.0
                ),
                Err(e) => eprintln!("cgroup / err: {e}"),
            }
        }
    }

    #[test]
    fn live_oomd_props() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        match managed_oom_config("systemd-oomd.service") {
            Ok(c) => eprintln!(
                "oomd: swap={:?} mp={:?} mpl={:?}",
                c.swap, c.memory_pressure, c.memory_pressure_limit
            ),
            Err(e) => eprintln!("oomd props err: {e}"),
        }
        // scan user slice candidates (non-fatal if empty)
        let cands = find_candidates(Path::new("/sys/fs/cgroup/user.slice"), 1.0, 3);
        eprintln!("{} candidates above 1% pressure", cands.len());
        for c in cands.iter().take(3) {
            eprintln!(
                "  {:?} cur={}B psi={:.1}% score={:.1}",
                c.path, c.current, c.psi_avg10, c.score
            );
        }
    }
}
