//! Lightweight, zero-extra-dependency host and container resource collector (ADR-0047).
//!
//! Reads Linux `/proc/self/*`, `/proc/meminfo`, `/sys/fs/cgroup/*` (v2 and v1), and Unix
//! `statvfs` via `rustix` (pure safe Rust, no `sysinfo` crate). Outside Linux or
//! when no `data_dir` is configured, unavailable fields degrade cleanly to `None`.
//!
//! This module lives strictly outside deterministic storage simulation (ADR-0011).

#![allow(clippy::disallowed_methods, clippy::cast_precision_loss)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::store::now_unix_ns;

/// Minimum interval between CPU delta recalculations so rapid polling does not divide noisy ticks.
const MIN_CPU_DELTA: Duration = Duration::from_millis(50);
/// TTL for caching the DB directory size walk and `statvfs` call.
const DISK_CACHE_TTL: Duration = Duration::from_secs(5);
/// Minimum interval between appended points in the in-memory live history ring buffer.
const HISTORY_INTERVAL: Duration = Duration::from_secs(2);
/// Maximum live sparkline samples retained in memory.
const MAX_HISTORY_POINTS: usize = 120;
/// Linux `USER_HZ` ABI constant (clock ticks per second in `/proc/self/stat`).
const LINUX_USER_HZ: f64 = 100.0;
/// Sentinel threshold above which cgroup v1 `memory.limit_in_bytes` means "unlimited".
const CGROUP_UNLIMITED_THRESHOLD: u64 = 1_u64 << 60;

/// Single point in the bounded in-memory live resource sparkline history.
#[derive(Clone, Debug)]
pub struct SystemHistoryPoint {
    /// Wall-clock timestamp in Unix milliseconds.
    pub ts_ms: i64,
    /// Process CPU utilization % relative to effective vCPU quota.
    pub cpu_pct: Option<f64>,
    /// Effective memory utilization % (`used / limit`).
    pub mem_pct: Option<f64>,
    /// Block cache hit ratio % at the same sample instant.
    pub cache_hit_pct: f64,
}

/// Point-in-time host, container, disk, and process resource snapshot.
#[derive(Clone, Debug, Default)]
pub struct SystemSnapshot {
    /// Process total CPU utilization % relative to effective vCPU quota (`0..=100`).
    pub cpu_utilization_pct: Option<f64>,
    /// Process user-space CPU utilization % relative to effective vCPU quota.
    pub cpu_user_pct: Option<f64>,
    /// Process kernel-space CPU utilization % relative to effective vCPU quota.
    pub cpu_sys_pct: Option<f64>,
    /// Effective vCPU count (cgroup quota if bounded, else host parallelism).
    pub cpu_count: Option<f64>,

    /// Resident set size (`VmRSS`) of this process in bytes.
    pub rss_bytes: Option<u64>,
    /// Peak resident set size (`VmHWM`) of this process in bytes.
    pub peak_rss_bytes: Option<u64>,
    /// Effective used memory bytes (`cgroup.current` when container-bounded, else `rss_bytes`).
    pub memory_used_bytes: Option<u64>,
    /// Effective peak memory bytes (`cgroup.peak` when container-bounded, else `peak_rss_bytes`).
    pub memory_peak_bytes: Option<u64>,
    /// Effective memory limit bytes (`cgroup.max` when container-bounded, else host `MemTotal`).
    pub memory_limit_bytes: Option<u64>,
    /// Effective available/free memory bytes before hitting the limit.
    pub memory_available_bytes: Option<u64>,
    /// Effective memory utilization % (`memory_used_bytes / memory_limit_bytes * 100`).
    pub memory_utilization_pct: Option<f64>,
    /// Source of memory limit accounting: `"cgroup"`, `"host"`, or `"unknown"`.
    pub memory_source: &'static str,

    /// Total filesystem capacity in bytes on the volume holding `data_dir`.
    pub disk_total_bytes: Option<u64>,
    /// Used filesystem bytes on the volume holding `data_dir`.
    pub disk_used_bytes: Option<u64>,
    /// Available filesystem bytes for non-root users on the volume holding `data_dir`.
    pub disk_available_bytes: Option<u64>,
    /// Filesystem utilization % (`disk_used_bytes / disk_total_bytes * 100`).
    pub disk_utilization_pct: Option<f64>,

