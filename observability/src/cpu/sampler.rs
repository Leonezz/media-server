use super::models::CpuOverheadSnapshot;

#[cfg(feature = "cpu-stats")]
mod imp {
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
mod imp {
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

pub use imp::CpuSampler;
