//! Optional compile-time process CPU overhead telemetry (`cpu-stats`) and
//! on-demand `SIGPROF` call-stack flamegraph profiler (`cpu-profiling`).
//!
//! Zero business-crate code changes are required:
//! - Default build: all functions compile down to zero-cost `None` / `ProfilingDisabled`.
//! - `--features cpu-stats`: populates [`CpuOverheadSnapshot`] via POSIX `getrusage` + OS task info.
//! - `--features cpu-profiling`: enables on-demand [`capture_cpu_profile`] generating interactive
//!   Flamegraph SVG, Speedscope/Pyroscope folded stacks, and per-module/function CPU attribution.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ObservabilityCapabilities {
    pub prometheus: bool,
    pub cpu_stats: bool,
    pub cpu_profiling: bool,
    pub otlp: bool,
}

impl ObservabilityCapabilities {
    pub const fn current() -> Self {
        Self {
            prometheus: cfg!(feature = "prometheus"),
            cpu_stats: cfg!(feature = "cpu-stats"),
            cpu_profiling: cfg!(feature = "cpu-profiling"),
            otlp: cfg!(feature = "otlp"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CpuOverheadSnapshot {
    /// Total process CPU utilization across all cores (`0.0 .. logical_cores * 100.0`).
    pub total_cpu_pct: f64,
    /// Process CPU utilization normalized across logical cores (`0.0 .. 100.0`).
    pub normalized_cpu_pct: f64,
    /// User-space CPU `%` (codecs, SRTP/DTLS crypto, RTP packetization, muxing).
    pub user_cpu_pct: f64,
    /// Kernel-space CPU `%` (UDP/TCP socket syscalls, kqueue/epoll).
    pub system_cpu_pct: f64,
    /// Cumulative user CPU milliseconds consumed since process start.
    pub user_time_ms: u64,
    /// Cumulative kernel CPU milliseconds consumed since process start.
    pub system_time_ms: u64,
    /// Current resident set size (RSS) in bytes.
    pub rss_bytes: u64,
    /// Peak resident set size (`ru_maxrss`) in bytes.
    pub peak_rss_bytes: u64,
    /// Current OS thread count in this process (`0` if unavailable on platform).
    pub thread_count: usize,
    /// Voluntary context switches per second (I/O / channel waits).
    pub voluntary_csw_per_sec: f64,
    /// Involuntary context switches per second (preemption under CPU contention).
    pub involuntary_csw_per_sec: f64,
    /// Logical CPU core count on host.
    pub logical_cores: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CpuModuleShare {
    pub module: String,
    pub label: String,
    pub samples: u64,
    pub pct: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CpuFunctionHotspot {
    pub symbol: String,
    pub module: String,
    pub self_samples: u64,
    pub self_pct: f64,
    pub cumulative_samples: u64,
    pub cumulative_pct: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CpuThreadShare {
    pub thread_name: String,
    pub samples: u64,
    pub pct: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CpuProfileReport {
    pub captured_at_unix_ms: u64,
    pub duration_ms: u64,
    pub frequency_hz: u32,
    pub total_samples: u64,
    pub idle: bool,
    pub cpu_before: Option<CpuOverheadSnapshot>,
    pub cpu_after: Option<CpuOverheadSnapshot>,
    pub module_breakdown: Vec<CpuModuleShare>,
    pub top_functions: Vec<CpuFunctionHotspot>,
    pub thread_breakdown: Vec<CpuThreadShare>,
    /// Interactive Inferno SVG flamegraph (`width="100%"` fluid layout; empty when `total_samples == 0`).
    pub flamegraph_svg: String,
    /// Collapsed stack format compatible with Speedscope, FlameGraph & Pyroscope.
    pub folded_stacks: String,
    /// Native Mozilla Firefox Profiler (`profiler.firefox.com`) processed profile JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firefox_profile: Option<serde_json::Value>,
}

// ============================================================================
// Layer 1: Lightweight Real-Time Process CPU Sampler (`cpu-stats`)
// ============================================================================

#[cfg(feature = "cpu-stats")]
mod stats_imp {
    use std::{sync::Mutex, time::Instant};

    use super::CpuOverheadSnapshot;

    #[derive(Debug, Clone, Copy, Default)]
    struct RawProcessUsage {
        user_usec: u64,
        sys_usec: u64,
        rss_bytes: u64,
        peak_rss_bytes: u64,
        thread_count: usize,
        voluntary_csw: u64,
        involuntary_csw: u64,
    }

    #[cfg(unix)]
    fn read_raw_usage() -> RawProcessUsage {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        if rc != 0 {
            return RawProcessUsage::default();
        }

        let user_usec = (usage.ru_utime.tv_sec.max(0) as u64)
            .saturating_mul(1_000_000)
            .saturating_add(usage.ru_utime.tv_usec.max(0) as u64);
        let sys_usec = (usage.ru_stime.tv_sec.max(0) as u64)
            .saturating_mul(1_000_000)
            .saturating_add(usage.ru_stime.tv_usec.max(0) as u64);

        #[cfg(target_os = "macos")]
        let peak_rss_bytes = usage.ru_maxrss.max(0) as u64;
        #[cfg(not(target_os = "macos"))]
        let peak_rss_bytes = (usage.ru_maxrss.max(0) as u64).saturating_mul(1024);

        let (rss_bytes, thread_count) = read_live_rss_and_threads(peak_rss_bytes);

        RawProcessUsage {
            user_usec,
            sys_usec,
            rss_bytes,
            peak_rss_bytes,
            thread_count,
            voluntary_csw: usage.ru_nvcsw.max(0) as u64,
            involuntary_csw: usage.ru_nivcsw.max(0) as u64,
        }
    }

    #[cfg(not(unix))]
    fn read_raw_usage() -> RawProcessUsage {
        RawProcessUsage::default()
    }

    #[cfg(target_os = "macos")]
    fn read_live_rss_and_threads(fallback_rss: u64) -> (u64, usize) {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let expected = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let ret = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                &mut info as *mut _ as *mut libc::c_void,
                expected,
            )
        };
        if ret == expected {
            (info.pti_resident_size, info.pti_threadnum.max(0) as usize)
        } else {
            (fallback_rss, 0)
        }
    }

    #[cfg(target_os = "linux")]
    fn read_live_rss_and_threads(fallback_rss: u64) -> (u64, usize) {
        let mut rss = fallback_rss;
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm")
            && let Some(resident_pages) = statm.split_whitespace().nth(1)
            && let Ok(pages) = resident_pages.parse::<u64>()
        {
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
            rss = pages.saturating_mul(page_size);
        }
        let mut threads = 0usize;
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("Threads:")
                    && let Ok(n) = rest.trim().parse::<usize>()
                {
                    threads = n;
                    break;
                }
            }
        }
        (rss, threads)
    }

    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "linux")))]
    fn read_live_rss_and_threads(fallback_rss: u64) -> (u64, usize) {
        (fallback_rss, 0)
    }

