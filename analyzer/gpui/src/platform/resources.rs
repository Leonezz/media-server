//! Per-process readings. Only compare matching GPU clients and engines.
//! A new client or a reset counter has no valid baseline until the next tick.
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use observability::CpuSampler;

#[cfg(target_os = "macos")]
mod metal;
#[cfg(target_os = "windows")]
mod windows;

#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub cpu_percent: Option<f64>,
    pub resident: Option<u64>,
    pub peak: Option<u64>,
    pub gpu_bytes: Option<u64>,
    pub gpu_percent: Option<f64>,
    pub threads: Option<usize>,
}

#[derive(Default)]
struct Gpu {
    bytes: Option<u64>,
    times: HashMap<String, u64>,
}

impl Gpu {
    fn add_bytes(&mut self, bytes: u64) {
        self.bytes = Some(self.bytes.unwrap_or(0).saturating_add(bytes));
    }

    fn percent_since(&self, previous: &Self, elapsed: Duration) -> Option<f64> {
        if elapsed.is_zero() {
            return None;
        }
        // Driver time can overlap on parallel queues. This is an occupancy
        // estimate, not a count of operations or device-wide utilization.
        let ns = self
            .times
            .iter()
            .filter_map(|(id, now)| now.checked_sub(*previous.times.get(id)?))
            .reduce(u64::saturating_add)?;
        Some((ns as f64 * 100. / elapsed.as_nanos() as f64).min(100.))
    }
}

pub struct Sampler {
    cpu: CpuSampler,
    gpu: Gpu,
    at: Instant,
}

impl Sampler {
    pub fn new() -> Self {
        Self {
            cpu: CpuSampler::new(),
            gpu: gpu_usage(),
            at: Instant::now(),
        }
    }

    pub fn sample(&mut self) -> Usage {
        let gpu = gpu_usage();
        let now = Instant::now();
        let mut result = Usage {
            gpu_bytes: gpu.bytes,
            gpu_percent: gpu.percent_since(&self.gpu, now - self.at),
            ..Usage::default()
        };
        self.at = now;
        self.gpu = gpu;
        if let Some(info) = self.cpu.sample().filter(|s| s.rss_bytes > 0) {
            result.cpu_percent = Some(info.total_cpu_pct);
            result.resident = Some(info.rss_bytes);
            result.peak = (info.peak_rss_bytes > 0).then_some(info.peak_rss_bytes);
            result.threads = (info.thread_count > 0).then_some(info.thread_count);
        }
        result
    }
}

#[cfg(target_os = "macos")]
use metal::sample as gpu_usage;

#[cfg(target_os = "linux")]
fn gpu_usage() -> Gpu {
    use std::{fs, path::Path};
    let Ok(entries) = fs::read_dir("/proc/self/fd") else {
        return Gpu::default();
    };
    let devices = entries.flatten().filter_map(|entry| {
        let device = fs::read_link(entry.path()).ok()?;
        if !device.starts_with("/dev/dri") {
            return None;
        }
        fs::read_to_string(Path::new("/proc/self/fdinfo").join(entry.file_name())).ok()
    });
    drm_usage(devices)
}

#[cfg(target_os = "windows")]
use windows::sample as gpu_usage;

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn gpu_usage() -> Gpu {
    Gpu::default()
}

#[cfg(any(target_os = "windows", test))]
fn wddm_instance_for_pid(name: &str, pid: u32) -> Option<&str> {
    let rest = name.strip_prefix("pid_")?;
    let (digits, suffix) = rest.split_once('_')?;
    if suffix.is_empty() || digits.parse::<u32>().ok()? != pid {
        return None;
    }
    Some(suffix)
}

