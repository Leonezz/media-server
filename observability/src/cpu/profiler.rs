use super::{models::CpuProfileReport, sampler::CpuSampler};
use crate::errors::ObservabilityResult;

#[cfg(feature = "cpu-profiling")]
mod imp {
    use std::{
        collections::{HashMap, HashSet},
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use super::{CpuProfileReport, CpuSampler};
    use crate::{
        cpu::{
            classifier::classify_symbol_module,
            firefox::build_firefox_profile_json,
            models::{CpuFunctionHotspot, CpuModuleShare, CpuOverheadSnapshot, CpuThreadShare},
        },
        errors::{ObservabilityError, ObservabilityResult},
    };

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
}

#[cfg(not(feature = "cpu-profiling"))]
mod imp {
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

pub async fn capture_cpu_profile(
    sampler: Option<&CpuSampler>,
    duration_secs: u64,
    frequency_hz: u32,
) -> ObservabilityResult<CpuProfileReport> {
    imp::capture_cpu_profile(sampler, duration_secs, frequency_hz).await
}