    #[derive(Debug)]
    struct SamplerInner {
        last_at: Instant,
        last_raw: RawProcessUsage,
        logical_cores: usize,
        cached: CpuOverheadSnapshot,
    }

    #[derive(Debug)]
    pub struct CpuSampler {
        inner: Mutex<SamplerInner>,
    }

    impl Default for CpuSampler {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CpuSampler {
        pub fn new() -> Self {
            let logical_cores = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .max(1);
            let raw = read_raw_usage();
            let initial = CpuOverheadSnapshot {
                total_cpu_pct: 0.0,
                normalized_cpu_pct: 0.0,
                user_cpu_pct: 0.0,
                system_cpu_pct: 0.0,
                user_time_ms: raw.user_usec / 1000,
                system_time_ms: raw.sys_usec / 1000,
                rss_bytes: raw.rss_bytes,
                peak_rss_bytes: raw.peak_rss_bytes,
                thread_count: raw.thread_count,
                voluntary_csw_per_sec: 0.0,
                involuntary_csw_per_sec: 0.0,
                logical_cores,
            };
            Self {
                inner: Mutex::new(SamplerInner {
                    last_at: Instant::now(),
                    last_raw: raw,
                    logical_cores,
                    cached: initial,
                }),
            }
        }

        pub fn sample(&self) -> Option<CpuOverheadSnapshot> {
            let mut guard = self.inner.lock().ok()?;
            let now = Instant::now();
            let elapsed = now.duration_since(guard.last_at);
            if elapsed.as_millis() < 250 {
                return Some(guard.cached.clone());
            }

            let cur = read_raw_usage();
            let dt_sec = elapsed.as_secs_f64().max(1e-3);
            let dt_usec = (dt_sec * 1_000_000.0).max(1.0);

            let du = cur.user_usec.saturating_sub(guard.last_raw.user_usec) as f64;
            let ds = cur.sys_usec.saturating_sub(guard.last_raw.sys_usec) as f64;
            let d_vcsw = cur
                .voluntary_csw
                .saturating_sub(guard.last_raw.voluntary_csw) as f64;
            let d_icsw = cur
                .involuntary_csw
                .saturating_sub(guard.last_raw.involuntary_csw) as f64;

            let user_cpu_pct = ((du / dt_usec) * 100.0 * 100.0).round() / 100.0;
            let system_cpu_pct = ((ds / dt_usec) * 100.0 * 100.0).round() / 100.0;
            let total_cpu_pct = ((user_cpu_pct + system_cpu_pct) * 100.0).round() / 100.0;
            let normalized_cpu_pct =
                (((total_cpu_pct / guard.logical_cores as f64) * 100.0).round() / 100.0).min(100.0);

            let snap = CpuOverheadSnapshot {
                total_cpu_pct,
                normalized_cpu_pct,
                user_cpu_pct,
                system_cpu_pct,
                user_time_ms: cur.user_usec / 1000,
                system_time_ms: cur.sys_usec / 1000,
                rss_bytes: cur.rss_bytes,
                peak_rss_bytes: cur.peak_rss_bytes,
                thread_count: cur.thread_count,
                voluntary_csw_per_sec: ((d_vcsw / dt_sec) * 10.0).round() / 10.0,
                involuntary_csw_per_sec: ((d_icsw / dt_sec) * 10.0).round() / 10.0,
                logical_cores: guard.logical_cores,
            };

            crate::gauge!("yams_process_cpu_usage_percent").set(snap.total_cpu_pct);
            crate::gauge!("yams_process_cpu_user_percent").set(snap.user_cpu_pct);
            crate::gauge!("yams_process_cpu_system_percent").set(snap.system_cpu_pct);
            crate::gauge!("yams_process_resident_memory_bytes").set(snap.rss_bytes as f64);
            if snap.thread_count > 0 {
                crate::gauge!("yams_process_threads").set(snap.thread_count as f64);
            }

            guard.last_at = now;
            guard.last_raw = cur;
            guard.cached = snap.clone();
            Some(snap)
        }
    }
}

#[cfg(not(feature = "cpu-stats"))]
mod stats_imp {
    use super::CpuOverheadSnapshot;