    /// Total size in bytes of files inside `data_dir`.
    pub db_total_bytes: Option<u64>,
    /// Size in bytes of data files (`.run`, `.tbl`) inside `data_dir`.
    pub db_data_bytes: Option<u64>,
    /// Size in bytes of WAL files (`wal-*.log`, `.wal`, `.log`) inside `data_dir`.
    pub db_wal_bytes: Option<u64>,
    /// Size in bytes of secondary/FTS index files (`.idx`, `.fts`) inside `data_dir`.
    pub db_index_bytes: Option<u64>,
    /// Size in bytes of metadata/other files (manifests, `.sys`, `LOCK`, etc.) inside `data_dir`.
    pub db_other_bytes: Option<u64>,
    /// Total file count inside `data_dir`.
    pub db_file_count: Option<u64>,

    /// Seconds elapsed since this collector (server) was initialized.
    pub uptime_secs: u64,
    /// Optional startup DB open latency in milliseconds.
    pub open_ms: Option<f64>,
    /// Active OS threads of this process.
    pub threads: Option<u64>,
    /// Currently open file descriptors of this process.
    pub open_fds: Option<u64>,
    /// Soft file descriptor limit (`RLIMIT_NOFILE`) of this process.
    pub max_fds: Option<u64>,

    /// Bounded live history points for CPU/Memory/Cache sparklines.
    pub history: Vec<SystemHistoryPoint>,
}

