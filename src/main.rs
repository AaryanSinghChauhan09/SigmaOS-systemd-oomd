#![forbid(unsafe_code)]
//! SigmaOS-systemd-oomd — memory pressure CLI.
//!
//! Commands:
//!   pressure [res]           /proc/pressure PSI (default: all of memory,cpu,io)
//!   cgroup <path>            cgroup memory.current/max/peak + PSI
//!   scan [--path DIR] [--threshold N] [--depth N]   kill candidates
//!   oomd                     systemd-oomd ManagedOOM* properties
//!   unit <name> [props...]   arbitrary systemctl show props
//!
//! Env: SIGMAOS_CGROUP_ROOT, SIGMAOS_PROC_PRESSURE, SIGMAOS_SYSTEMCTL.

use std::path::Path;
use std::process::ExitCode;

use systemd_oomd::{cgroup_memory, find_candidates, load_pressure, managed_oom_config, unit_props};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-systemd-oomd: {msg}");
    ExitCode::from(1)
}

fn usage() -> ExitCode {
    eprintln!("usage: sigmaos-systemd-oomd <pressure|cgroup|scan|oomd|unit> ...");
    ExitCode::from(2)
}

fn fmt_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1}{}", UNITS[i])
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return usage();
    };
    match cmd.as_str() {
        "pressure" => {
            let res = args.get(1).map(String::as_str).unwrap_or("");
            let resources: Vec<&str> = if res.is_empty() {
                vec!["memory", "cpu", "io"]
            } else {
                vec![res]
            };
            for r in resources {
                match load_pressure(r) {
                    Ok(Some(p)) => println!(
                        "{r:8} some avg10={:5.2} avg60={:5.2} avg300={:5.2} total={} | full avg10={:5.2} avg60={:5.2} avg300={:5.2} total={}",
                        p.some_avg10, p.some_avg60, p.some_avg300, p.some_total,
                        p.full_avg10, p.full_avg60, p.full_avg300, p.full_total
                    ),
                    Ok(None) => println!("{r:8} (no PSI)"),
                    Err(e) => return fail(format!("{r}: {e}")),
                }
            }
            ExitCode::SUCCESS
        }
        "cgroup" => {
            let Some(p) = args.get(1) else { return usage() };
            match cgroup_memory(p) {
                Ok(m) => {
                    println!("current: {} ({} bytes)", fmt_bytes(m.current), m.current);
                    println!("peak:    {} ({} bytes)", fmt_bytes(m.peak), m.peak);
                    if m.max == u64::MAX {
                        println!("max:     unlimited");
                    } else {
                        println!(
                            "max:     {} ({:.1}% used)",
                            fmt_bytes(m.max),
                            m.usage_frac() * 100.0
                        );
                    }
                    if let Some(psi) = m.psi {
                        println!(
                            "psi:     some avg10={:.2} avg60={:.2} | full avg10={:.2}",
                            psi.some_avg10, psi.some_avg60, psi.full_avg10
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "scan" => {
            let mut path = "/sys/fs/cgroup".to_string();
            let mut threshold = 1.0;
            let mut depth = 4usize;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--path" => {
                        path = args.get(i + 1).cloned().unwrap_or_default();
                        i += 1;
                    }
                    "--threshold" => {
                        threshold = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(1.0);
                        i += 1;
                    }
                    "--depth" => {
                        depth = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(4);
                        i += 1;
                    }
                    _ => {}
                }
                i += 1;
            }
            let cands = find_candidates(Path::new(&path), threshold, depth);
            if cands.is_empty() {
                println!("no cgroups above {threshold}% memory pressure under {path}");
            }
            for c in &cands {
                println!(
                    "{:.1}% psi  {:>10}  score={:6.1}  {}",
                    c.psi_avg10,
                    fmt_bytes(c.current),
                    c.score,
                    c.path.display()
                );
            }
            ExitCode::SUCCESS
        }
        "oomd" => match managed_oom_config("systemd-oomd.service") {
            Ok(c) => {
                println!("ManagedOOMSwap:              {:?}", c.swap);
                println!("ManagedOOMMemoryPressure:    {:?}", c.memory_pressure);
                println!(
                    "ManagedOOMMemoryPressureLimit:{:?}",
                    c.memory_pressure_limit
                );
                println!("ManagedOOMPreference:        {:?}", c.preference);
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        "unit" => {
            let Some(unit) = args.get(1) else {
                return usage();
            };
            let props: Vec<String> = args.iter().skip(2).cloned().collect();
            let prop_refs: Vec<&str> = if props.is_empty() {
                vec!["Id", "ActiveState", "SubState"]
            } else {
                props.iter().map(String::as_str).collect()
            };
            match unit_props(unit, &prop_refs) {
                Ok(map) => {
                    for (k, v) in map {
                        println!("{k}={v}");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        _ => usage(),
    }
}