    #[derive(Debug, Default)]
    pub struct CpuSampler;

    impl CpuSampler {
        pub const fn new() -> Self {
            Self
        }

        pub const fn sample(&self) -> Option<CpuOverheadSnapshot> {
            None
        }
    }
}

pub use stats_imp::CpuSampler;

// ============================================================================
// Layer 2: On-Demand SIGPROF Call-Stack Profiler (`cpu-profiling`)
// ============================================================================

#[cfg(feature = "cpu-profiling")]
mod prof_imp {
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use super::{
        CpuFunctionHotspot, CpuModuleShare, CpuOverheadSnapshot, CpuProfileReport, CpuSampler,
        CpuThreadShare,
    };
    use crate::errors::{ObservabilityError, ObservabilityResult};

    static PROFILING_ACTIVE: AtomicBool = AtomicBool::new(false);

    struct ActiveProfileGuard;

    impl ActiveProfileGuard {
        fn try_acquire() -> ObservabilityResult<Self> {
            PROFILING_ACTIVE
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .map(|_| Self)
                .map_err(|_| ObservabilityError::ProfilingBusy)
        }
    }

    impl Drop for ActiveProfileGuard {
        fn drop(&mut self) {
            PROFILING_ACTIVE.store(false, Ordering::SeqCst);
        }
    }