impl SystemSnapshot {
    /// Serializes this snapshot to the JSON payload returned under `overview.system`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let history: Vec<Value> = self
            .history
            .iter()
            .map(|p| {
                json!({
                    "ts_ms": p.ts_ms,
                    "cpu_pct": p.cpu_pct.map(round2),
                    "mem_pct": p.mem_pct.map(round2),
                    "cache_hit_pct": round2(p.cache_hit_pct),
                })
            })
            .collect();
        json!({
            "cpu_utilization_pct": self.cpu_utilization_pct.map(round2),
            "cpu_user_pct": self.cpu_user_pct.map(round2),
            "cpu_sys_pct": self.cpu_sys_pct.map(round2),
            "cpu_count": self.cpu_count.map(round2),
            "rss_bytes": self.rss_bytes,
            "peak_rss_bytes": self.peak_rss_bytes,
            "memory_used_bytes": self.memory_used_bytes,
            "memory_peak_bytes": self.memory_peak_bytes,
            "memory_limit_bytes": self.memory_limit_bytes,
            "memory_available_bytes": self.memory_available_bytes,
            "memory_utilization_pct": self.memory_utilization_pct.map(round2),
            "memory_source": self.memory_source,
            "disk_total_bytes": self.disk_total_bytes,
            "disk_used_bytes": self.disk_used_bytes,
            "disk_available_bytes": self.disk_available_bytes,
            "disk_utilization_pct": self.disk_utilization_pct.map(round2),
            "db_total_bytes": self.db_total_bytes,
            "db_data_bytes": self.db_data_bytes,
            "db_wal_bytes": self.db_wal_bytes,
            "db_index_bytes": self.db_index_bytes,
            "db_other_bytes": self.db_other_bytes,
            "db_file_count": self.db_file_count,
            "uptime_secs": self.uptime_secs,
            "open_ms": self.open_ms.map(round2),
            "threads": self.threads,
            "open_fds": self.open_fds,
            "max_fds": self.max_fds,
            "history": history,
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct CpuSample {
    at: Instant,
    utime_ticks: u64,
    stime_ticks: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct CachedCpuPct {
    total: Option<f64>,
    user: Option<f64>,
    sys: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default)]
struct DiskSample {
    disk_total_bytes: Option<u64>,
    disk_used_bytes: Option<u64>,
    disk_available_bytes: Option<u64>,
    disk_utilization_pct: Option<f64>,
    db_total_bytes: u64,
    db_data_bytes: u64,
    db_wal_bytes: u64,
    db_index_bytes: u64,
    db_other_bytes: u64,
    db_file_count: u64,
}

struct CollectorState {
    last_cpu: Option<CpuSample>,
    last_cpu_pct: CachedCpuPct,
    last_disk: Option<(Instant, DiskSample)>,
    last_history_at: Option<Instant>,
    history: VecDeque<SystemHistoryPoint>,
}

/// Stateful process, cgroup, and disk resource collector embedded in [`crate::OtelStore`].
pub struct SystemCollector {
    started_at: Instant,
    data_dir: Option<PathBuf>,
    open_ms: Option<f64>,
    state: Mutex<CollectorState>,
}

impl SystemCollector {
    /// Creates a new collector rooted at `data_dir` (if disk/DB-footprint stats are desired).
    #[must_use]
    pub fn new(data_dir: Option<PathBuf>, open_ms: Option<f64>) -> Self {
        let initial_cpu = read_proc_cpu_ticks().map(|(u, s)| CpuSample {
            at: Instant::now(),
            utime_ticks: u,
            stime_ticks: s,
        });
        Self {
            started_at: Instant::now(),
            data_dir,
            open_ms,
            state: Mutex::new(CollectorState {
                last_cpu: initial_cpu,
                last_cpu_pct: CachedCpuPct::default(),
                last_disk: None,
                last_history_at: None,
                history: VecDeque::with_capacity(MAX_HISTORY_POINTS),
            }),
        }
    }

    /// Captures a live [`SystemSnapshot`] and updates the bounded sparkline ring buffer.
    #[must_use]
    pub fn snapshot(&self, cache_hit_pct: f64) -> SystemSnapshot {
        let now = Instant::now();
        let cpu_count = effective_cpu_count();
        let proc_status = read_proc_status();
        let mem = sample_memory(proc_status.rss_bytes, proc_status.peak_rss_bytes);
        let open_fds = count_open_fds();
        let max_fds = read_max_open_fds();

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());

        // CPU % via tick delta since previous sample.
        if let Some((utime, stime)) = read_proc_cpu_ticks() {
            if let Some(prev) = guard.last_cpu {
                let elapsed = now.saturating_duration_since(prev.at);
                if elapsed >= MIN_CPU_DELTA {
                    let secs = elapsed.as_secs_f64();
                    let denom = secs * LINUX_USER_HZ * cpu_count.unwrap_or(1.0).max(0.01);
                    let du = utime.saturating_sub(prev.utime_ticks) as f64;
                    let ds = stime.saturating_sub(prev.stime_ticks) as f64;
                    let user_pct = ((du / denom) * 100.0).clamp(0.0, 100.0);
                    let sys_pct = ((ds / denom) * 100.0).clamp(0.0, 100.0);
                    let total_pct = (user_pct + sys_pct).clamp(0.0, 100.0);
                    guard.last_cpu = Some(CpuSample {
                        at: now,
                        utime_ticks: utime,
                        stime_ticks: stime,
                    });
                    guard.last_cpu_pct = CachedCpuPct {
                        total: Some(total_pct),
                        user: Some(user_pct),
                        sys: Some(sys_pct),
                    };
                }
            } else {
                guard.last_cpu = Some(CpuSample {
                    at: now,
                    utime_ticks: utime,
                    stime_ticks: stime,
                });
            }
        }
        let cpu_pct = guard.last_cpu_pct;

        // Disk & DB footprint (cached for DISK_CACHE_TTL to avoid repeated directory walks).
        let disk = self.data_dir.as_deref().map(|dir| {
            if let Some((cached_at, cached)) = guard.last_disk
                && now.saturating_duration_since(cached_at) < DISK_CACHE_TTL
            {
                return cached;
            }
            let fresh = sample_disk(dir);
            guard.last_disk = Some((now, fresh));
            fresh
        });

        // Append a bounded in-memory sparkline point at most once every HISTORY_INTERVAL.
        let should_push = guard
            .last_history_at
            .is_none_or(|t| now.saturating_duration_since(t) >= HISTORY_INTERVAL);
        if should_push {
            guard.last_history_at = Some(now);
            if guard.history.len() >= MAX_HISTORY_POINTS {
                guard.history.pop_front();
            }
            guard.history.push_back(SystemHistoryPoint {
                ts_ms: now_unix_ns() / 1_000_000,
                cpu_pct: cpu_pct.total,
                mem_pct: mem.utilization_pct,
                cache_hit_pct,
            });
        }
        let history = guard.history.iter().cloned().collect();
        drop(guard);

        SystemSnapshot {
            cpu_utilization_pct: cpu_pct.total,
            cpu_user_pct: cpu_pct.user,
            cpu_sys_pct: cpu_pct.sys,
            cpu_count,
            rss_bytes: proc_status.rss_bytes,
            peak_rss_bytes: proc_status.peak_rss_bytes,
            memory_used_bytes: mem.used_bytes,
            memory_peak_bytes: mem.peak_bytes,
            memory_limit_bytes: mem.limit_bytes,
            memory_available_bytes: mem.available_bytes,
            memory_utilization_pct: mem.utilization_pct,
            memory_source: mem.source,
            disk_total_bytes: disk.and_then(|d| d.disk_total_bytes),
            disk_used_bytes: disk.and_then(|d| d.disk_used_bytes),
            disk_available_bytes: disk.and_then(|d| d.disk_available_bytes),
            disk_utilization_pct: disk.and_then(|d| d.disk_utilization_pct),
            db_total_bytes: disk.map(|d| d.db_total_bytes),
            db_data_bytes: disk.map(|d| d.db_data_bytes),
            db_wal_bytes: disk.map(|d| d.db_wal_bytes),
            db_index_bytes: disk.map(|d| d.db_index_bytes),
            db_other_bytes: disk.map(|d| d.db_other_bytes),
            db_file_count: disk.map(|d| d.db_file_count),
            uptime_secs: now.saturating_duration_since(self.started_at).as_secs(),
            open_ms: self.open_ms,
            threads: proc_status.threads,
            open_fds,
            max_fds,
            history,
        }
    }
}

#[derive(Default)]
struct ProcStatus {
    rss_bytes: Option<u64>,
    peak_rss_bytes: Option<u64>,
    threads: Option<u64>,
}

fn read_proc_status() -> ProcStatus {
    let Ok(text) = std::fs::read_to_string("/proc/self/status") else {
        return ProcStatus::default();
    };
    parse_proc_status(&text)
}

fn parse_proc_status(text: &str) -> ProcStatus {
    let mut out = ProcStatus::default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            out.rss_bytes = parse_kib_bytes(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            out.peak_rss_bytes = parse_kib_bytes(rest);
        } else if let Some(rest) = line.strip_prefix("Threads:") {
            out.threads = rest.trim().parse::<u64>().ok();
        }
    }
    out
}

fn parse_kib_bytes(raw: &str) -> Option<u64> {
    raw.trim()
        .strip_suffix("kB")
        .or_else(|| raw.trim().strip_suffix("KB"))?
        .trim()
        .parse::<u64>()
        .ok()
        .map(|kib| kib.saturating_mul(1024))
}

fn read_proc_cpu_ticks() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/self/stat").ok()?;
    parse_proc_stat_cpu_ticks(&text)
}