#[cfg(any(target_os = "windows", test))]
fn wddm_usage<'a>(
    pid: u32,
    committed: impl Iterator<Item = (&'a str, u64)>,
    fallback_memory: impl Iterator<Item = (&'a str, u64)>,
    engines: impl Iterator<Item = (&'a str, u64)>,
) -> Gpu {
    let mut gpu = Gpu::default();
    let mut seen_committed = std::collections::HashSet::new();
    let mut has_committed = false;
    for (name, bytes) in committed {
        if let Some(instance) = wddm_instance_for_pid(name, pid)
            && seen_committed.insert(instance)
        {
            has_committed = true;
            gpu.add_bytes(bytes);
        }
    }
    if !has_committed {
        let mut seen_fallback = std::collections::HashSet::new();
        for (name, bytes) in fallback_memory {
            if let Some(instance) = wddm_instance_for_pid(name, pid)
                && seen_fallback.insert(instance)
            {
                gpu.add_bytes(bytes);
            }
        }
    }
    for (name, ticks_100ns) in engines {
        if let Some(instance) = wddm_instance_for_pid(name, pid) {
            gpu.times
                .insert(instance.to_owned(), ticks_100ns.saturating_mul(100));
        }
    }
    gpu
}

// See the Linux DRM fdinfo ABI. Multiple file descriptors can refer to the
// same DRM client. Older drivers export drm-memory instead of drm-total.
#[cfg(any(target_os = "linux", test))]
fn drm_usage(clients: impl Iterator<Item = String>) -> Gpu {
    let mut gpu = Gpu::default();
    let mut seen = std::collections::HashSet::new();
    for info in clients {
        let fields = || info.lines().filter_map(|l| l.split_once(':'));
        let field = |key: &str| fields().find(|(k, _)| *k == key).map(|(_, v)| v.trim());
        let Some(client) = field("drm-client-id").and_then(|id| id.parse::<u64>().ok()) else {
            continue;
        };
        let device = field("drm-pdev").unwrap_or_default();
        if !seen.insert((device.to_owned(), client)) {
            continue;
        }
        for (key, value) in fields() {
            if let Some(engine) = key.strip_prefix("drm-engine-")
                && !engine.starts_with("capacity-")
                && let Some(ns) = value
                    .trim()
                    .strip_suffix(" ns")
                    .and_then(|n| n.parse::<u64>().ok())
            {
                let capacity = field(&format!("drm-engine-capacity-{engine}"))
                    .and_then(|n| n.parse::<u64>().ok())
                    .unwrap_or(1)
                    .max(1);
                gpu.times
                    .insert(format!("{device}/{client}/{engine}"), ns / capacity);
            }
        }
        let sum = |prefix: &str| {
            fields()
                .filter(|(k, _)| k.starts_with(prefix) && !k.starts_with("drm-total-cycles-"))
                .filter_map(|(_, value)| {
                    let mut parts = value.split_whitespace();
                    let count = parts.next()?.parse::<u64>().ok()?;
                    let scale = match parts.next() {
                        Some("KiB") => 1 << 10,
                        Some("MiB") => 1 << 20,
                        Some("GiB") => 1 << 30,
                        None | Some("B") => 1,
                        _ => return None,
                    };
                    count.checked_mul(scale)
                })
                .reduce(u64::saturating_add)
        };
        if let Some(bytes) = sum("drm-total-").or_else(|| sum("drm-memory-")) {
            gpu.add_bytes(bytes);
        }
    }
    gpu
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drm_deduplicates_clients_per_device_and_never_counts_cycles_or_resident_twice() {
        let a = "drm-pdev: 0000:02:00.0\ndrm-client-id: 1\ndrm-total-vram: 5 MiB\ndrm-total-gtt: 1 KiB\ndrm-resident-vram: 4 MiB\ndrm-memory-vram: 5 MiB\ndrm-total-cycles-render: 9876";
        let b = "drm-pdev: 0000:09:00.0\ndrm-client-id: 1\ndrm-memory-system: 256 B";
        assert_eq!(
            drm_usage([a, a, b].into_iter().map(String::from)).bytes,
            Some((5 << 20) + 1024 + 256)
        );
    }

    #[test]
    fn unsupported_driver_does_not_report_idle() {
        let cycles = "drm-client-id: 1\ndrm-total-cycles-render: 9876";
        assert_eq!(drm_usage([cycles.to_string()].into_iter()).bytes, None);
    }

    #[test]
    fn gpu_load_tracks_counter_deltas_across_engine_and_client_changes() {
        let read = |client: usize, time: usize| {
            drm_usage(std::iter::once(format!(
                "drm-client-id: {client}\ndrm-engine-render: {time} ns\ndrm-engine-capacity-render: 2"
            )))
        };
        let second = Duration::from_secs(1);
        let a = read(1, 100);
        let b = read(1, 500_000_100);
        assert_eq!(b.percent_since(&a, second), Some(25.0));
        assert_eq!(b.percent_since(&b, second), Some(0.0));
        assert_eq!(a.percent_since(&b, second), None);
        assert_eq!(read(2, 200).percent_since(&a, second), None);
        assert_eq!(
            read(1, 4_000_000_100).percent_since(&a, second),
            Some(100.0)
        );
        assert_eq!(Gpu::default().percent_since(&b, second), None);
    }

    #[test]
    fn wddm_matches_exact_pid_deduplicates_adapters_and_falls_back_when_committed_absent() {
        let committed = [
            ("pid_42_luid_0x0_0x1_phys_0", 4096),
            ("pid_42_luid_0x0_0x1_phys_0", 4096),
            ("pid_420_luid_0x0_0x1_phys_0", 99999),
            ("pid_42_luid_0x0_0x2_phys_0", 1024),
        ];
        let fallback = [
            ("pid_42_ded_luid_0x0_0x1_phys_0", 100),
            ("pid_42_shr_luid_0x0_0x1_phys_0", 200),
        ];
        let gpu = wddm_usage(
            42,
            committed.into_iter(),
            fallback.into_iter(),
            std::iter::empty(),
        );
        assert_eq!(gpu.bytes, Some(5120));

        let fallback_only = wddm_usage(
            42,
            [("pid_420_luid_0x0_0x1_phys_0", 99999)].into_iter(),
            fallback.into_iter(),
            std::iter::empty(),
        );
        assert_eq!(fallback_only.bytes, Some(300));
    }

    #[test]
    fn wddm_absent_process_does_not_report_idle() {
        let gpu = wddm_usage(
            7,
            [("pid_70_luid_0x0_0x1_phys_0", 1024)].into_iter(),
            [("pid_70_ded_luid_0x0_0x1_phys_0", 512)].into_iter(),
            [("pid_70_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 10_000)].into_iter(),
        );
        assert_eq!(gpu.bytes, None);
        assert!(gpu.times.is_empty());
    }

    #[test]
    fn wddm_hundred_nanosecond_ticks_convert_to_engine_occupancy_percent() {
        let a = wddm_usage(
            42,
            std::iter::empty(),
            std::iter::empty(),
            [("pid_42_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 1_000)].into_iter(),
        );
        let b = wddm_usage(
            42,
            std::iter::empty(),
            std::iter::empty(),
            [("pid_42_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 2_501_000)].into_iter(),
        );
        assert_eq!(b.percent_since(&a, Duration::from_secs(1)), Some(25.0));
    }
}
