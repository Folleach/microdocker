//! boring stuff, written by the Opus 5.5

use std::{collections::HashMap, fs::File, io::Read, os::fd::OwnedFd};

use log::info;

use crate::libc_wrappers::openat;

pub fn print(parent: &OwnedFd, path: &str, name: &str) -> Result<(), String> {
    let dir = openat(parent, path, libc::O_RDONLY | libc::O_DIRECTORY)?;

    // --- cpu ---
    let cpu_text = read_cgroup_file(&dir, "cpu.stat")?;
    let cpu = parse_flat_keyed(&cpu_text);
    let get = |m: &HashMap<&str, u64>, k: &str| m.get(k).copied().unwrap_or(0);

    info!(
        "[{name}] cpu: usage {} (user {}, system {}), throttled {}/{} periods for {}",
        fmt_usec(get(&cpu, "usage_usec")),
        fmt_usec(get(&cpu, "user_usec")),
        fmt_usec(get(&cpu, "system_usec")),
        get(&cpu, "nr_throttled"),
        get(&cpu, "nr_periods"),
        fmt_usec(get(&cpu, "throttled_usec")),
    );

    // --- memory ---
    let current = parse_u64(&read_cgroup_file(&dir, "memory.current")?)?;
    let max = read_cgroup_file(&dir, "memory.max")?;
    let peak = read_cgroup_file(&dir, "memory.peak").ok();

    let stat_text = read_cgroup_file(&dir, "memory.stat")?;
    let stat = parse_flat_keyed(&stat_text);
    let events_text = read_cgroup_file(&dir, "memory.events")?;
    let events = parse_flat_keyed(&events_text);

    info!(
        "[{name}] memory: current {}, peak {}, limit {}",
        fmt_bytes(current),
        peak.as_deref().map(|p| parse_u64(p).map(fmt_bytes).unwrap_or_else(|_| "?".into()))
            .unwrap_or_else(|| "n/a".into()),
        fmt_limit(&max),
    );
    info!(
        "[{name}] memory: anon {}, file {}, kernel {}, shmem {}; events: high {}, max {}, oom {}, oom_kill {}",
        fmt_bytes(get(&stat, "anon")),
        fmt_bytes(get(&stat, "file")),
        fmt_bytes(get(&stat, "kernel")),
        fmt_bytes(get(&stat, "shmem")),
        get(&events, "high"),
        get(&events, "max"),
        get(&events, "oom"),
        get(&events, "oom_kill"),
    );

    Ok(())
}

fn read_cgroup_file(dir: &OwnedFd, file: &str) -> Result<String, String> {
    let mut text = String::new();
    File::from(openat(dir, file, libc::O_RDONLY)?)
        .read_to_string(&mut text)
        .map_err(|e| format!("failed to read '{file}': {e}"))?;
    Ok(text)
}

fn parse_flat_keyed(text: &str) -> HashMap<&str, u64> {
    text.lines()
        .filter_map(|line| {
            let (k, v) = line.split_once(' ')?;
            Some((k, v.trim().parse().ok()?))
        })
        .collect()
}

fn parse_u64(s: &str) -> Result<u64, String> {
    s.trim().parse().map_err(|e| format!("invalid number '{}': {e}", s.trim()))
}

fn fmt_limit(s: &str) -> String {
    match s.trim() {
        "max" => "max".into(),
        v => v.parse().map(fmt_bytes).unwrap_or_else(|_| v.into()),
    }
}

fn fmt_usec(us: u64) -> String {
    format!("{:.3}s", us as f64 / 1_000_000.0)
}

fn fmt_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}