fn parse_proc_stat_cpu_ticks(text: &str) -> Option<(u64, u64)> {
    // Field 2 (`comm`) is wrapped in parentheses and may contain spaces or parens, so split
    // after the *last* `')'`. Field 3 (`state`) becomes index 0; `utime` (14) -> 11, `stime` (15) -> 12.
    let (_, after_comm) = text.rsplit_once(')')?;
    let mut fields = after_comm.split_whitespace();
    let utime = fields.nth(11)?.parse::<u64>().ok()?;
    let stime = fields.next()?.parse::<u64>().ok()?;
    Some((utime, stime))
}

fn effective_cpu_count() -> Option<f64> {
    let host = std::thread::available_parallelism()
        .ok()
        .map(|n| n.get() as f64);
    let cgroup = read_cgroup_cpu_quota();
    match (cgroup, host) {
        (Some(cg), Some(h)) => Some(cg.min(h)),
        (Some(cg), None) => Some(cg),
        (None, Some(h)) => Some(h),
        (None, None) => None,
    }
}

fn read_cgroup_cpu_quota() -> Option<f64> {
    // Cgroup v2: "<quota|max> <period>"
    if let Ok(text) = std::fs::read_to_string("/sys/fs/cgroup/cpu.max")
        && let Some(q) = parse_cgroup_v2_cpu_max(&text)
    {
        return Some(q);
    }
    // Cgroup v1: cfs_quota_us / cfs_period_us
    let quota = std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_quota_us")
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())?;
    let period = std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_period_us")
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())?;
    if quota > 0 && period > 0 {
        Some(quota as f64 / period as f64)
    } else {
        None
    }
}

fn parse_cgroup_v2_cpu_max(text: &str) -> Option<f64> {
    let mut parts = text.split_whitespace();
    let quota_str = parts.next()?;
    let period_str = parts.next()?;
    if quota_str == "max" {
        return None;
    }
    let quota = quota_str.parse::<u64>().ok()?;
    let period = period_str.parse::<u64>().ok()?;
    if quota > 0 && period > 0 {
        Some(quota as f64 / period as f64)
    } else {
        None
    }
}

