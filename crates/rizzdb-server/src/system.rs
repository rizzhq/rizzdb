//! Cgroup-aware resource detection, CLI auto-sizing, and stateless Prometheus process/storage
//! telemetry for `rizzdb-server` (`docs/internals/memory-and-io.md`).
//!
//! All OS/procfs/cgroup/statvfs reads live strictly at the server boundary outside the
//! deterministic engine core (`ADR-0011`), require zero external crates, and degrade gracefully
//! outside Linux or when running without `--data`.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Minimum auto-sized engine memory budget when effective RAM is at least 64 MiB.
const MIN_AUTO_MEMORY_BUDGET: u64 = 32 * 1024 * 1024;
/// Floor for extremely small containers (< 64 MiB).
const FLOOR_TINY_MEMORY_BUDGET: u64 = 8 * 1024 * 1024;
/// Cache TTL for directory walks (`data_dir` size breakdown and `/proc/self/fd` count) so rapid
/// `/metrics` scrapes stay O(1) and non-blocking.
const SLOW_STATS_TTL: Duration = Duration::from_secs(5);
/// Sentinel threshold above which cgroup v1 `memory.limit_in_bytes` means "unlimited" (~1 EiB).
const CGROUP_UNLIMITED_THRESHOLD: u64 = 1u64 << 60;

/// Source of the effective container/host memory limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemorySource {
    /// Tighter container cgroup v2 (`memory.max`) or v1 (`memory.limit_in_bytes`) limit.
    Cgroup,
    /// Host physical memory (`/proc/meminfo` `MemTotal`).
    Host,
    /// Platform or environment without readable host/cgroup memory limits.
    #[default]
    Unknown,
}

impl MemorySource {
    /// Stable lowercase identifier for Prometheus labels, JSON, and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cgroup => "cgroup",
            Self::Host => "host",
            Self::Unknown => "unknown",
        }
    }
}

/// Detected container/host resource ceilings used for auto-sizing and runtime telemetry.
#[derive(Clone, Debug)]
pub struct ResourceLimits {
    /// Effective memory ceiling (`min(host_total, cgroup_limit)`).
    pub effective_memory_bytes: Option<u64>,
    /// Whether `effective_memory_bytes` came from a tighter cgroup limit or host RAM.
    pub memory_source: MemorySource,
    /// Detected finite cgroup memory limit, if any.
    pub cgroup_memory_limit_bytes: Option<u64>,
    /// Detected host physical memory (`MemTotal`), if any.
    pub host_memory_total_bytes: Option<u64>,
    /// Effective available vCPUs after cgroup CPU quota and cpuset bounds.
    pub effective_cpus: f64,
    #[cfg(target_os = "linux")]
    cgroup_v2_dir: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    cgroup_v1_mem_dir: Option<PathBuf>,
}

/// Auto-sized `rizzdb-server` CLI defaults derived from [`ResourceLimits`] (`docs/internals/memory-and-io.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoSizedDefaults {
    /// Default engine `memory_budget` (60% of effective RAM).
    pub memory_budget_bytes: Option<u64>,
    /// Default process soft heap limit (80% of effective RAM).
    pub soft_memory_limit_bytes: Option<u64>,
    /// Default background maintenance worker count (`1..=4`).
    pub workers: usize,
}

impl ResourceLimits {
    /// Returns a placeholder [`ResourceLimits`] without probing the OS (for fuzz harnesses).
    #[must_use]
    pub const fn unknown() -> Self {
        Self {
            effective_memory_bytes: None,
            memory_source: MemorySource::Unknown,
            cgroup_memory_limit_bytes: None,
            host_memory_total_bytes: None,
            effective_cpus: 1.0,
            #[cfg(target_os = "linux")]
            cgroup_v2_dir: None,
            #[cfg(target_os = "linux")]
            cgroup_v1_mem_dir: None,
        }
    }

    /// Probes the current Linux cgroup (v2/v1) and host OS for effective CPU and memory limits.
    #[allow(clippy::disallowed_methods)] // OS startup resource probe outside deterministic core (ADR-0011)
    #[must_use]
    pub fn detect() -> Self {
        let host_cpus = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(1.0);

        #[cfg(target_os = "linux")]
        {
            let host_mem = read_meminfo().and_then(|m| m.total_bytes);
            let cg = detect_linux_cgroup();
            let cgroup_mem = cg.memory_limit_bytes.filter(|&lim| {
                lim > 0
                    && lim < CGROUP_UNLIMITED_THRESHOLD
                    && host_mem.is_none_or(|host| lim < host)
            });
            let (effective_memory_bytes, memory_source) = match (cgroup_mem, host_mem) {
                (Some(cg_lim), _) => (Some(cg_lim), MemorySource::Cgroup),
                (None, Some(host)) => (Some(host), MemorySource::Host),
                (None, None) => (None, MemorySource::Unknown),
            };
            let mut effective_cpus = host_cpus;
            if let Some(quota) = cg.cpu_quota_cpus
                && quota > 0.0
            {
                effective_cpus = effective_cpus.min(quota);
            }
            if let Some(cpuset) = cg.cpuset_cpus
                && cpuset > 0
            {
                effective_cpus = effective_cpus.min(cpuset as f64);
            }
            let effective_cpus = effective_cpus.max(0.1);
            Self {
                effective_memory_bytes,
                memory_source,
                cgroup_memory_limit_bytes: cgroup_mem,
                host_memory_total_bytes: host_mem,
                effective_cpus,
                cgroup_v2_dir: cg.v2_dir,
                cgroup_v1_mem_dir: cg.v1_mem_dir,
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            Self {
                effective_memory_bytes: None,
                memory_source: MemorySource::Unknown,
                cgroup_memory_limit_bytes: None,
                host_memory_total_bytes: None,
                effective_cpus: host_cpus.max(1.0),
            }
        }
    }

    /// Computes conservative container-aware defaults for `rizzdb-server` CLI startup (`docs/internals/memory-and-io.md`).
    #[must_use]
    pub fn auto_sized_defaults(&self) -> AutoSizedDefaults {
        let (memory_budget_bytes, soft_memory_limit_bytes) = match self.effective_memory_bytes {
            Some(eff) if eff > 0 => {
                let sixty_pct = (eff / 100)
                    .saturating_mul(60)
                    .saturating_add((eff % 100).saturating_mul(60) / 100);
                let budget = if eff >= 64 * 1024 * 1024 {
                    sixty_pct.max(MIN_AUTO_MEMORY_BUDGET)
                } else {
                    (eff / 2).max(FLOOR_TINY_MEMORY_BUDGET.min(eff))
                };
                let eighty_pct = (eff / 100)
                    .saturating_mul(80)
                    .saturating_add((eff % 100).saturating_mul(80) / 100);
                let soft = eighty_pct.max(budget);
                (Some(budget), Some(soft))
            }
            _ => (None, None),
        };
        let workers = (self.effective_cpus.floor() as usize).clamp(1, 4);
        AutoSizedDefaults {
            memory_budget_bytes,
            soft_memory_limit_bytes,
            workers,
        }
    }
}

/// Point-in-time process & runtime OS metrics snapshot (stateless counters and gauges).
#[derive(Clone, Debug, Default)]
pub struct ProcessSnapshot {
    /// Server start timestamp in Unix seconds.
    pub start_time_seconds: u64,
    /// Cumulative process user CPU time in seconds.
    pub cpu_user_seconds: Option<f64>,
    /// Cumulative process system/kernel CPU time in seconds.
    pub cpu_system_seconds: Option<f64>,
    /// Cumulative process total CPU time (`user + system`) in seconds.
    pub cpu_total_seconds: Option<f64>,
    /// Resident set size (`VmRSS`) in bytes.
    pub resident_memory_bytes: Option<u64>,
    /// Peak resident set size (`VmHWM`) in bytes.
    pub resident_memory_peak_bytes: Option<u64>,
    /// Current cgroup memory usage (`memory.current` / `memory.usage_in_bytes`), when cgroup-limited.
    pub cgroup_memory_bytes: Option<u64>,
    /// Peak cgroup memory usage (`memory.peak` / `memory.max_usage_in_bytes`), when available.
    pub cgroup_memory_peak_bytes: Option<u64>,
    /// Host `MemAvailable` from `/proc/meminfo` (fallback when not cgroup-limited).
    pub host_memory_available_bytes: Option<u64>,
    /// Currently open file descriptors in this process.
    pub open_fds: Option<u64>,
    /// Soft `RLIMIT_NOFILE` file descriptor limit.
    pub max_fds: Option<u64>,
    /// Active OS threads in this process.
    pub threads: Option<u64>,
}

/// Point-in-time filesystem headroom and `data_dir` file breakdown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageSnapshot {
    /// Total filesystem capacity for `data_dir` via `statvfs`.
    pub disk_total_bytes: Option<u64>,
    /// Unprivileged available filesystem bytes for `data_dir` via `statvfs`.
    pub disk_available_bytes: Option<u64>,
    /// Total bytes across all files in `data_dir`.
    pub db_total_bytes: u64,
    /// Bytes in table/run/blob data files (`.run`, `.tbl`, `.blb`).
    pub db_data_bytes: u64,
    /// Bytes in WAL segments and spares (`wal-*.log`, `wal-*.wal`, `wal-spare-*.spare`).
    pub db_wal_bytes: u64,
    /// Bytes in persisted index files and derived index segments (`.idx`, `.seg`).
    pub db_index_bytes: u64,
    /// Bytes in system/manifest/lock/temp files.
    pub db_other_bytes: u64,
    /// Total regular file count in `data_dir`.
    pub db_files: u64,
}