    fn classify_symbol_module(sym: &str) -> Option<(&'static str, &'static str)> {
        if sym.contains("dimpl")
            || sym.contains("aes_gcm")
            || sym.contains("aes::")
            || sym.contains("ctr::")
            || sym.contains("hmac::")
            || sym.contains("sha1::")
            || sym.contains("sha2::")
            || sym.contains("p256::")
        {
            return Some(("crypto", "SRTP / DTLS 加解密 (crypto)"));
        }
        if sym.contains("webrtc_server") || sym.contains("webrtc_formats") {
            return Some(("webrtc", "WebRTC 会话与信令 (webrtc)"));
        }
        if sym.contains("rtp_session") || sym.contains("rtp_formats") || sym.contains("rtp_adapter")
        {
            return Some(("rtp", "RTP / RTCP 封包与反馈 (rtp)"));
        }
        if sym.contains("rtsp_server") || sym.contains("rtsp_formats") {
            return Some(("rtsp", "RTSP 协议栈 (rtsp)"));
        }
        if sym.contains("rtmp_server")
            || sym.contains("rtmp_formats")
            || sym.contains("amf_formats")
        {
            return Some(("rtmp", "RTMP 协议栈 (rtmp)"));
        }
        if sym.contains("http_server")
            || sym.contains("flv_formats")
            || sym.contains("flv_adapter")
            || sym.contains("axum::")
            || sym.contains("hyper::")
        {
            return Some(("http", "HTTP-FLV / REST 服务 (http)"));
        }
        if sym.contains("stream_center") {
            return Some(("streamcenter", "StreamCenter 路由与 GOP 缓存"));
        }
        if sym.contains("codec_h264")
            || sym.contains("codec_aac")
            || sym.contains("codec_bitstream")
            || sym.contains("bitstream_io")
        {
            return Some(("codec", "H.264 / AAC 码流解析 (codec)"));
        }
        if sym.contains("stun_server")
            || sym.contains("stun_formats")
            || sym.contains("turn_server")
            || sym.contains("turn_formats")
        {
            return Some(("ice_turn", "STUN / TURN 穿透中继 (ice/turn)"));
        }
        if sym.contains("observability") || sym.contains("metrics") || sym.contains("tracing") {
            return Some(("observability", "可观测性与指标探针 (obs)"));
        }
        if sym.contains("tokio::") || sym.contains("mio::") || sym.contains("socket2::") {
            return Some(("tokio", "Tokio 异步调度与 Socket I/O"));
        }
        None
    }