struct MemorySummary {
    used_bytes: Option<u64>,
    peak_bytes: Option<u64>,
    limit_bytes: Option<u64>,
    available_bytes: Option<u64>,
    utilization_pct: Option<f64>,
    source: &'static str,
}

fn sample_memory(rss_bytes: Option<u64>, peak_rss_bytes: Option<u64>) -> MemorySummary {
    if let Some((cur, peak, limit)) = read_cgroup_memory_bounded() {
        let avail = limit.saturating_sub(cur);
        let pct = if limit > 0 {
            Some(((cur as f64 / limit as f64) * 100.0).clamp(0.0, 100.0))
        } else {
            None
        };
        return MemorySummary {
            used_bytes: Some(cur),
            peak_bytes: peak.or(peak_rss_bytes),
            limit_bytes: Some(limit),
            available_bytes: Some(avail),
            utilization_pct: pct,
            source: "cgroup",
        };
    }

    let (host_total, host_avail) = read_proc_meminfo();
    if let Some(total) = host_total {
        let used = rss_bytes;
        let pct = used.and_then(|u| {
            (total > 0).then(|| ((u as f64 / total as f64) * 100.0).clamp(0.0, 100.0))
        });
        return MemorySummary {
            used_bytes: used,
            peak_bytes: peak_rss_bytes,
            limit_bytes: Some(total),
            available_bytes: host_avail,
            utilization_pct: pct,
            source: "host",
        };
    }

    MemorySummary {
        used_bytes: rss_bytes,
        peak_bytes: peak_rss_bytes,
        limit_bytes: None,
        available_bytes: None,
        utilization_pct: None,
        source: "unknown",
    }
}

/// Returns `(current, peak, limit)` when running inside a memory-bounded cgroup (v2 or v1).
fn read_cgroup_memory_bounded() -> Option<(u64, Option<u64>, u64)> {
    let read_u64 = |path: &str| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
    };
    // Cgroup v2
    if let Some(cur) = read_u64("/sys/fs/cgroup/memory.current")
        && let Some(limit) = read_u64("/sys/fs/cgroup/memory.max")
        && limit > 0
        && limit < CGROUP_UNLIMITED_THRESHOLD
    {
        let peak = read_u64("/sys/fs/cgroup/memory.peak");
        return Some((cur, peak, limit));
    }
    // Cgroup v1
    if let Some(cur) = read_u64("/sys/fs/cgroup/memory/memory.usage_in_bytes")
        && let Some(limit) = read_u64("/sys/fs/cgroup/memory/memory.limit_in_bytes")
        && limit > 0
        && limit < CGROUP_UNLIMITED_THRESHOLD
    {
        let peak = read_u64("/sys/fs/cgroup/memory/memory.max_usage_in_bytes");
        return Some((cur, peak, limit));
    }
    None
}

fn read_proc_meminfo() -> (Option<u64>, Option<u64>) {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
        return (None, None);
    };
    parse_proc_meminfo(&text)
}

fn parse_proc_meminfo(text: &str) -> (Option<u64>, Option<u64>) {
    let mut total = None;
    let mut avail = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = parse_kib_bytes(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail = parse_kib_bytes(rest);
        }
    }
    (total, avail)
}

fn count_open_fds() -> Option<u64> {
    let entries = std::fs::read_dir("/proc/self/fd").ok()?;
    let count = entries.count() as u64;
    // Subtract 1 for the directory handle opened by `read_dir` itself.
    Some(count.saturating_sub(1))
}

fn read_max_open_fds() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/limits").ok()?;
    parse_max_open_fds(&text)
}

fn parse_max_open_fds(text: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Max open files") {
            let soft = rest.split_whitespace().next()?;
            return soft.parse::<u64>().ok();
        }
    }
    None
}