#[derive(Default)]
struct CachedSlowStats {
    sampled_at: Option<Instant>,
    open_fds: Option<u64>,
    storage: Option<StorageSnapshot>,
}

/// Stateless server-boundary collector for Prometheus `process_*`, `rizzdb_runtime_*`, and
/// `rizzdb_storage_*` metrics (`docs/internals/memory-and-io.md`).
pub struct SystemTelemetry {
    start_time_seconds: u64,
    limits: ResourceLimits,
    data_dir: Option<PathBuf>,
    // lock: leaf — 5s cache for open_fds and data_dir storage scan
    slow_cache: Mutex<CachedSlowStats>,
}

impl SystemTelemetry {
    /// Creates a new telemetry collector for a running server instance.
    #[must_use]
    pub fn new(limits: ResourceLimits, data_dir: Option<PathBuf>) -> Self {
        let start_time_seconds = crate::clock::system_now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self {
            start_time_seconds,
            limits,
            data_dir,
            // lock: leaf — 5s cache for open_fds and data_dir storage scan
            slow_cache: Mutex::new(CachedSlowStats::default()),
        }
    }

    /// Reads process-scoped non-reclaimable working-set memory (`RssAnon` from `/proc/self/status`).
    #[allow(clippy::disallowed_methods)] // OS working-set probe outside deterministic core (ADR-0011)
    #[must_use]
    pub fn process_working_set_bytes(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            read_linux_proc_status().and_then(|st| st.rss_anon_bytes)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Reads cgroup-scoped non-reclaimable working-set memory when `MemorySource::Cgroup`:
    /// - cgroup v2: `memory.current - inactive_file` (fallback `anon + (kernel - slab_reclaimable)`)
    /// - cgroup v1: `memory.usage_in_bytes - total_inactive_file` (fallback `total_rss`/`rss`)
    #[allow(clippy::disallowed_methods)] // OS working-set probe outside deterministic core (ADR-0011)
    #[must_use]
    pub fn cgroup_working_set_bytes(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            if self.limits.memory_source == MemorySource::Cgroup {
                read_linux_cgroup_working_set(
                    self.limits.cgroup_v2_dir.as_deref(),
                    self.limits.cgroup_v1_mem_dir.as_deref(),
                )
            } else {
                None
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Reads non-reclaimable OS/cgroup working-set memory in bytes without running slow
    /// directory scans (`docs/internals/memory-and-io.md`), preferring cgroup working set when `MemorySource::Cgroup` and
    /// falling back to process-scoped `RssAnon`.
    #[must_use]
    pub fn working_set_bytes(&self) -> Option<u64> {
        self.cgroup_working_set_bytes()
            .or_else(|| self.process_working_set_bytes())
    }

    /// Computes effective OS working-set bytes normalized against `soft_limit_bytes` (`docs/internals/memory-and-io.md`).
    ///
    /// In a dedicated container (where `soft_limit_bytes >= 80%` of the cgroup ceiling, including
    /// default auto-sizing), cgroup working set maps 1:1. When a server runs with a smaller
    /// explicit `--soft-memory-limit-*` inside a much larger shared container/VM cgroup, process
    /// `RssAnon` enforces the per-process soft limit while cgroup working set is scaled against
    /// `80%` of the container ceiling so unrelated sibling processes cannot falsely wedge this
    /// server yet genuine container-wide OOM pressure still triggers protection.
    #[must_use]
    pub fn effective_working_set_bytes(&self, soft_limit_bytes: u64) -> Option<u64> {
        let proc_ws = self.process_working_set_bytes();
        let cgroup_ws = self.cgroup_working_set_bytes();
        normalize_working_set_bytes(
            proc_ws,
            cgroup_ws,
            self.limits.memory_source,
            self.limits.effective_memory_bytes,
            soft_limit_bytes,
        )
    }

    /// Collects current process & runtime metrics along with cached slow counters (`open_fds`,
    /// `data_dir` disk/storage breakdown).
    #[allow(clippy::disallowed_methods)] // OS metrics sampling outside deterministic core (ADR-0011)
    #[must_use]
    pub fn snapshot(&self) -> (ProcessSnapshot, Option<StorageSnapshot>) {
        let (open_fds, storage) = self.read_or_refresh_slow_stats();
        let mut proc = ProcessSnapshot {
            start_time_seconds: self.start_time_seconds,
            open_fds,
            max_fds: read_max_fds(),
            ..ProcessSnapshot::default()
        };

        #[cfg(target_os = "linux")]
        {
            if let Some((user_s, sys_s)) = read_linux_proc_cpu_seconds() {
                proc.cpu_user_seconds = Some(user_s);
                proc.cpu_system_seconds = Some(sys_s);
                proc.cpu_total_seconds = Some(user_s + sys_s);
            }
            if let Some(st) = read_linux_proc_status() {
                proc.resident_memory_bytes = st.rss_bytes;
                proc.resident_memory_peak_bytes = st.hwm_bytes;
                proc.threads = st.threads;
            }
            if self.limits.memory_source == MemorySource::Cgroup {
                let (cur, peak) = read_linux_cgroup_memory_usage(
                    self.limits.cgroup_v2_dir.as_deref(),
                    self.limits.cgroup_v1_mem_dir.as_deref(),
                );
                proc.cgroup_memory_bytes = cur;
                proc.cgroup_memory_peak_bytes = peak;
            }
            if let Some(mi) = read_meminfo() {
                proc.host_memory_available_bytes = mi.available_bytes;
            }
        }

        (proc, storage)
    }

    #[allow(clippy::disallowed_methods)] // TTL cache clock & OS directory walk outside deterministic core (ADR-0011)
    fn read_or_refresh_slow_stats(&self) -> (Option<u64>, Option<StorageSnapshot>) {
        let now = crate::clock::now();
        {
            let guard = self
                .slow_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ts) = guard.sampled_at
                && now.duration_since(ts) < SLOW_STATS_TTL
            {
                return (guard.open_fds, guard.storage.clone());
            }
        }
        // Refresh outside the mutex so concurrent scrapes never block on filesystem I/O.
        let open_fds = read_open_fds();
        let storage = self.data_dir.as_deref().map(scan_storage_dir);
        let mut guard = self
            .slow_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.sampled_at = Some(now);
        guard.open_fds = open_fds;
        guard.storage = storage.clone();
        (open_fds, storage)
    }

    /// Appends Prometheus text exposition lines for `process_*`, `rizzdb_runtime_*`, and
    /// `rizzdb_storage_*` to `out`.
    pub fn write_prometheus(&self, out: &mut String) {
        fn prom_u64(out: &mut String, name: &str, kind: &str, help: &str, val: u64) {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            let _ = writeln!(out, "{name} {val}");
        }
        fn prom_f64(out: &mut String, name: &str, kind: &str, help: &str, val: f64) {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            let _ = writeln!(out, "{name} {val:.6}");
        }

        let (p, storage) = self.snapshot();

        // Standard Prometheus Process Collector metrics
        prom_u64(
            out,
            "process_start_time_seconds",
            "gauge",
            "Start time of the server process since unix epoch in seconds.",
            p.start_time_seconds,
        );
        if let Some(v) = p.cpu_total_seconds {
            prom_f64(
                out,
                "process_cpu_seconds_total",
                "counter",
                "Total user and system CPU time spent by the server process in seconds.",
                v,
            );
        }
        if let Some(v) = p.cpu_user_seconds {
            prom_f64(
                out,
                "process_cpu_user_seconds_total",
                "counter",
                "Total user CPU time spent by the server process in seconds.",
                v,
            );
        }
        if let Some(v) = p.cpu_system_seconds {
            prom_f64(
                out,
                "process_cpu_system_seconds_total",
                "counter",
                "Total system CPU time spent by the server process in seconds.",
                v,
            );
        }
        if let Some(v) = p.resident_memory_bytes {
            prom_u64(
                out,
                "process_resident_memory_bytes",
                "gauge",
                "Resident memory size (VmRSS) of the server process in bytes.",
                v,
            );
        }
        if let Some(v) = p.resident_memory_peak_bytes {
            prom_u64(
                out,
                "process_resident_memory_peak_bytes",
                "gauge",
                "Peak resident memory size (VmHWM) of the server process in bytes.",
                v,
            );
        }
        if let Some(v) = p.open_fds {
            prom_u64(
                out,
                "process_open_fds",
                "gauge",
                "Number of open file descriptors held by the server process.",
                v,
            );
        }
        if let Some(v) = p.max_fds {
            prom_u64(
                out,
                "process_max_fds",
                "gauge",
                "Maximum number of open file descriptors (soft RLIMIT_NOFILE).",
                v,
            );
        }
        if let Some(v) = p.threads {
            prom_u64(
                out,
                "process_threads",
                "gauge",
                "Number of OS threads in the server process.",
                v,
            );
        }

        // Effective container/host runtime limits
        let _ = writeln!(
            out,
            "# HELP rizzdb_runtime_info Detected runtime resource source metadata."
        );
        let _ = writeln!(out, "# TYPE rizzdb_runtime_info gauge");
        let _ = writeln!(
            out,
            "rizzdb_runtime_info{{memory_source=\"{}\"}} 1",
            self.limits.memory_source.as_str()
        );
        prom_f64(
            out,
            "rizzdb_runtime_cpu_limit",
            "gauge",
            "Effective available vCPUs after cgroup quota and cpuset limits.",
            self.limits.effective_cpus,
        );
        if let Some(v) = self.limits.effective_memory_bytes {
            prom_u64(
                out,
                "rizzdb_runtime_memory_limit_bytes",
                "gauge",
                "Effective container or host memory ceiling in bytes.",
                v,
            );
        }
        if let Some(v) = p.cgroup_memory_bytes {
            prom_u64(
                out,
                "rizzdb_runtime_cgroup_memory_bytes",
                "gauge",
                "Current cgroup memory usage in bytes.",
                v,
            );
        }
        if let Some(v) = p.cgroup_memory_peak_bytes {
            prom_u64(
                out,
                "rizzdb_runtime_cgroup_memory_peak_bytes",
                "gauge",
                "Peak cgroup memory usage in bytes.",
                v,
            );
        }
        if let Some(v) = p.host_memory_available_bytes {
            prom_u64(
                out,
                "rizzdb_runtime_host_memory_available_bytes",
                "gauge",
                "Host available memory reported by the OS in bytes.",
                v,
            );
        }

        // Storage filesystem & data_dir breakdown
        if let Some(st) = storage {
            if let Some(v) = st.disk_total_bytes {
                prom_u64(
                    out,
                    "rizzdb_storage_disk_total_bytes",
                    "gauge",
                    "Total filesystem capacity of the database data_dir mount in bytes.",
                    v,
                );
            }
            if let Some(v) = st.disk_available_bytes {
                prom_u64(
                    out,
                    "rizzdb_storage_disk_available_bytes",
                    "gauge",
                    "Available filesystem space on the database data_dir mount in bytes.",
                    v,
                );
            }
            prom_u64(
                out,
                "rizzdb_storage_db_total_bytes",
                "gauge",
                "Total on-disk bytes inside the database data_dir.",
                st.db_total_bytes,
            );
            prom_u64(
                out,
                "rizzdb_storage_db_data_bytes",
                "gauge",
                "On-disk bytes used by table, LSM run, and blob data files.",
                st.db_data_bytes,
            );
            prom_u64(
                out,
                "rizzdb_storage_db_wal_bytes",
                "gauge",
                "On-disk bytes used by WAL segments and preallocated spares.",
                st.db_wal_bytes,
            );
            prom_u64(
                out,
                "rizzdb_storage_db_index_bytes",
                "gauge",
                "On-disk bytes used by persisted secondary indexes and derived segments.",
                st.db_index_bytes,
            );
            prom_u64(
                out,
                "rizzdb_storage_db_other_bytes",
                "gauge",
                "On-disk bytes used by manifests, system state, and lock files.",
                st.db_other_bytes,
            );
            prom_u64(
                out,
                "rizzdb_storage_db_files",
                "gauge",
                "Total regular files inside the database data_dir.",
                st.db_files,
            );
        }
    }

    /// Formats `,"process":{...},"runtime":{...},"storage":{...}` JSON fields for `/metrics.json`.
    #[must_use]
    pub fn render_json_fields(&self) -> String {
        let (p, storage) = self.snapshot();
        let opt_u64 = |v: Option<u64>| match v {
            Some(n) => n.to_string(),
            None => "null".to_owned(),
        };
        let opt_f64 = |v: Option<f64>| match v {
            Some(n) if n.is_finite() => format!("{n:.6}"),
            _ => "null".to_owned(),
        };
        let storage_json = match storage {
            Some(st) => format!(
                "{{\"disk_total_bytes\":{},\"disk_available_bytes\":{},\"db_total_bytes\":{},\"db_data_bytes\":{},\"db_wal_bytes\":{},\"db_index_bytes\":{},\"db_other_bytes\":{},\"db_files\":{}}}",
                opt_u64(st.disk_total_bytes),
                opt_u64(st.disk_available_bytes),
                st.db_total_bytes,
                st.db_data_bytes,
                st.db_wal_bytes,
                st.db_index_bytes,
                st.db_other_bytes,
                st.db_files,
            ),
            None => "null".to_owned(),
        };
        format!(
            ",\"process\":{{\"start_time_seconds\":{},\"cpu_seconds_total\":{},\"cpu_user_seconds_total\":{},\"cpu_system_seconds_total\":{},\"resident_memory_bytes\":{},\"resident_memory_peak_bytes\":{},\"open_fds\":{},\"max_fds\":{},\"threads\":{}}},\"runtime\":{{\"memory_source\":\"{}\",\"cpu_limit\":{:.6},\"memory_limit_bytes\":{},\"cgroup_memory_bytes\":{},\"cgroup_memory_peak_bytes\":{},\"host_memory_available_bytes\":{}}},\"storage\":{}",
            p.start_time_seconds,
            opt_f64(p.cpu_total_seconds),
            opt_f64(p.cpu_user_seconds),
            opt_f64(p.cpu_system_seconds),
            opt_u64(p.resident_memory_bytes),
            opt_u64(p.resident_memory_peak_bytes),
            opt_u64(p.open_fds),
            opt_u64(p.max_fds),
            opt_u64(p.threads),
            self.limits.memory_source.as_str(),
            self.limits.effective_cpus,
            opt_u64(self.limits.effective_memory_bytes),
            opt_u64(p.cgroup_memory_bytes),
            opt_u64(p.cgroup_memory_peak_bytes),
            opt_u64(p.host_memory_available_bytes),
            storage_json,
        )
    }
}

#[cfg(unix)]
fn read_max_fds() -> Option<u64> {
    let rlim = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    rlim.current
}

#[cfg(not(unix))]
fn read_max_fds() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS /proc/self/fd entry count outside deterministic core (ADR-0011)
fn read_open_fds() -> Option<u64> {
    // Count directory entries directly without readlink() or buffering paths.
    let iter = fs::read_dir("/proc/self/fd").ok()?;
    let mut count = 0u64;
    for entry in iter {
        if entry.is_ok() {
            count = count.saturating_add(1);
        }
    }
    // Subtract 1 for the `/proc/self/fd` directory descriptor opened by `read_dir` itself.
    Some(count.saturating_sub(1))
}

#[cfg(not(target_os = "linux"))]
fn read_open_fds() -> Option<u64> {
    None
}

/// Classifies a database file name into `(data, wal, index, other)` byte buckets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DbFileBucket {
    Data,
    Wal,
    Index,
    Other,
}

fn classify_db_file(name: &str) -> DbFileBucket {
    if name.starts_with("wal-") || name.ends_with(".wal") || name.ends_with(".spare") {
        DbFileBucket::Wal
    } else if name.ends_with(".run") || name.ends_with(".tbl") || name.ends_with(".blb") {
        DbFileBucket::Data
    } else if name.ends_with(".idx") || name.ends_with(".seg") {
        DbFileBucket::Index
    } else {
        DbFileBucket::Other
    }
}

#[allow(clippy::disallowed_methods)] // OS statvfs + data_dir walk outside deterministic core (ADR-0011)
fn scan_storage_dir(dir: &Path) -> StorageSnapshot {
    let mut snap = StorageSnapshot::default();
    #[cfg(unix)]
    if let Ok(vfs) = rustix::fs::statvfs(dir) {
        let block = if vfs.f_frsize > 0 {
            vfs.f_frsize
        } else {
            vfs.f_bsize
        };
        snap.disk_total_bytes = Some(vfs.f_blocks.saturating_mul(block));
        snap.disk_available_bytes = Some(vfs.f_bavail.saturating_mul(block));
    }

    let mut stack = vec![dir.to_path_buf()];
    let mut dirs_visited = 0usize;
    const MAX_DIRS: usize = 64;
    while let Some(cur) = stack.pop() {
        if dirs_visited >= MAX_DIRS {
            break;
        }
        dirs_visited += 1;
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let len = meta.len();
            snap.db_files = snap.db_files.saturating_add(1);
            snap.db_total_bytes = snap.db_total_bytes.saturating_add(len);
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            match classify_db_file(&name_str) {
                DbFileBucket::Data => snap.db_data_bytes = snap.db_data_bytes.saturating_add(len),
                DbFileBucket::Wal => snap.db_wal_bytes = snap.db_wal_bytes.saturating_add(len),
                DbFileBucket::Index => {
                    snap.db_index_bytes = snap.db_index_bytes.saturating_add(len);
                }
                DbFileBucket::Other => {
                    snap.db_other_bytes = snap.db_other_bytes.saturating_add(len);
                }
            }
        }
    }
    snap
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct LinuxMemInfo {
    total_bytes: Option<u64>,
    available_bytes: Option<u64>,
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS /proc/meminfo read outside deterministic core (ADR-0011)
fn read_meminfo() -> Option<LinuxMemInfo> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    Some(parse_meminfo(&text))
}

#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(text: &str) -> LinuxMemInfo {
    let mut info = LinuxMemInfo::default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            info.total_bytes = parse_proc_kb(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            info.available_bytes = parse_proc_kb(rest);
        }
    }
    info
}

