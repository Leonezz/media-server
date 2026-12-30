use super::{
    models::{CpuProfileReport, CpuProfilingUnavailable},
    sampler::CpuSampler,
};
use crate::errors::ObservabilityResult;

pub(super) const UNAVAILABLE: Option<CpuProfilingUnavailable> = imp::UNAVAILABLE;

#[cfg(all(unix, feature = "cpu-profiling"))]
mod imp {
    use std::{
        collections::{HashMap, HashSet},
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame, reason};

    use super::{CpuProfileReport, CpuSampler};
    use crate::{
        cpu::{
            classifier::classify_symbol_module,
            firefox::{PerThreadStacks, build_firefox_profile_json},
            models::{CpuFunctionHotspot, CpuModuleShare, CpuOverheadSnapshot, CpuThreadShare},
        },
        errors::{ObservabilityError, ObservabilityResult, worker_reason},
    };

    pub(super) const UNAVAILABLE: Option<super::CpuProfilingUnavailable> = None;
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

    fn sampler_reason(error: &pprof::Error) -> Reason {
        match error {
            pprof::Error::IoError(error) => error.diagnostic_or("profile.io"),
            pprof::Error::NixError(errno) => reason!("profile.os", os_code = *errno as i32),
            pprof::Error::CreatingError => reason!("profile.create"),
            pprof::Error::Running => reason!("profile.already_running"),
            pprof::Error::NotRunning => reason!("profile.not_running"),
        }
    }

