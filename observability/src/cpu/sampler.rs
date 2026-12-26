use super::models::CpuOverheadSnapshot;

#[cfg(feature = "cpu-stats")]
mod imp {
    use std::{
        io,
        sync::{Arc, Mutex},
        time::Instant,
    };

    use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure};

    use crate::ObservabilityError;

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
    fn read_raw_usage() -> io::Result<RawProcessUsage> {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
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

        Ok(RawProcessUsage {
            user_usec,
            sys_usec,
            rss_bytes,
            peak_rss_bytes,
            thread_count,
            voluntary_csw: usage.ru_nvcsw.max(0) as u64,
            involuntary_csw: usage.ru_nivcsw.max(0) as u64,
        })
    }

    #[cfg(windows)]
    mod win {
        use std::{ffi::c_void, io};

        use super::RawProcessUsage;

        const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
        const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
        const MAX_PATH: usize = 260;

        #[repr(C)]
        #[derive(Default)]
        struct FileTime {
            low: u32,
            high: u32,
        }

        impl FileTime {
            fn to_usec(&self) -> u64 {
                (((self.high as u64) << 32) | (self.low as u64)) / 10
            }
        }

        #[repr(C)]
        struct ProcessMemoryCounters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }

        #[repr(C)]
        struct ProcessEntry32W {
            dw_size: u32,
            cnt_usage: u32,
            th32_process_id: u32,
            th32_default_heap_id: usize,
            th32_module_id: u32,
            cnt_threads: u32,
            th32_parent_process_id: u32,
            pc_pri_class_base: i32,
            dw_flags: u32,
            sz_exe_file: [u16; MAX_PATH],
        }

        struct SnapshotHandle(*mut c_void);

        impl Drop for SnapshotHandle {
            fn drop(&mut self) {
                // SAFETY: `SnapshotHandle` uniquely owns a valid snapshot handle.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn GetCurrentProcessId() -> u32;
            fn GetProcessTimes(
                process: *mut c_void,
                creation: *mut FileTime,
                exit: *mut FileTime,
                kernel: *mut FileTime,
                user: *mut FileTime,
            ) -> i32;
            fn K32GetProcessMemoryInfo(
                process: *mut c_void,
                counters: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
            fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut c_void;
            fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
            fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
            fn CloseHandle(object: *mut c_void) -> i32;
        }

        fn read_thread_count(pid: u32) -> usize {
            // SAFETY: Toolhelp returns `INVALID_HANDLE_VALUE` on failure; otherwise
            // `SnapshotHandle` releases it on every exit path.
            let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            if raw.is_null() || raw == INVALID_HANDLE_VALUE {
                return 0;
            }
            let snapshot = SnapshotHandle(raw);
            let mut entry: ProcessEntry32W = unsafe { std::mem::zeroed() };
            entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
            // SAFETY: `entry.dw_size` is initialized per Win32 contract.
            let mut ok = unsafe { Process32FirstW(snapshot.0, &mut entry) };
            while ok != 0 {
                if entry.th32_process_id == pid {
                    return entry.cnt_threads as usize;
                }
                ok = unsafe { Process32NextW(snapshot.0, &mut entry) };
            }
            0
        }

        pub(super) fn read_raw_usage() -> io::Result<RawProcessUsage> {
            let mut creation = FileTime::default();
            let mut exit = FileTime::default();
            let mut kernel = FileTime::default();
            let mut user = FileTime::default();
            let mut counters: ProcessMemoryCounters = unsafe { std::mem::zeroed() };
            counters.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;

            // SAFETY: `GetCurrentProcess` returns a pseudo-handle that must not be closed.
            let process = unsafe { GetCurrentProcess() };
            let times_ok = unsafe {
                GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user)
            };
            if times_ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let mem_ok = unsafe { K32GetProcessMemoryInfo(process, &mut counters, counters.cb) };
            if mem_ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let thread_count = unsafe { read_thread_count(GetCurrentProcessId()) };

            Ok(RawProcessUsage {
                user_usec: user.to_usec(),
                sys_usec: kernel.to_usec(),
                rss_bytes: counters.working_set_size as u64,
                peak_rss_bytes: counters.peak_working_set_size as u64,
                thread_count,
                voluntary_csw: 0,
                involuntary_csw: 0,
            })
        }
    }

    #[cfg(windows)]
    use win::read_raw_usage;

    #[cfg(not(any(unix, windows)))]
    fn read_raw_usage() -> io::Result<RawProcessUsage> {
        Err(io::ErrorKind::Unsupported.into())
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

    type Reading = Result<CpuOverheadSnapshot, Arc<ObservabilityError>>;

    #[derive(Debug, Default)]
    struct SamplerInner {
        // Throttle failed reads as well. Only successful samples establish
        // the baseline for the next delta.
        attempted: Option<(Instant, Reading)>,
        baseline: Option<(Instant, RawProcessUsage)>,
        failures: FailureCount,
    }

    #[derive(Debug)]
    pub struct CpuSampler {
        logical_cores: usize,
        inner: Mutex<SamplerInner>,
    }

    impl Default for CpuSampler {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CpuSampler {
        pub fn new() -> Self {
            let sampler = Self {
                logical_cores: std::thread::available_parallelism().map_or(1, |n| n.get()),
                inner: Mutex::default(),
            };
            // Start the first measurement interval now, including when used by a profile.
            sampler.sample();
            sampler
        }

        /// Optional enrichment for overviews and profiles. The sampler owns
        /// failure reporting so polling consumers do not each log it again.
        pub fn sample(&self) -> Option<CpuOverheadSnapshot> {
            self.try_sample().unwrap_or_default()
        }

        pub fn try_sample(&self) -> Result<Option<CpuOverheadSnapshot>, Arc<ObservabilityError>> {
            self.sample_with(Instant::now(), read_raw_usage).map(Some)
        }

        fn sample_with(
            &self,
            now: Instant,
            read: impl FnOnce() -> io::Result<RawProcessUsage>,
        ) -> Reading {
            let mut guard = match self.inner.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    let mut guard = poisoned.into_inner();
                    *guard = SamplerInner::default();
                    self.inner.clear_poison();
                    drop(guard);
                    let error = ObservabilityError::CpuSamplerPoisoned;
                    log_failure!(
                        WARN,
                        "cpu.sample",
                        &error,
                        error.diagnostic_or("cpu.sampler"),
                        "Reset interrupted CPU sample"
                    );
                    return Err(Arc::new(error));
                }
            };
            if let Some((attempt, reading)) = &guard.attempted
                && now.duration_since(*attempt).as_millis() < 250
            {
                return reading.clone();
            }

            let cur = match read().ctx(ObservabilityError::CpuUsage, |error| {
                frame!("cpu.read_usage").with_reason(error.diagnostic())
            }) {
                Ok(raw) => raw,
                Err(error) => {
                    let error = Arc::new(error);
                    guard.attempted = Some((now, Err(error.clone())));
                    let sample = guard.failures.record();
                    drop(guard);
                    crate::counter!("yams_process_cpu_read_failures_total").increment(1);
                    if let Some(count) = sample {
                        log_failure!(
                            WARN,
                            "cpu.sample",
                            error.as_ref(),
                            error.diagnostic_or("cpu.read"),
                            "Process CPU sample unavailable",
                            count = count
                        );
                    }
                    return Err(error);
                }
            };
            let previous = guard.baseline;
            let (last_at, last_raw) = previous.unwrap_or((now, cur));
            let elapsed = now.duration_since(last_at);
            let dt_sec = elapsed.as_secs_f64().max(1e-3);
            let dt_usec = (dt_sec * 1_000_000.0).max(1.0);

            let du = cur.user_usec.saturating_sub(last_raw.user_usec) as f64;
            let ds = cur.sys_usec.saturating_sub(last_raw.sys_usec) as f64;
            let d_vcsw = cur.voluntary_csw.saturating_sub(last_raw.voluntary_csw) as f64;
            let d_icsw = cur.involuntary_csw.saturating_sub(last_raw.involuntary_csw) as f64;

            let user_cpu_pct = ((du / dt_usec) * 100.0 * 100.0).round() / 100.0;
            let system_cpu_pct = ((ds / dt_usec) * 100.0 * 100.0).round() / 100.0;
            let total_cpu_pct = ((user_cpu_pct + system_cpu_pct) * 100.0).round() / 100.0;
            let normalized_cpu_pct =
                (((total_cpu_pct / self.logical_cores as f64) * 100.0).round() / 100.0).min(100.0);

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
                logical_cores: self.logical_cores,
            };

            guard.baseline = Some((now, cur));
            guard.attempted = Some((now, Ok(snap.clone())));
            drop(guard);
            if previous.is_none() {
                return Ok(snap);
            }
            crate::gauge!("yams_process_cpu_usage_percent").set(snap.total_cpu_pct);
            crate::gauge!("yams_process_cpu_user_percent").set(snap.user_cpu_pct);
            crate::gauge!("yams_process_cpu_system_percent").set(snap.system_cpu_pct);
            crate::gauge!("yams_process_resident_memory_bytes").set(snap.rss_bytes as f64);
            if snap.thread_count > 0 {
                crate::gauge!("yams_process_threads").set(snap.thread_count as f64);
            }

            Ok(snap)
        }
    }
    #[cfg(test)]
    mod tests {
        use std::time::Duration;

        use super::*;

        #[test]
        fn failed_samples_are_cached_but_never_replace_the_last_counter_baseline() {
            let logs = yams_diagnostics::testing::LogBuffer::default();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(logs.writer())
                .finish();
            let _guard = yams_diagnostics::testing::set_default!(subscriber);
            let sampler = CpuSampler {
                logical_cores: 2,
                inner: Mutex::default(),
            };
            let start = Instant::now();
            let read = |user_usec| {
                Ok(RawProcessUsage {
                    user_usec,
                    rss_bytes: 123,
                    ..Default::default()
                })
            };
            let failed = || Err(io::Error::new(io::ErrorKind::PermissionDenied, "PRIVATE"));
            let first = sampler.sample_with(start, failed).unwrap_err();
            assert!(matches!(first.as_ref(), ObservabilityError::CpuUsage(_)));
            let source = yams_diagnostics::find_source::<io::Error>(first.as_ref()).unwrap();
            assert_eq!(source.kind(), io::ErrorKind::PermissionDenied);
            let report = yams_diagnostics::DiagnosticReport::capture(first.as_ref());
            assert_eq!(report.code(), "io.permission_denied");
            assert!(report.to_string().contains("cpu.read_usage"));
            let cached = sampler
                .sample_with(start + Duration::from_millis(249), || panic!("early retry"))
                .unwrap_err();
            assert!(Arc::ptr_eq(&first, &cached));

            let initial = sampler
                .sample_with(start + Duration::from_secs(1), || read(900_000_000))
                .unwrap();
            assert_eq!(initial.total_cpu_pct, 0.0);
            assert_eq!(initial.rss_bytes, 123);
            for sec in 2..=4 {
                sampler
                    .sample_with(start + Duration::from_secs(sec), failed)
                    .unwrap_err();
            }
            let recovered = sampler
                .sample_with(start + Duration::from_secs(5), || read(901_000_000))
                .unwrap();
            assert_eq!(recovered.total_cpu_pct, 25.0);
            assert_eq!(recovered.normalized_cpu_pct, 12.5);

            let output = logs.contents();
            assert_eq!(
                output.matches("Process CPU sample unavailable").count(),
                3,
                "{output}"
            );
            assert!(output.contains("count=4") && output.contains("io.permission_denied"));
            assert!(!output.contains("PRIVATE"));
        }

        #[test]
        fn poisoned_sampler_invalidates_the_baseline_and_recovers() {
            let sampler = CpuSampler {
                logical_cores: 1,
                inner: Mutex::default(),
            };
            assert!(
                std::panic::catch_unwind(|| {
                    sampler
                        .sample_with(Instant::now(), || panic!("interrupted read"))
                        .unwrap();
                })
                .is_err()
            );
            let error = sampler.try_sample().unwrap_err();
            assert!(matches!(
                error.as_ref(),
                ObservabilityError::CpuSamplerPoisoned
            ));
            let recovered = sampler
                .sample_with(Instant::now(), || {
                    Ok(RawProcessUsage {
                        user_usec: 90_000_000,
                        ..Default::default()
                    })
                })
                .unwrap();
            assert_eq!(recovered.total_cpu_pct, 0.0);
        }

        #[cfg(any(unix, windows))]
        #[test]
        fn live_process_sample_reports_resident_memory_and_threads() {
            let sampler = CpuSampler::new();
            let snap = sampler.try_sample().unwrap().unwrap();
            assert!(snap.rss_bytes > 0, "{snap:?}");
            assert!(snap.peak_rss_bytes > 0, "{snap:?}");
            assert!(snap.thread_count >= 1, "{snap:?}");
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

        pub const fn try_sample(
            &self,
        ) -> Result<Option<CpuOverheadSnapshot>, std::sync::Arc<crate::ObservabilityError>>
        {
            Ok(None)
        }

        pub const fn sample(&self) -> Option<CpuOverheadSnapshot> {
            None
        }
    }
}

pub use imp::CpuSampler;
