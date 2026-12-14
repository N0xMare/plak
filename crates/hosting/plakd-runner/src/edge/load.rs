//! The machine load a runner's uplink reports to its relay.

use plakous::tools::JobStatus;
use plakous::tools::runner::decode_jobs_snapshot;
use serde_json::json;

use crate::machine::{Machine, held_lines};

/// How often the uplink samples the load: each sample wakes the relay's
/// object, which a keepalive probe alone does not.
pub(super) const PERIOD: std::time::Duration = std::time::Duration::from_secs(60);

/// This machine's load as JSON for the relay: the jobs running on the lines
/// its daemon holds for every host, the one-minute load average, and
/// memory in use and in total, in bytes. A figure the machine does not report
/// is null; no daemon holds no jobs.
pub(super) async fn sample(runner: &Machine) -> String {
    let held = tokio::time::timeout(std::time::Duration::from_secs(10), held_lines(runner)).await;
    let jobs = held.ok().and_then(Result::ok).map(|lines| {
        lines
            .unwrap_or_default()
            .into_iter()
            .filter_map(|line| decode_jobs_snapshot(line.jobs).ok())
            .flat_map(|(_, jobs)| jobs)
            .filter(|job| job.status == JobStatus::Running)
            .count()
    });
    let (load1, mem_used, mem_total) = if cfg!(target_os = "macos") {
        macos(
            &output("/usr/sbin/sysctl", &["-n", "vm.loadavg", "hw.memsize"]).await,
            &output("/usr/bin/vm_stat", &[]).await,
        )
    } else {
        linux(
            &std::fs::read_to_string("/proc/loadavg").unwrap_or_default(),
            &std::fs::read_to_string("/proc/meminfo").unwrap_or_default(),
        )
    };
    json!({"jobs": jobs, "load1": load1, "mem_used": mem_used, "mem_total": mem_total}).to_string()
}

type Load = (Option<f64>, Option<u64>, Option<u64>);

/// Linux's `/proc/loadavg` and `/proc/meminfo`: memory in use is what the
/// kernel does not count available.
fn linux(loadavg: &str, meminfo: &str) -> Load {
    let bytes = |name: &str| {
        meminfo.lines().find_map(|line| {
            let kib: u64 = line
                .strip_prefix(name)?
                .trim()
                .strip_suffix("kB")?
                .trim()
                .parse()
                .ok()?;
            Some(kib.saturating_mul(1024))
        })
    };
    let total = bytes("MemTotal:");
    let used = total
        .zip(bytes("MemAvailable:"))
        .map(|(total, available)| total.saturating_sub(available));
    (first_number(loadavg), used, total)
}

/// macOS's `sysctl -n vm.loadavg hw.memsize` and `vm_stat`: memory in use is
/// the active, wired and compressed pages.
fn macos(sysctl: &str, vm_stat: &str) -> Load {
    let mut lines = sysctl.lines();
    let load = lines
        .next()
        .and_then(|line| first_number(line.trim_start_matches(['{', ' '])));
    let total = lines.next().and_then(|line| line.trim().parse().ok());
    let page: Option<u64> = vm_stat
        .split("page size of ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok());
    let pages = |name: &str| {
        vm_stat.lines().find_map(|line| {
            line.strip_prefix(name)?
                .trim()
                .trim_end_matches('.')
                .parse::<u64>()
                .ok()
        })
    };
    let used = [
        "Pages active:",
        "Pages wired down:",
        "Pages occupied by compressor:",
    ]
    .into_iter()
    .map(pages)
    .sum::<Option<u64>>()
    .zip(page)
    .map(|(pages, page)| pages.saturating_mul(page));
    (load, used, total)
}

fn first_number(text: &str) -> Option<f64> {
    text.split_whitespace()
        .next()?
        .parse()
        .ok()
        .filter(|number: &f64| number.is_finite() && *number >= 0.0)
}

/// A command's standard output, or nothing when it fails.
async fn output(program: &str, args: &[&str]) -> String {
    tokio::process::Command::new(program)
        .args(args)
        .output()
        .await
        .ok()
        .filter(|output| output.status.success())
        .map_or_else(String::new, |output| {
            String::from_utf8_lossy(&output.stdout).into_owned()
        })
}

#[cfg(test)]
mod tests;
