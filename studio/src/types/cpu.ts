export interface CpuOverheadSnapshot {
  total_cpu_pct: number;
  normalized_cpu_pct: number;
  user_cpu_pct: number;
  system_cpu_pct: number;
  user_time_ms: number;
  system_time_ms: number;
  rss_bytes: number;
  peak_rss_bytes: number;
  thread_count: number;
  voluntary_csw_per_sec: number;
  involuntary_csw_per_sec: number;
  logical_cores: number;
}

export interface CpuModuleShare {
  module: string;
  label: string;
  samples: number;
  pct: number;
}

export interface CpuFunctionHotspot {
  symbol: string;
  module: string;
  self_samples: number;
  self_pct: number;
  cumulative_samples: number;
  cumulative_pct: number;
}

export interface CpuThreadShare {
  thread_name: string;
  samples: number;
  pct: number;
}

export interface CpuProfileReport {
  captured_at_unix_ms: number;
  duration_ms: number;
  frequency_hz: number;
  total_samples: number;
  idle: boolean;
  cpu_before?: CpuOverheadSnapshot | null;
  cpu_after?: CpuOverheadSnapshot | null;
  module_breakdown: CpuModuleShare[];
  top_functions: CpuFunctionHotspot[];
  thread_breakdown: CpuThreadShare[];
  flamegraph_svg: string;
  folded_stacks: string;
  firefox_profile?: Record<string, unknown> | null;
}