#[cfg(not(target_os = "linux"))]
#[cfg(test)]
#[derive(Default)]
struct LinuxMemInfo {
    total_bytes: Option<u64>,
    available_bytes: Option<u64>,
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_kb(s: &str) -> Option<u64> {
    let kb: u64 = s.split_whitespace().next()?.parse().ok()?;
    Some(kb.saturating_mul(1024))
}

#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
struct LinuxProcStatus {
    rss_bytes: Option<u64>,
    rss_anon_bytes: Option<u64>,
    hwm_bytes: Option<u64>,
    threads: Option<u64>,
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS /proc/self/status read outside deterministic core (ADR-0011)
fn read_linux_proc_status() -> Option<LinuxProcStatus> {
    let text = fs::read_to_string("/proc/self/status").ok()?;
    Some(parse_proc_status(&text))
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status(text: &str) -> LinuxProcStatus {
    let mut out = LinuxProcStatus::default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            out.rss_bytes = parse_proc_kb(rest);
        } else if let Some(rest) = line.strip_prefix("RssAnon:") {
            out.rss_anon_bytes = parse_proc_kb(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            out.hwm_bytes = parse_proc_kb(rest);
        } else if let Some(rest) = line.strip_prefix("Threads:") {
            out.threads = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        }
    }
    out
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS /proc/self/stat read outside deterministic core (ADR-0011)
fn read_linux_proc_cpu_seconds() -> Option<(f64, f64)> {
    let text = fs::read_to_string("/proc/self/stat").ok()?;
    let ticks = rustix::param::clock_ticks_per_second().max(1);
    parse_proc_stat_cpu_seconds(&text, ticks)
}

/// Parses `(utime_secs, stime_secs)` from `/proc/self/stat` (fields 14 and 15, 1-indexed).
#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_cpu_seconds(text: &str, ticks_per_sec: u64) -> Option<(f64, f64)> {
    // Field 2 (`comm`) is enclosed in `(...)` and may itself contain spaces or parentheses.
    let close_paren = text.rfind(')')?;
    let after = text.get(close_paren + 1..)?.trim_start();
    // After `comm`, field 3 (`state`) is index 0; utime (14) is index 11, stime (15) is index 12.
    let mut fields = after.split_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    let denom = ticks_per_sec.max(1) as f64;
    Some((utime as f64 / denom, stime as f64 / denom))
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct LinuxCgroupDetection {
    v2_dir: Option<PathBuf>,
    v1_mem_dir: Option<PathBuf>,
    memory_limit_bytes: Option<u64>,
    cpu_quota_cpus: Option<f64>,
    cpuset_cpus: Option<usize>,
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS cgroup detection outside deterministic core (ADR-0011)
fn detect_linux_cgroup() -> LinuxCgroupDetection {
    let mut out = LinuxCgroupDetection::default();
    let Ok(proc_cg) = fs::read_to_string("/proc/self/cgroup") else {
        return out;
    };
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();

    // 1. Try cgroup v2 unified hierarchy (`0::/<path>`), checking each controller explicitly so
    // hybrid cgroup v1+v2 hosts (e.g., v2 has `pids` while `memory`/`cpu` remain on v1) still fall
    // through to cgroup v1 for any controller not active in v2.
    let mut v2_has_memory = false;
    let mut v2_has_cpu = false;
    let mut v2_has_cpuset = false;
    if let Some(rel_v2) = parse_cgroup_v2_rel_path(&proc_cg) {
        let (mount_root, mount_point) = find_cgroup_v2_mount(&mountinfo)
            .unwrap_or_else(|| ("/".to_owned(), PathBuf::from("/sys/fs/cgroup")));
        let leaf = resolve_cgroup_dir(&mount_point, &mount_root, &rel_v2);
        let ctrls = fs::read_to_string(leaf.join("cgroup.controllers"))
            .or_else(|_| fs::read_to_string(mount_point.join("cgroup.controllers")))
            .unwrap_or_default();
        let has_ctrl = |name: &str| ctrls.split_whitespace().any(|c| c == name);
        v2_has_memory = has_ctrl("memory");
        v2_has_cpu = has_ctrl("cpu");
        v2_has_cpuset = has_ctrl("cpuset");
        if v2_has_memory {
            let mem_limit = walk_cgroup_v2_min_u64_with_dir(&leaf, &mount_point, "memory.max");
            out.memory_limit_bytes = mem_limit.as_ref().map(|(v, _)| *v);
            out.v2_dir = mem_limit.map(|(_, d)| d).or(Some(leaf.clone()));
        }
        if v2_has_cpu {
            out.cpu_quota_cpus = walk_cgroup_v2_min_cpu(&leaf, &mount_point);
        }
        if v2_has_cpuset {
            out.cpuset_cpus = walk_cgroup_v2_cpuset(&leaf, &mount_point);
        }
    }

    // 2. Fall back to cgroup v1 controllers for any resource not active on v2, walking ancestors
    // up to the controller mount point so nested pod/slice limits are enforced.
    if !v2_has_memory && let Some(rel_mem) = parse_cgroup_v1_rel_path(&proc_cg, "memory") {
        let (mount_point, leaf) = find_cgroup_v1_mount_and_dir(&mountinfo, "memory", &rel_mem)
            .unwrap_or_else(|| {
                let root = PathBuf::from("/sys/fs/cgroup/memory");
                let dir = resolve_cgroup_dir(&root, "/", &rel_mem);
                (root, dir)
            });
        let mem_limit =
            walk_cgroup_v2_min_u64_with_dir(&leaf, &mount_point, "memory.limit_in_bytes");
        out.memory_limit_bytes = mem_limit.as_ref().map(|(v, _)| *v);
        out.v1_mem_dir = mem_limit.map(|(_, d)| d).or(Some(leaf));
    }
    if !v2_has_cpu && let Some(rel_cpu) = parse_cgroup_v1_rel_path(&proc_cg, "cpu") {
        let (mount_point, leaf) = find_cgroup_v1_mount_and_dir(&mountinfo, "cpu", &rel_cpu)
            .unwrap_or_else(|| {
                let root = PathBuf::from("/sys/fs/cgroup/cpu");
                let dir = resolve_cgroup_dir(&root, "/", &rel_cpu);
                (root, dir)
            });
        out.cpu_quota_cpus = walk_cgroup_v1_min_cpu(&leaf, &mount_point);
    }
    if !v2_has_cpuset && let Some(rel_cpuset) = parse_cgroup_v1_rel_path(&proc_cg, "cpuset") {
        let (mount_point, leaf) = find_cgroup_v1_mount_and_dir(&mountinfo, "cpuset", &rel_cpuset)
            .unwrap_or_else(|| {
                let root = PathBuf::from("/sys/fs/cgroup/cpuset");
                let dir = resolve_cgroup_dir(&root, "/", &rel_cpuset);
                (root, dir)
            });
        out.cpuset_cpus = walk_cgroup_v1_cpuset(&leaf, &mount_point);
    }
    out
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS cgroup memory counters outside deterministic core (ADR-0011)
fn read_linux_cgroup_memory_usage(
    v2_dir: Option<&Path>,
    v1_mem_dir: Option<&Path>,
) -> (Option<u64>, Option<u64>) {
    if let Some(dir) = v2_dir {
        let cur = read_cgroup_u64(&dir.join("memory.current"))
            .or_else(|| read_cgroup_u64(Path::new("/sys/fs/cgroup/memory.current")));
        let peak = read_cgroup_u64(&dir.join("memory.peak"))
            .or_else(|| read_cgroup_u64(Path::new("/sys/fs/cgroup/memory.peak")));
        return (cur, peak);
    }
    if let Some(dir) = v1_mem_dir {
        let cur = read_cgroup_u64(&dir.join("memory.usage_in_bytes"))
            .or_else(|| read_cgroup_u64(Path::new("/sys/fs/cgroup/memory/memory.usage_in_bytes")));
        let peak = read_cgroup_u64(&dir.join("memory.max_usage_in_bytes")).or_else(|| {
            read_cgroup_u64(Path::new("/sys/fs/cgroup/memory/memory.max_usage_in_bytes"))
        });
        return (cur, peak);
    }
    (None, None)
}

#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_stat_key(stat_text: &str, key: &str) -> Option<u64> {
    for line in stat_text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some(key) {
            return parts.next()?.parse::<u64>().ok();
        }
    }
    None
}

/// Combines process-scoped `RssAnon` (`proc_ws`) with cgroup-scoped working set (`cgroup_ws`),
/// scaling cgroup pressure against `max(soft_limit_bytes, 80% * cgroup_limit)` so dedicated
/// containers map 1:1 while servers given a smaller explicit `--soft-memory-limit-*` inside a
/// larger shared container/VM cgroup are not falsely wedged by sibling processes yet still shed
/// load before a genuine container-wide OOM (`docs/internals/memory-and-io.md`).
fn normalize_working_set_bytes(
    proc_ws: Option<u64>,
    cgroup_ws: Option<u64>,
    source: MemorySource,
    cgroup_limit: Option<u64>,
    soft_limit_bytes: u64,
) -> Option<u64> {
    let scaled_cgroup = match (source, cgroup_ws) {
        (MemorySource::Cgroup, Some(cg)) => {
            if let Some(limit) = cgroup_limit
                && limit > 0
                && soft_limit_bytes > 0
            {
                let cgroup_soft = ((limit as u128 * 80) / 100).max(soft_limit_bytes as u128);
                Some(((cg as u128 * soft_limit_bytes as u128) / cgroup_soft) as u64)
            } else {
                Some(cg)
            }
        }
        _ => None,
    };
    match (proc_ws, scaled_cgroup) {
        (Some(p), Some(c)) => Some(p.max(c)),
        (Some(p), None) => Some(p),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}

/// Computes non-reclaimable cgroup v2 working-set bytes (`docs/internals/memory-and-io.md`):
/// prefers `memory.current - inactive_file`, falling back to
/// `anon + (kernel - slab_reclaimable)` if `memory.current` or `inactive_file` is absent
/// (`kernel` already includes socket buffers on Linux 5.18+).
/// Never returns raw `memory.current` conflated with reclaimable page cache.
#[cfg(any(target_os = "linux", test))]
fn compute_cgroup_v2_working_set(current: Option<u64>, stat_text: &str) -> Option<u64> {
    if let (Some(cur), Some(inactive_file)) =
        (current, parse_cgroup_stat_key(stat_text, "inactive_file"))
    {
        return Some(cur.saturating_sub(inactive_file));
    }
    let anon = parse_cgroup_stat_key(stat_text, "anon")?;
    let kernel = parse_cgroup_stat_key(stat_text, "kernel").unwrap_or(0);
    let slab_reclaimable = parse_cgroup_stat_key(stat_text, "slab_reclaimable").unwrap_or(0);
    Some(anon.saturating_add(kernel.saturating_sub(slab_reclaimable)))
}

/// Computes non-reclaimable cgroup v1 working-set bytes (`docs/internals/memory-and-io.md`):
/// prefers `memory.usage_in_bytes - total_inactive_file` (or `inactive_file`), falling back to
/// `total_rss`/`rss` if `inactive_file` keys are absent. Never returns raw `memory.usage_in_bytes`.
#[cfg(any(target_os = "linux", test))]
fn compute_cgroup_v1_working_set(usage: Option<u64>, stat_text: &str) -> Option<u64> {
    if let Some(cur) = usage
        && let Some(inactive) = parse_cgroup_stat_key(stat_text, "total_inactive_file")
            .or_else(|| parse_cgroup_stat_key(stat_text, "inactive_file"))
    {
        return Some(cur.saturating_sub(inactive));
    }
    parse_cgroup_stat_key(stat_text, "total_rss")
        .or_else(|| parse_cgroup_stat_key(stat_text, "rss"))
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS cgroup working-set probe outside deterministic core (ADR-0011)
fn read_cgroup_v2_dir_working_set(dir: &Path) -> Option<u64> {
    let stat = fs::read_to_string(dir.join("memory.stat")).ok()?;
    let cur = read_cgroup_u64(&dir.join("memory.current"));
    compute_cgroup_v2_working_set(cur, &stat)
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS cgroup working-set probe outside deterministic core (ADR-0011)
fn read_cgroup_v1_dir_working_set(dir: &Path) -> Option<u64> {
    let stat = fs::read_to_string(dir.join("memory.stat")).ok()?;
    let cur = read_cgroup_u64(&dir.join("memory.usage_in_bytes"));
    compute_cgroup_v1_working_set(cur, &stat)
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS cgroup working-set probe outside deterministic core (ADR-0011)
fn read_linux_cgroup_working_set(v2_dir: Option<&Path>, v1_mem_dir: Option<&Path>) -> Option<u64> {
    if let Some(dir) = v2_dir {
        return read_cgroup_v2_dir_working_set(dir);
    }
    if let Some(dir) = v1_mem_dir {
        return read_cgroup_v1_dir_working_set(dir);
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_v2_rel_path(proc_cgroup: &str) -> Option<String> {
    for line in proc_cgroup.lines() {
        if let Some(path) = line.strip_prefix("0::") {
            return Some(path.trim().to_owned());
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_v1_rel_path(proc_cgroup: &str, controller: &str) -> Option<String> {
    for line in proc_cgroup.lines() {
        let mut parts = line.splitn(3, ':');
        let Some(_id) = parts.next() else {
            continue;
        };
        let Some(controllers) = parts.next() else {
            continue;
        };
        let Some(path) = parts.next() else {
            continue;
        };
        if controllers.split(',').any(|c| c == controller) {
            return Some(path.trim().to_owned());
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn find_cgroup_v2_mount(mountinfo: &str) -> Option<(String, PathBuf)> {
    for line in mountinfo.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let mut post_fields = post.split_whitespace();
        let Some(fs_type) = post_fields.next() else {
            continue;
        };
        if fs_type != "cgroup2" {
            continue;
        }
        let pre_fields: Vec<&str> = pre.split_whitespace().collect();
        if pre_fields.len() >= 5 {
            return Some((pre_fields[3].to_owned(), PathBuf::from(pre_fields[4])));
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn find_cgroup_v1_mount_and_dir(
    mountinfo: &str,
    controller: &str,
    rel_path: &str,
) -> Option<(PathBuf, PathBuf)> {
    for line in mountinfo.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let mut post_fields = post.split_whitespace();
        let Some(fs_type) = post_fields.next() else {
            continue;
        };
        if fs_type != "cgroup" {
            continue;
        }
        let _source = post_fields.next();
        let opts = post_fields.next().unwrap_or("");
        if !opts.split(',').any(|o| o == controller) {
            continue;
        }
        let pre_fields: Vec<&str> = pre.split_whitespace().collect();
        if pre_fields.len() >= 5 {
            let root = pre_fields[3];
            let mount_point = PathBuf::from(pre_fields[4]);
            let leaf = resolve_cgroup_dir(&mount_point, root, rel_path);
            return Some((mount_point, leaf));
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
#[allow(clippy::disallowed_methods)] // OS cgroup mount path check outside deterministic core (ADR-0011)
fn resolve_cgroup_dir(mount_point: &Path, mount_root: &str, proc_rel_path: &str) -> PathBuf {
    // Handle cgroup namespaces where `mount_root` is a path-component prefix of `proc_rel_path`.
    let trimmed = if mount_root != "/" {
        let clean_root = mount_root.trim_end_matches('/');
        if proc_rel_path == clean_root {
            ""
        } else if let Some(rest) = proc_rel_path.strip_prefix(clean_root)
            && rest.starts_with('/')
        {
            rest
        } else {
            proc_rel_path
        }
    } else {
        proc_rel_path
    };
    let sub = trimmed.trim_start_matches('/');
    if sub.is_empty() {
        mount_point.to_path_buf()
    } else {
        let candidate = mount_point.join(sub);
        if candidate.exists() {
            candidate
        } else {
            mount_point.to_path_buf()
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "max" || trimmed == "-1" {
        return None;
    }
    let val: u64 = trimmed.parse().ok()?;
    if val >= CGROUP_UNLIMITED_THRESHOLD {
        return None;
    }
    Some(val)
}

#[cfg(any(target_os = "linux", test))]
#[allow(clippy::disallowed_methods)] // OS cgroup file read outside deterministic core (ADR-0011)
fn read_cgroup_u64(path: &Path) -> Option<u64> {
    let raw = fs::read_to_string(path).ok()?;
    parse_cgroup_u64(&raw)
}

#[cfg(any(target_os = "linux", test))]
fn walk_cgroup_v2_min_u64_with_dir(
    leaf: &Path,
    root: &Path,
    file_name: &str,
) -> Option<(u64, PathBuf)> {
    let mut best: Option<(u64, PathBuf)> = None;
    let mut cur = leaf;
    loop {
        if let Some(v) = read_cgroup_u64(&cur.join(file_name)) {
            let replace = match &best {
                None => true,
                Some((b, _)) => v < *b,
            };
            if replace {
                best = Some((v, cur.to_path_buf()));
            }
        }
        if cur == root {
            break;
        }
        match cur.parent() {
            Some(p) if p.starts_with(root) => cur = p,
            _ => break,
        }
    }
    best
}

#[cfg(test)]
fn walk_cgroup_v2_min_u64(leaf: &Path, root: &Path, file_name: &str) -> Option<u64> {
    walk_cgroup_v2_min_u64_with_dir(leaf, root, file_name).map(|(v, _)| v)
}

#[cfg(any(target_os = "linux", test))]
fn parse_cpu_quota_v2(raw: &str) -> Option<f64> {
    let mut parts = raw.split_whitespace();
    let quota_s = parts.next()?;
    let period_s = parts.next()?;
    if quota_s == "max" {
        return None;
    }
    let quota: i64 = quota_s.parse().ok()?;
    let period: i64 = period_s.parse().ok()?;
    if quota > 0 && period > 0 {
        Some(quota as f64 / period as f64)
    } else {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_cpu_quota_v1(quota_raw: &str, period_raw: &str) -> Option<f64> {
    let quota: i64 = quota_raw.trim().parse().ok()?;
    let period: i64 = period_raw.trim().parse().ok()?;
    if quota > 0 && period > 0 {
        Some(quota as f64 / period as f64)
    } else {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
#[allow(clippy::disallowed_methods)] // OS cgroup cpu.max ancestor walk outside deterministic core (ADR-0011)
fn walk_cgroup_v2_min_cpu(leaf: &Path, root: &Path) -> Option<f64> {
    let mut best: Option<f64> = None;
    let mut cur = leaf;
    loop {
        if let Ok(raw) = fs::read_to_string(cur.join("cpu.max"))
            && let Some(v) = parse_cpu_quota_v2(&raw)
        {
            best = Some(best.map_or(v, |b| b.min(v)));
        }
        if cur == root {
            break;
        }
        match cur.parent() {
            Some(p) if p.starts_with(root) => cur = p,
            _ => break,
        }
    }
    best
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS cgroup v1 cpu.cfs_quota_us ancestor walk outside deterministic core (ADR-0011)
fn walk_cgroup_v1_min_cpu(leaf: &Path, root: &Path) -> Option<f64> {
    let mut best: Option<f64> = None;
    let mut cur = leaf;
    loop {
        if let (Ok(q), Ok(p)) = (
            fs::read_to_string(cur.join("cpu.cfs_quota_us")),
            fs::read_to_string(cur.join("cpu.cfs_period_us")),
        ) && let Some(v) = parse_cpu_quota_v1(&q, &p)
        {
            best = Some(best.map_or(v, |b| b.min(v)));
        }
        if cur == root {
            break;
        }
        match cur.parent() {
            Some(p) if p.starts_with(root) => cur = p,
            _ => break,
        }
    }
    best
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // OS cgroup cpuset walk outside deterministic core (ADR-0011)
fn walk_cgroup_v2_cpuset(leaf: &Path, root: &Path) -> Option<usize> {
    let mut cur = leaf;
    loop {
        for name in ["cpuset.cpus.effective", "cpuset.cpus"] {
            if let Ok(raw) = fs::read_to_string(cur.join(name))
                && let Some(n) = parse_cpuset_count(&raw)
            {
                return Some(n);
            }
        }
        if cur == root {
            break;
        }
        match cur.parent() {
            Some(p) if p.starts_with(root) => cur = p,
            _ => break,
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn walk_cgroup_v1_cpuset(leaf: &Path, root: &Path) -> Option<usize> {
    walk_cgroup_v2_cpuset(leaf, root)
}

/// Counts CPUs in a Linux cpuset range list such as `"0-3,6,8-9"`.
#[cfg(any(target_os = "linux", test))]
fn parse_cpuset_count(raw: &str) -> Option<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut total = 0usize;
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a, b)) = part.split_once('-') {
            let start: usize = a.trim().parse().ok()?;
            let end: usize = b.trim().parse().ok()?;
            if end < start {
                return None;
            }
            total = total.saturating_add(end - start + 1);
        } else {
            let _: usize = part.parse().ok()?;
            total = total.saturating_add(1);
        }
    }
    (total > 0).then_some(total)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // temp fixture dirs for cgroup/storage unit tests
mod tests {
    use super::*;

    #[test]
    fn auto_sized_defaults_scale_across_container_sizes() {
        let mk = |mem_mib: Option<u64>, cpus: f64| ResourceLimits {
            effective_memory_bytes: mem_mib.map(|m| m * 1024 * 1024),
            memory_source: if mem_mib.is_some() {
                MemorySource::Cgroup
            } else {
                MemorySource::Unknown
            },
            cgroup_memory_limit_bytes: mem_mib.map(|m| m * 1024 * 1024),
            host_memory_total_bytes: None,
            effective_cpus: cpus,
            #[cfg(target_os = "linux")]
            cgroup_v2_dir: None,
            #[cfg(target_os = "linux")]
            cgroup_v1_mem_dir: None,
        };

        // Tiny 256 MiB container: 60% budget (~153.6 MiB), 80% soft (~204.8 MiB), 1 worker
        let d256 = mk(Some(256), 0.5).auto_sized_defaults();
        assert_eq!(d256.memory_budget_bytes, Some(256 * 1024 * 1024 * 60 / 100));
        assert_eq!(
            d256.soft_memory_limit_bytes,
            Some(256 * 1024 * 1024 * 80 / 100)
        );
        assert_eq!(d256.workers, 1);

        // 1 GiB VM (e.g. e2-micro): ~614 MiB budget, ~819 MiB soft limit, 2 workers
        let d1g = mk(Some(1024), 2.0).auto_sized_defaults();
        assert_eq!(d1g.memory_budget_bytes, Some(1024 * 1024 * 1024 * 60 / 100));
        assert_eq!(
            d1g.soft_memory_limit_bytes,
            Some(1024 * 1024 * 1024 * 80 / 100)
        );
        assert_eq!(d1g.workers, 2);

        // 16 GiB pod on 16 vCPUs: 60% budget, 80% soft limit, workers capped at 4
        let d16g = mk(Some(16 * 1024), 16.0).auto_sized_defaults();
        assert_eq!(
            d16g.memory_budget_bytes,
            Some(16 * 1024 * 1024 * 1024 * 60 / 100)
        );
        assert_eq!(d16g.workers, 4);

        // Extremely small 48 MiB container: stays safely at half (24 MiB) rather than 32 MiB floor
        let d48 = mk(Some(48), 1.0).auto_sized_defaults();
        assert_eq!(d48.memory_budget_bytes, Some(24 * 1024 * 1024));
        assert_eq!(
            d48.soft_memory_limit_bytes,
            Some(48 * 1024 * 1024 * 80 / 100)
        );

        // Unknown platform: no auto memory override, 1+ workers
        let dunk = mk(None, 3.0).auto_sized_defaults();
        assert_eq!(dunk.memory_budget_bytes, None);
        assert_eq!(dunk.soft_memory_limit_bytes, None);
        assert_eq!(dunk.workers, 3);
    }

    #[test]
    fn parsers_handle_proc_and_cgroup_edge_cases() {
        // /proc/self/stat with spaces and parens inside comm
        let stat = "42 (rizzdb (srv)) S 1 42 42 0 -1 4194304 100 0 0 0 250 50 0 0 20 0 4 0 1000";
        let (u, s) = parse_proc_stat_cpu_seconds(stat, 100).unwrap();
        assert!((u - 2.5).abs() < 1e-9);
        assert!((s - 0.5).abs() < 1e-9);

        let status =
            "Name:\trizzdb-server\nVmHWM:\t   65536 kB\nVmRSS:\t   32768 kB\nThreads:\t7\n";
        let st = parse_proc_status(status);
        assert_eq!(st.rss_bytes, Some(32 * 1024 * 1024));
        assert_eq!(st.hwm_bytes, Some(64 * 1024 * 1024));
        assert_eq!(st.threads, Some(7));

        let meminfo =
            "MemTotal:       1048576 kB\nMemFree:         200000 kB\nMemAvailable:    524288 kB\n";
        let mi = parse_meminfo(meminfo);
        assert_eq!(mi.total_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(mi.available_bytes, Some(512 * 1024 * 1024));

        assert_eq!(parse_cgroup_u64("max\n"), None);
        assert_eq!(parse_cgroup_u64("-1\n"), None);
        assert_eq!(parse_cgroup_u64("9223372036854771712\n"), None);
        assert_eq!(parse_cgroup_u64("536870912\n"), Some(536_870_912));

        assert_eq!(parse_cpu_quota_v2("max 100000\n"), None);
        assert_eq!(parse_cpu_quota_v2("50000 100000\n"), Some(0.5));
        assert_eq!(parse_cpu_quota_v2("250000 100000\n"), Some(2.5));
        assert_eq!(parse_cpu_quota_v1("-1", "100000"), None);
        assert_eq!(parse_cpu_quota_v1("150000", "100000"), Some(1.5));

        assert_eq!(parse_cpuset_count("0-3,6,8-9\n"), Some(7));
        assert_eq!(parse_cpuset_count("0"), Some(1));
        assert_eq!(parse_cpuset_count(""), None);
    }

    #[test]
    fn cgroup_v2_ancestor_walk_picks_tightest_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let parent = root.join("kubepods.slice");
        let leaf = parent.join("pod123.scope");
        fs::create_dir_all(&leaf).unwrap();

        fs::write(root.join("memory.max"), "max\n").unwrap();
        fs::write(parent.join("memory.max"), "1073741824\n").unwrap();
        fs::write(leaf.join("memory.max"), "max\n").unwrap();
        assert_eq!(
            walk_cgroup_v2_min_u64(&leaf, root, "memory.max"),
            Some(1024 * 1024 * 1024)
        );

        // Tighter leaf overrides parent
        fs::write(leaf.join("memory.max"), "536870912\n").unwrap();
        assert_eq!(
            walk_cgroup_v2_min_u64(&leaf, root, "memory.max"),
            Some(512 * 1024 * 1024)
        );

        fs::write(parent.join("cpu.max"), "200000 100000\n").unwrap();
        fs::write(leaf.join("cpu.max"), "max 100000\n").unwrap();
        assert_eq!(walk_cgroup_v2_min_cpu(&leaf, root), Some(2.0));
        fs::write(leaf.join("cpu.max"), "50000 100000\n").unwrap();
        assert_eq!(walk_cgroup_v2_min_cpu(&leaf, root), Some(0.5));
    }

    #[test]
    fn classify_and_scan_storage_dir_matches_rizzdb_file_layout() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("00000000000000000001.run"), vec![0u8; 100]).unwrap();
        fs::write(dir.path().join("00000000000000000002.tbl"), vec![0u8; 50]).unwrap();
        fs::write(dir.path().join("00000000000000000003.blb"), vec![0u8; 25]).unwrap();
        fs::write(
            dir.path().join("wal-00000000000000000001.log"),
            vec![0u8; 40],
        )
        .unwrap();
        fs::write(
            dir.path().join("wal-spare-00000000000000000001.spare"),
            vec![0u8; 10],
        )
        .unwrap();
        fs::write(dir.path().join("00000000000000000004.seg"), vec![0u8; 30]).unwrap();
        fs::write(dir.path().join("00000000000000000005.idx"), vec![0u8; 15]).unwrap();
        fs::write(dir.path().join("00000000000000000006.sys"), vec![0u8; 12]).unwrap();

        let snap = scan_storage_dir(dir.path());
        assert_eq!(snap.db_files, 8);
        assert_eq!(snap.db_data_bytes, 175);
        assert_eq!(snap.db_wal_bytes, 50);
        assert_eq!(snap.db_index_bytes, 45);
        assert_eq!(snap.db_other_bytes, 12);
        assert_eq!(snap.db_total_bytes, 282);
        #[cfg(unix)]
        {
            assert!(snap.disk_total_bytes.unwrap_or(0) > 0);
            assert!(snap.disk_available_bytes.is_some());
        }
    }

    #[test]
    fn working_set_parsers_exclude_reclaimable_page_cache() {
        // 1. cgroup v2: 1 GiB memory.current with 900 MiB reclaimable inactive_file -> 124 MiB working set.
        let v2_stat = "\
anon 110000000
file 960000000
inactive_file 943718400
active_file 16281600
kernel 20000000
slab_reclaimable 12000000
sock 1000000
";
        let v2_ws = compute_cgroup_v2_working_set(Some(1024 * 1024 * 1024), v2_stat);
        assert_eq!(
            v2_ws,
            Some(1024 * 1024 * 1024 - 943_718_400),
            "cgroup v2 must subtract inactive_file so page cache never triggers false pressure"
        );
        // Without memory.current or inactive_file, falls back to anon + (kernel - slab_reclaimable).
        assert_eq!(
            compute_cgroup_v2_working_set(None, v2_stat),
            Some(110_000_000 + (20_000_000 - 12_000_000))
        );
        // Raw memory.current with empty stat never leaks through as working set.
        assert_eq!(compute_cgroup_v2_working_set(Some(1 << 30), ""), None);

        // 2. cgroup v1: 1 GiB usage_in_bytes with 850 MiB total_inactive_file -> 174 MiB working set.
        let v1_stat = "\
cache 900000000
rss 150000000
inactive_file 400000000
total_inactive_file 891289600
total_rss 155000000
";
        let v1_ws = compute_cgroup_v1_working_set(Some(1024 * 1024 * 1024), v1_stat);
        assert_eq!(
            v1_ws,
            Some(1024 * 1024 * 1024 - 891_289_600),
            "cgroup v1 must prefer total_inactive_file subtraction"
        );
        assert_eq!(
            compute_cgroup_v1_working_set(None, v1_stat),
            Some(155_000_000)
        );
        assert_eq!(compute_cgroup_v1_working_set(Some(1 << 30), ""), None);

        // 3. Non-cgroup /proc/self/status fallback reads RssAnon and ignores RssFile/VmRSS page cache.
        let status = "\
Name:\trizzdb-server
VmHWM:\t  900000 kB
VmRSS:\t  850000 kB
RssAnon:\t   65536 kB
RssFile:\t  784464 kB
Threads:\t6
";
        let parsed = parse_proc_status(status);
        assert_eq!(parsed.rss_bytes, Some(850_000 * 1024));
        assert_eq!(parsed.rss_anon_bytes, Some(65_536 * 1024));

        // 4. Dual-ceiling normalization:
        //    - Dedicated 1 GiB container (auto soft limit = 80% = 819.2 MiB): cgroup working set maps 1:1.
        let one_gib = 1024u64 << 20;
        let auto_soft = (one_gib * 80) / 100;
        assert_eq!(
            normalize_working_set_bytes(
                Some(50 << 20),
                Some(700 << 20),
                MemorySource::Cgroup,
                Some(one_gib),
                auto_soft,
            ),
            Some(700 << 20),
        );
        //    - Shared 16 GiB container with 512 MiB per-process soft limit: 4 GiB sibling usage
        //      scales to 4 / 12.8 = 31.25% of 512 MiB (160 MiB), not falsely wedging the server,
        //      while 12.8 GiB container usage still hits 100% (512 MiB) to protect against OOM.
        let sixteen_gib = 16u64 << 30;
        let small_soft = 512u64 << 20;
        assert_eq!(
            normalize_working_set_bytes(
                Some(20 << 20),
                Some(4u64 << 30),
                MemorySource::Cgroup,
                Some(sixteen_gib),
                small_soft,
            ),
            Some(160 << 20),
        );
        assert_eq!(
            normalize_working_set_bytes(
                Some(20 << 20),
                Some((sixteen_gib * 80) / 100),
                MemorySource::Cgroup,
                Some(sixteen_gib),
                small_soft,
            ),
            Some(small_soft),
        );
        //    - Non-cgroup host ignores cgroup working set and uses process RssAnon only.
        assert_eq!(
            normalize_working_set_bytes(
                Some(20 << 20),
                Some(8u64 << 30),
                MemorySource::Host,
                Some(sixteen_gib),
                small_soft,
            ),
            Some(20 << 20),
        );
    }
}