fn sample_disk(dir: &Path) -> DiskSample {
    let mut out = DiskSample::default();

    #[cfg(unix)]
    if let Ok(st) = rustix::fs::statvfs(dir) {
        let unit = if st.f_frsize > 0 {
            st.f_frsize
        } else {
            st.f_bsize
        };
        let total = st.f_blocks.saturating_mul(unit);
        let avail = st.f_bavail.saturating_mul(unit);
        let used = st.f_blocks.saturating_sub(st.f_bfree).saturating_mul(unit);
        if total > 0 {
            out.disk_total_bytes = Some(total);
            out.disk_used_bytes = Some(used);
            out.disk_available_bytes = Some(avail);
            out.disk_utilization_pct =
                Some(((used as f64 / total as f64) * 100.0).clamp(0.0, 100.0));
        }
    }

    accumulate_dir(dir, 0, &mut out);
    out
}

fn accumulate_dir(dir: &Path, depth: u8, out: &mut DiskSample) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            if depth < 2 {
                accumulate_dir(&path, depth + 1, out);
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let len = meta.len();
        out.db_file_count += 1;
        out.db_total_bytes = out.db_total_bytes.saturating_add(len);

        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.ends_with(".run") || name_str.ends_with(".tbl") {
            out.db_data_bytes = out.db_data_bytes.saturating_add(len);
        } else if name_str.starts_with("wal-")
            || name_str.ends_with(".wal")
            || name_str.ends_with(".log")
        {
            out.db_wal_bytes = out.db_wal_bytes.saturating_add(len);
        } else if name_str.ends_with(".idx") || name_str.ends_with(".fts") {
            out.db_index_bytes = out.db_index_bytes.saturating_add(len);
        } else {
            out.db_other_bytes = out.db_other_bytes.saturating_add(len);
        }
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_with_spaces_and_parens_in_comm() {
        let line = "42 (rizzdb (shop) v1) S 1 42 42 0 -1 4194304 100 0 0 0 350 75 0 0 20 0 8 0";
        assert_eq!(parse_proc_stat_cpu_ticks(line), Some((350, 75)));
    }

    #[test]
    fn parses_proc_status_meminfo_limits_and_cgroup_cpu() {
        let status = "Name:\trizzdb\nThreads:\t14\nVmHWM:\t   204800 kB\nVmRSS:\t   102400 kB\n";
        let st = parse_proc_status(status);
        assert_eq!(st.threads, Some(14));
        assert_eq!(st.rss_bytes, Some(102_400 * 1024));
        assert_eq!(st.peak_rss_bytes, Some(204_800 * 1024));

        let meminfo = "MemTotal:       16384000 kB\nMemFree:         1000000 kB\nMemAvailable:    8192000 kB\n";
        assert_eq!(
            parse_proc_meminfo(meminfo),
            (Some(16_384_000 * 1024), Some(8_192_000 * 1024))
        );

        let limits = "Limit                     Soft Limit           Hard Limit           Units\n\
                      Max open files            1048576              1048576              files\n";
        assert_eq!(parse_max_open_fds(limits), Some(1_048_576));

        assert_eq!(parse_cgroup_v2_cpu_max("100000 100000\n"), Some(1.0));
        assert_eq!(parse_cgroup_v2_cpu_max("50000 100000\n"), Some(0.5));
        assert_eq!(parse_cgroup_v2_cpu_max("max 100000\n"), None);
    }

    #[test]
    fn classifies_db_directory_files_and_populates_disk_stats() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("000001.run"), vec![0u8; 4096]).expect("run");
        std::fs::write(dir.path().join("wal-000001.log"), vec![0u8; 2048]).expect("wal");
        std::fs::write(dir.path().join("000002.idx"), vec![0u8; 1024]).expect("idx");
        std::fs::write(dir.path().join("000003.fts"), vec![0u8; 512]).expect("fts");
        std::fs::write(dir.path().join("manifest-0001"), vec![0u8; 256]).expect("manifest");

        let collector = SystemCollector::new(Some(dir.path().to_path_buf()), Some(123.45));
        let snap = collector.snapshot(98.5);
        assert_eq!(snap.db_data_bytes, Some(4096));
        assert_eq!(snap.db_wal_bytes, Some(2048));
        assert_eq!(snap.db_index_bytes, Some(1536));
        assert_eq!(snap.db_other_bytes, Some(256));
        assert_eq!(snap.db_total_bytes, Some(4096 + 2048 + 1536 + 256));
        assert_eq!(snap.db_file_count, Some(5));
        assert_eq!(snap.open_ms, Some(123.45));
        assert_eq!(snap.history.len(), 1);
        #[cfg(unix)]
        assert!(snap.disk_total_bytes.is_some_and(|v| v > 0));
    }
}