    async fn run_worker<T: Send + 'static>(
        active: ActiveProfileGuard,
        work: impl FnOnce() -> ObservabilityResult<T> + Send + 'static,
    ) -> ObservabilityResult<T> {
        tokio::task::spawn_blocking(move || {
            // Dropping the request future detaches a running blocking job.
            // Only that job can release the process-wide slot after handoff.
            let _active = active;
            work()
        })
        .await
        .ctx(ObservabilityError::ProfileWorker, |error| {
            frame!("profile.worker").with_reason(worker_reason(error))
        })?
    }

    fn render_svg(
        lines: &[String],
        secs: u64,
        hz: u32,
        total_samples: u64,
    ) -> ObservabilityResult<String> {
        let mut fg_opts = pprof::flamegraph::Options::default();
        fg_opts.title = format!("YAMS CPU Flamegraph ({secs}s @ {hz}Hz, {total_samples} samples)");
        fg_opts.count_name = "samples".to_owned();
        fg_opts.image_width = None;
        fg_opts.min_width = 0.05;
        fg_opts.frame_height = 18;
        fg_opts.font_size = 12;
        let mut bytes = Vec::new();
        pprof::flamegraph::from_lines(&mut fg_opts, lines.iter().map(String::as_str), &mut bytes)
            .ctx(ObservabilityError::ProfileSvg, |_| {
            frame!("profile.render_svg", total_samples, stacks = lines.len())
                .with_reason(reason!("profile.svg"))
        })?;
        String::from_utf8(bytes).ctx(ObservabilityError::ProfileSvg, |error| {
            frame!("profile.encode_svg", total_samples).with_reason(reason!(
                "profile.svg_encoding",
                byte_offset = error.utf8_error().valid_up_to()
            ))
        })
    }

    pub async fn capture_cpu_profile(
        sampler: Option<&CpuSampler>,
        duration_secs: u64,
        frequency_hz: u32,
    ) -> ObservabilityResult<CpuProfileReport> {
        let active = ActiveProfileGuard::try_acquire()?;

        let secs = duration_secs.clamp(1, 60);
        let hz = frequency_hz.clamp(19, 999);

        let local_sampler = CpuSampler::new();
        let cpu_before: Option<CpuOverheadSnapshot> = sampler
            .and_then(|s| s.sample())
            .or_else(|| local_sampler.sample());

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
            .ctx(ObservabilityError::ProfileStart, |error| {
                frame!("profile.start", seconds = secs, hz).with_reason(sampler_reason(error))
            })?;

        tokio::time::sleep(Duration::from_secs(secs)).await;

        let duration_ms = started.elapsed().as_millis() as u64;
        let cpu_after = local_sampler
            .sample()
            .or_else(|| sampler.and_then(|s| s.sample()));
        let captured_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        run_worker(active, move || {
            let report =
                guard
                    .report()
                    .build()
                    .ctx(ObservabilityError::ProfileReport, |error| {
                        frame!("profile.report", duration_ms, hz).with_reason(sampler_reason(error))
                    })?;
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
            let mut merged_svg_counts: HashMap<String, u64> = HashMap::new();
            let mut per_thread_stacks: PerThreadStacks = HashMap::new();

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

                if let Some(leaf) = leaf_to_root.first() {
                    let leaf_mod = classify_symbol_module(leaf)
                        .map(|m| m.0)
                        .unwrap_or(matched_mod.0);
                    fn_self
                        .entry(leaf.clone())
                        .and_modify(|e| e.1 += count)
                        .or_insert((leaf_mod, count));
                }

                let mut seen_in_stack = HashSet::new();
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
            module_breakdown.sort_by_key(|a| std::cmp::Reverse(a.samples));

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
            thread_breakdown.sort_by_key(|a| std::cmp::Reverse(a.samples));

            let mut svg_lines: Vec<String> = merged_svg_counts
                .into_iter()
                .map(|(stack, cnt)| format!("{stack} {cnt}"))
                .collect();
            svg_lines.sort();

            let flamegraph_svg = render_svg(&svg_lines, secs, hz, total_samples)?;
            let firefox_profile = build_firefox_profile_json(duration_ms, hz, &per_thread_stacks)
                .ctx(ObservabilityError::ProfileFirefox, |_| {
                frame!(
                    "profile.firefox",
                    total_samples,
                    threads = per_thread_stacks.len()
                )
                .with_reason(reason!("profile.firefox"))
            })?;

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
                firefox_profile: Some(firefox_profile),
            })
        })
        .await
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use yams_diagnostics::{DiagnosticReport, find_source};

        #[test]
        #[ignore = "requires exclusive access to SIGPROF and a CPU time slice"]
        fn sigprof_samples_real_work_and_renders_the_report() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            let hub = crate::ObservabilityHub::with_defaults();
            assert!(hub.capabilities().cpu_profiling);
            let report = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let start = Instant::now();
                    let mut n = 1_u64;
                    while start.elapsed() < Duration::from_millis(1500) {
                        for _ in 0..4096 {
                            n = std::hint::black_box(n.wrapping_mul(3).wrapping_add(1));
                        }
                    }
                });
                rt.block_on(hub.capture_cpu_profile(1, 99)).unwrap()
            });
            assert!(!report.idle && report.total_samples > 0);
            assert!(report.cpu_before.is_some() && report.cpu_after.is_some());
            assert!(report.flamegraph_svg.contains("<svg"));
            assert!(!report.folded_stacks.is_empty());
            assert!(report.firefox_profile.is_some());
        }

        #[test]
        fn blocking_worker_keeps_the_slot_after_request_cancellation_and_releases_on_panic() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let (entered, running) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            rt.block_on(async {
                let task = tokio::spawn(run_worker(
                    ActiveProfileGuard::try_acquire().unwrap(),
                    move || {
                        entered.send(()).unwrap();
                        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                        Ok(())
                    },
                ));
                running.await.unwrap();
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
                assert!(matches!(
                    ActiveProfileGuard::try_acquire(),
                    Err(ObservabilityError::ProfilingBusy)
                ));
                release.send(()).unwrap();
            });
            // Runtime shutdown joins the detached blocking job.
            drop(rt);

            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let error = rt
                .block_on(run_worker::<()>(
                    ActiveProfileGuard::try_acquire().unwrap(),
                    || panic!("PRIVATE stack content"),
                ))
                .unwrap_err();
            assert!(matches!(error, ObservabilityError::ProfileWorker(_)));
            assert!(
                find_source::<tokio::task::JoinError>(&error)
                    .unwrap()
                    .is_panic()
            );
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "task.panicked");
            assert!(!format!("{error:?} {error} {report}").contains("PRIVATE"));
            rt.block_on(run_worker(
                ActiveProfileGuard::try_acquire().unwrap(),
                || Ok(()),
            ))
            .unwrap();
            assert!(ActiveProfileGuard::try_acquire().is_ok());
        }

        #[test]
        fn rendering_a_non_idle_report_cannot_turn_failure_into_an_idle_profile() {
            let error = render_svg(&[], 1, 99, 3).unwrap_err();
            assert!(matches!(error, ObservabilityError::ProfileSvg(_)));
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "profile.svg");
            assert!(report.to_string().contains("total_samples=3 stacks=0"));
            assert!(
                render_svg(&["main;decode 3".into()], 1, 99, 3)
                    .unwrap()
                    .contains("<svg")
            );
            let stacks = PerThreadStacks::from([(
                (1, "worker".into()),
                vec![(vec!["main".into(), "decode".into()], 3)],
            )]);
            let firefox = build_firefox_profile_json(1000, 99, &stacks).unwrap();
            assert_eq!(firefox["threads"][0]["samples"]["length"], 3);
        }
    }
}

#[cfg(not(all(unix, feature = "cpu-profiling")))]
mod imp {
    use super::{CpuProfileReport, CpuProfilingUnavailable, CpuSampler};
    use crate::errors::{ObservabilityError, ObservabilityResult};

    const REASON: CpuProfilingUnavailable = if cfg!(unix) {
        CpuProfilingUnavailable::FeatureDisabled
    } else {
        CpuProfilingUnavailable::UnsupportedPlatform
    };
    pub(super) const UNAVAILABLE: Option<CpuProfilingUnavailable> = Some(REASON);

    pub async fn capture_cpu_profile(
        _sampler: Option<&CpuSampler>,
        _duration_secs: u64,
        _frequency_hz: u32,
    ) -> ObservabilityResult<CpuProfileReport> {
        Err(ObservabilityError::ProfilingUnavailable(REASON))
    }
}

pub async fn capture_cpu_profile(
    sampler: Option<&CpuSampler>,
    duration_secs: u64,
    frequency_hz: u32,
) -> ObservabilityResult<CpuProfileReport> {
    imp::capture_cpu_profile(sampler, duration_secs, frequency_hz).await
}