    pub async fn capture_cpu_profile(
        sampler: Option<&CpuSampler>,
        duration_secs: u64,
        frequency_hz: u32,
    ) -> ObservabilityResult<CpuProfileReport> {
        let _active_guard = ActiveProfileGuard::try_acquire()?;

        let secs = duration_secs.clamp(1, 60);
        let hz = frequency_hz.clamp(19, 999);

        let local_sampler = CpuSampler::new();
        let cpu_before: Option<CpuOverheadSnapshot> = sampler
            .and_then(|s| s.sample())
            .or_else(|| local_sampler.sample());
        let _ = local_sampler.sample();

        let started = Instant::now();
        let guard = pprof::ProfilerGuardBuilder::default()
            .frequency(hz as i32)
            .blocklist(&[
                "libc",
                "libgcc",
                "pthread",
                "vdso",
                "libsystem_kernel.dylib",
                "libsystem_pthread.dylib",
                "libsystem_c.dylib",
            ])
            .build()
            .map_err(|e| ObservabilityError::ProfilingFailed(e.to_string()))?;

        tokio::time::sleep(Duration::from_secs(secs)).await;

        let duration_ms = started.elapsed().as_millis() as u64;
        let cpu_after = local_sampler
            .sample()
            .or_else(|| sampler.and_then(|s| s.sample()));
        let captured_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        tokio::task::spawn_blocking(move || {
            let report = guard
                .report()
                .build()
                .map_err(|e| ObservabilityError::ProfilingFailed(e.to_string()))?;
            // Stop SIGPROF timer immediately once raw samples are harvested
            drop(guard);

            let mut total_samples: u64 = 0;
            for count in report.data.values() {
                if *count > 0 {
                    total_samples = total_samples.saturating_add(*count as u64);
                }
            }

            if total_samples == 0 {
                return Ok(CpuProfileReport {
                    captured_at_unix_ms,
                    duration_ms,
                    frequency_hz: hz,
                    total_samples: 0,
                    idle: true,
                    cpu_before,
                    cpu_after,
                    module_breakdown: Vec::new(),
                    top_functions: Vec::new(),
                    thread_breakdown: Vec::new(),
                    flamegraph_svg: String::new(),
                    folded_stacks: String::new(),
                    firefox_profile: None,
                });
            }

            let mut module_counts: HashMap<&'static str, (&'static str, u64)> = HashMap::new();
            let mut fn_self: HashMap<String, (&'static str, u64)> = HashMap::new();
            let mut fn_cum: HashMap<String, (&'static str, u64)> = HashMap::new();
            let mut thread_counts: HashMap<String, u64> = HashMap::new();
            let mut folded_lines: Vec<String> = Vec::with_capacity(report.data.len());
            // Merged across worker threads so the standalone SVG flamegraph coalesces identical
            // work-stealing call paths into wide, readable horizontal bars instead of thin per-TID chimneys.
            let mut merged_svg_counts: HashMap<String, u64> = HashMap::new();
            let mut per_thread_stacks: HashMap<(u32, String), Vec<(Vec<String>, u64)>> =
                HashMap::new();

            for (frames, raw_count) in &report.data {
                if *raw_count <= 0 {
                    continue;
                }
                let count = *raw_count as u64;

                let tname = if frames.thread_name.is_empty() {
                    format!("tid-0x{:x}", frames.thread_id)
                } else if frames.thread_name.chars().all(|c| c.is_ascii_digit()) {
                    format!(
                        "worker-0x{:x}",
                        frames
                            .thread_name
                            .parse::<u64>()
                            .unwrap_or(frames.thread_id)
                    )
                } else {
                    frames.thread_name.clone()
                };
                *thread_counts.entry(tname.clone()).or_insert(0) += count;

                // Flatten stack from leaf (index 0) -> root (last), stripping SIGPROF signal-handler frames
                let mut leaf_to_root: Vec<String> = Vec::new();
                for inline_vec in &frames.frames {
                    for sym in inline_vec {
                        let name = sym.name();
                        if !name.is_empty() {
                            leaf_to_root.push(name);
                        }
                    }
                }
                while let Some(front) = leaf_to_root.first() {
                    if front == "trace"
                        || front.starts_with("backtrace::")
                        || front.starts_with("pprof::")
                        || front.contains("perf_signal_handler")
                        || front.contains("_sigtramp")
                    {
                        leaf_to_root.remove(0);
                    } else {
                        break;
                    }
                }

                // Attribute sample to deepest matching YAMS module in stack
                let mut matched_mod: (&'static str, &'static str) =
                    ("sys", "内核调用与标准库 (sys/std)");
                for sym_name in &leaf_to_root {
                    if let Some(m) = classify_symbol_module(sym_name) {
                        matched_mod = m;
                        break;
                    }
                }
                module_counts
                    .entry(matched_mod.0)
                    .and_modify(|e| e.1 += count)
                    .or_insert((matched_mod.1, count));

                // Self hotspot = leaf symbol
                if let Some(leaf) = leaf_to_root.first() {
                    let leaf_mod = classify_symbol_module(leaf)
                        .map(|m| m.0)
                        .unwrap_or(matched_mod.0);
                    fn_self
                        .entry(leaf.clone())
                        .and_modify(|e| e.1 += count)
                        .or_insert((leaf_mod, count));
                }

                // Cumulative hotspots (deduplicated per stack sample)
                let mut seen_in_stack = std::collections::HashSet::new();
                for sym_name in &leaf_to_root {
                    if seen_in_stack.insert(sym_name.clone()) {
                        let m = classify_symbol_module(sym_name)
                            .map(|x| x.0)
                            .unwrap_or(matched_mod.0);
                        fn_cum
                            .entry(sym_name.clone())
                            .and_modify(|e| e.1 += count)
                            .or_insert((m, count));
                    }
                }

                // Build collapsed stack line: thread;root;...;leaf count
                let mut root_to_leaf: Vec<String> = leaf_to_root
                    .iter()
                    .rev()
                    .map(|s| s.replace(';', ":"))
                    .collect();
                if root_to_leaf.is_empty() {
                    root_to_leaf.push("[unknown]".to_owned());
                }
                let joined_frames = root_to_leaf.join(";");
                *merged_svg_counts.entry(joined_frames.clone()).or_insert(0) += count;
                folded_lines.push(format!(
                    "{};{joined_frames} {count}",
                    tname.replace(';', ":")
                ));

                let tid_u32 = (frames.thread_id ^ (frames.thread_id >> 32)) as u32;
                per_thread_stacks
                    .entry((tid_u32.max(1), tname))
                    .or_default()
                    .push((root_to_leaf, count));
            }

            let pct_of = |c: u64| ((c as f64 / total_samples as f64) * 10000.0).round() / 100.0;

            let mut module_breakdown: Vec<CpuModuleShare> = module_counts
                .into_iter()
                .map(|(module, (label, samples))| CpuModuleShare {
                    module: module.to_owned(),
                    label: label.to_owned(),
                    samples,
                    pct: pct_of(samples),
                })
                .collect();
            module_breakdown.sort_by(|a, b| b.samples.cmp(&a.samples));

            let mut top_functions: Vec<CpuFunctionHotspot> = fn_cum
                .into_iter()
                .map(|(symbol, (module, cumulative_samples))| {
                    let self_samples = fn_self.get(&symbol).map(|x| x.1).unwrap_or(0);
                    CpuFunctionHotspot {
                        symbol,
                        module: module.to_owned(),
                        self_samples,
                        self_pct: pct_of(self_samples),
                        cumulative_samples,
                        cumulative_pct: pct_of(cumulative_samples),
                    }
                })
                .filter(|f| {
                    !f.symbol.starts_with("pprof::")
                        && !f.symbol.contains("__pthread")
                        && !f.symbol.contains("thread_start")
                })
                .collect();
            top_functions.sort_by(|a, b| {
                b.self_samples
                    .cmp(&a.self_samples)
                    .then_with(|| b.cumulative_samples.cmp(&a.cumulative_samples))
            });
            top_functions.truncate(30);

            let mut thread_breakdown: Vec<CpuThreadShare> = thread_counts
                .into_iter()
                .map(|(thread_name, samples)| CpuThreadShare {
                    thread_name,
                    samples,
                    pct: pct_of(samples),
                })
                .collect();
            thread_breakdown.sort_by(|a, b| b.samples.cmp(&a.samples));

            let mut fg_opts = pprof::flamegraph::Options::default();
            fg_opts.title =
                format!("YAMS CPU Flamegraph ({secs}s @ {hz}Hz, {total_samples} samples)");
            fg_opts.count_name = "samples".to_owned();
            // Critical: `image_width = None` enables Inferno fluid mode (`fluiddrawing = true`),
            // stretching the SVG across 100% of the viewport width without aspect-ratio shrinking.
            fg_opts.image_width = None;
            fg_opts.min_width = 0.05;
            fg_opts.frame_height = 18;
            fg_opts.font_size = 12;

            let mut svg_lines: Vec<String> = merged_svg_counts
                .into_iter()
                .map(|(stack, cnt)| format!("{stack} {cnt}"))
                .collect();
            svg_lines.sort();

            let mut svg_buf = Vec::new();
            let flamegraph_svg = match pprof::flamegraph::from_lines(
                &mut fg_opts,
                svg_lines.iter().map(|s| s.as_str()),
                &mut svg_buf,
            ) {
                Ok(()) => String::from_utf8_lossy(&svg_buf).into_owned(),
                Err(_) => String::new(),
            };

            let firefox_profile = build_firefox_profile_json(duration_ms, hz, &per_thread_stacks);

            Ok(CpuProfileReport {
                captured_at_unix_ms,
                duration_ms,
                frequency_hz: hz,
                total_samples,
                idle: false,
                cpu_before,
                cpu_after,
                module_breakdown,
                top_functions,
                thread_breakdown,
                flamegraph_svg,
                folded_stacks: folded_lines.join("\n"),
                firefox_profile,
            })
        })
        .await
        .map_err(|e| ObservabilityError::ProfilingFailed(format!("join error: {e}")))?
    }

    fn build_firefox_profile_json(
        duration_ms: u64,
        hz: u32,
        per_thread_stacks: &HashMap<(u32, String), Vec<(Vec<String>, u64)>>,
    ) -> Option<serde_json::Value> {
        use fxprof_processed_profile::{
            CategoryColor, CategoryHandle, CategoryPairHandle, CpuDelta, Frame, FrameFlags,
            FrameInfo, Profile, SamplingInterval, Timestamp,
        };

        let mut profile = Profile::new(
            "yam_server",
            SystemTime::now().into(),
            SamplingInterval::from_hz(hz as f32),
        );
        profile.set_os_name(std::env::consts::OS);

        let cat_crypto: CategoryPairHandle = profile
            .add_category("SRTP / DTLS Crypto", CategoryColor::Red)
            .into();
        let cat_webrtc: CategoryPairHandle = profile
            .add_category("WebRTC (WHIP/WHEP)", CategoryColor::LightBlue)
            .into();
        let cat_rtp: CategoryPairHandle = profile
            .add_category("RTP / RTCP", CategoryColor::Blue)
            .into();
        let cat_rtmp: CategoryPairHandle =
            profile.add_category("RTMP", CategoryColor::Orange).into();
        let cat_rtsp: CategoryPairHandle =
            profile.add_category("RTSP", CategoryColor::Purple).into();
        let cat_http: CategoryPairHandle = profile
            .add_category("HTTP-FLV / REST", CategoryColor::Magenta)
            .into();
        let cat_hub: CategoryPairHandle = profile
            .add_category("StreamCenter Hub", CategoryColor::Green)
            .into();
        let cat_codec: CategoryPairHandle = profile
            .add_category("H.264 / AAC Codec", CategoryColor::Yellow)
            .into();
        let cat_ice: CategoryPairHandle = profile
            .add_category("STUN / TURN", CategoryColor::LightGreen)
            .into();
        let cat_tokio: CategoryPairHandle = profile
            .add_category("Tokio & Socket I/O", CategoryColor::Gray)
            .into();
        let cat_obs: CategoryPairHandle = profile
            .add_category("Observability", CategoryColor::Brown)
            .into();
        let cat_other: CategoryPairHandle = CategoryHandle::OTHER.into();

        let category_for_sym = |sym: &str| -> CategoryPairHandle {
            match classify_symbol_module(sym).map(|m| m.0) {
                Some("crypto") => cat_crypto,
                Some("webrtc") => cat_webrtc,
                Some("rtp") => cat_rtp,
                Some("rtmp") => cat_rtmp,
                Some("rtsp") => cat_rtsp,
                Some("http") => cat_http,
                Some("streamcenter") => cat_hub,
                Some("codec") => cat_codec,
                Some("ice_turn") => cat_ice,
                Some("tokio") => cat_tokio,
                Some("observability") => cat_obs,
                _ => cat_other,
            }
        };

        let pid = std::process::id();
        let start_ts = Timestamp::from_millis_since_reference(0.0);
        let end_ts = Timestamp::from_millis_since_reference(duration_ms.max(100) as f64);
        let process = profile.add_process("yam_server", pid, start_ts);
        profile.set_process_end_time(process, end_ts);

        let mut sorted_threads: Vec<_> = per_thread_stacks.iter().collect();
        sorted_threads.sort_by(|a, b| {
            let sa: u64 = a.1.iter().map(|x| x.1).sum();
            let sb: u64 = b.1.iter().map(|x| x.1).sum();
            sb.cmp(&sa)
        });

        let sample_cpu_delta = CpuDelta::from_micros((1_000_000 / hz.max(1) as u64).max(100));
        let span_ms = duration_ms.max(100) as f64;

        for (idx, ((tid, tname), stacks)) in sorted_threads.into_iter().enumerate() {
            let th = profile.add_thread(process, *tid, start_ts, idx == 0);
            profile.set_thread_name(th, tname);
            profile.set_thread_end_time(th, end_ts);
            profile.add_initial_visible_thread(th);
            profile.add_initial_selected_thread(th);

            let thread_total: u64 = stacks.iter().map(|(_, c)| *c).sum();
            let expand_individual = thread_total <= 5_000;
            let step_ms = if expand_individual {
                span_ms / (thread_total.max(1) as f64)
            } else {
                span_ms / (stacks.len().max(1) as f64)
            };

            let mut cur_ms = 0.0;
            for (root_to_leaf, count) in stacks {
                let frame_infos: Vec<FrameInfo> = root_to_leaf
                    .iter()
                    .map(|sym| FrameInfo {
                        frame: Frame::Label(profile.intern_string(sym)),
                        category_pair: category_for_sym(sym),
                        flags: FrameFlags::empty(),
                    })
                    .collect();
                let stack_handle = profile.intern_stack_frames(th, frame_infos.into_iter());

                if expand_individual {
                    for _ in 0..*count {
                        cur_ms += step_ms;
                        profile.add_sample(
                            th,
                            Timestamp::from_millis_since_reference(cur_ms.min(span_ms)),
                            stack_handle,
                            sample_cpu_delta,
                            1,
                        );
                    }
                } else {
                    cur_ms += step_ms;
                    profile.add_sample(
                        th,
                        Timestamp::from_millis_since_reference(cur_ms.min(span_ms)),
                        stack_handle,
                        sample_cpu_delta,
                        (*count).min(i32::MAX as u64) as i32,
                    );
                }
            }
        }

        serde_json::to_value(&profile).ok()
    }
}

#[cfg(not(feature = "cpu-profiling"))]
mod prof_imp {
    use super::{CpuProfileReport, CpuSampler};
    use crate::errors::{ObservabilityError, ObservabilityResult};

    pub async fn capture_cpu_profile(
        _sampler: Option<&CpuSampler>,
        _duration_secs: u64,
        _frequency_hz: u32,
    ) -> ObservabilityResult<CpuProfileReport> {
        Err(ObservabilityError::ProfilingDisabled)
    }
}

pub use prof_imp::capture_cpu_profile;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_match_cfg() {
        let caps = ObservabilityCapabilities::current();
        assert_eq!(caps.cpu_stats, cfg!(feature = "cpu-stats"));
        assert_eq!(caps.cpu_profiling, cfg!(feature = "cpu-profiling"));
    }

    #[cfg(feature = "cpu-stats")]
    #[test]
    fn cpu_sampler_returns_valid_snapshot() {
        let sampler = CpuSampler::new();
        std::thread::sleep(std::time::Duration::from_millis(260));
        let snap = sampler.sample().expect("cpu-stats enabled");
        assert!(snap.logical_cores >= 1);
        assert!(snap.rss_bytes > 0);
    }
}
