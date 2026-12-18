/**
 * Fixed-capacity Float64Array circular time-series buffer.
 * Zero GC pressure during 500ms-1000ms high-frequency telemetry ingestion,
 * with direct slice export for uPlot tracks and sparklines.
 */

export interface EntityTimeSeries {
  readonly capacity: number;
  readonly metricNames: string[];
  push(tsSeconds: number, values: Record<string, number | undefined | null>): void;
  exportSeries(windowSeconds?: number): {
    timestamps: number[];
    metrics: Record<string, (number | null)[]>;
  };
  latestValues(metricName: string, maxPoints?: number): number[];
}

class FixedRingSeries implements EntityTimeSeries {
  readonly capacity: number;
  readonly metricNames: string[];
  private head = 0;
  private len = 0;
  private timestamps: Float64Array;
  private columns: Map<string, Float64Array>;

  constructor(metricNames: string[], capacity = 1800) {
    this.capacity = capacity;
    this.metricNames = metricNames;
    this.timestamps = new Float64Array(capacity);
    this.columns = new Map();
    for (const name of metricNames) {
      const arr = new Float64Array(capacity);
      arr.fill(Number.NaN);
      this.columns.set(name, arr);
    }
  }

  private ensureColumn(name: string): Float64Array {
    let col = this.columns.get(name);
    if (!col) {
      col = new Float64Array(this.capacity);
      col.fill(Number.NaN);
      this.columns.set(name, col);
      this.metricNames.push(name);
    }
    return col;
  }

  push(tsSeconds: number, values: Record<string, number | undefined | null>): void {
    const idx = this.head;
    this.timestamps[idx] = tsSeconds;

    for (const name of this.metricNames) {
      const col = this.columns.get(name)!;
      const v = values[name];
      col[idx] = typeof v === 'number' && Number.isFinite(v) ? v : Number.NaN;
    }

    for (const [k, v] of Object.entries(values)) {
      if (!this.columns.has(k)) {
        const col = this.ensureColumn(k);
        col[idx] = typeof v === 'number' && Number.isFinite(v) ? v : Number.NaN;
      }
    }

    this.head = (this.head + 1) % this.capacity;
    if (this.len < this.capacity) {
      this.len += 1;
    }
  }

  exportSeries(windowSeconds?: number): {
    timestamps: number[];
    metrics: Record<string, (number | null)[]>;
  } {
    const n = this.len;
    if (n === 0) {
      const empty: Record<string, (number | null)[]> = {};
      for (const name of this.metricNames) empty[name] = [];
      return { timestamps: [], metrics: empty };
    }

    const startIdx = this.len < this.capacity ? 0 : this.head;
    const newestIdx = (startIdx + n - 1) % this.capacity;
    const minTs = windowSeconds ? this.timestamps[newestIdx] - windowSeconds : -Infinity;

    const tsOut: number[] = [];
    const metricsOut: Record<string, (number | null)[]> = {};
    for (const name of this.metricNames) {
      metricsOut[name] = [];
    }

    for (let i = 0; i < n; i++) {
      const pos = (startIdx + i) % this.capacity;
      const t = this.timestamps[pos];
      if (t < minTs) continue;
      tsOut.push(t);
      for (const name of this.metricNames) {
        const val = this.columns.get(name)![pos];
        metricsOut[name].push(Number.isNaN(val) ? null : val);
      }
    }

    return { timestamps: tsOut, metrics: metricsOut };
  }

  latestValues(metricName: string, maxPoints = 48): number[] {
    const col = this.columns.get(metricName);
    if (!col || this.len === 0) return [];
    const count = Math.min(this.len, maxPoints);
    const startIdx = (this.head - count + this.capacity) % this.capacity;
    const out: number[] = [];
    for (let i = 0; i < count; i++) {
      const v = col[(startIdx + i) % this.capacity];
      out.push(Number.isNaN(v) ? 0 : v);
    }
    return out;
  }
}

export class RingSeriesRegistry {
  private entities = new Map<string, FixedRingSeries>();
  private instances = new Map<string, string>();
  private versionCounter = 0;

  bindInstance(entityKey: string, instanceId: string): void {
    if (this.instances.get(entityKey) === instanceId) return;
    this.entities.delete(entityKey);
    this.instances.set(entityKey, instanceId);
  }
  // The server already bounds its archive. Keep a departed node only as long
  // as its exact registration is visible; local player rings are independent.
  retainNodes(nodes: readonly { meta: { kind: string; key: string; instance_id: string } }[]) {
    const visible = new Set(nodes.map(n => n.meta.instance_id));
    for (const [key, instance] of this.instances) {
      if (key.startsWith('local_whip:') || visible.has(instance)) continue;
      this.entities.delete(key);
      this.instances.delete(key);
    }
  }

  private listeners = new Set<() => void>();

  record(
    entityKey: string,
    tsSeconds: number,
    values: Record<string, number | undefined | null>,
  ): void {
    let series = this.entities.get(entityKey);
    if (!series) {
      series = new FixedRingSeries(Object.keys(values), 1800);
      this.entities.set(entityKey, series);
    }
    series.push(tsSeconds, values);
  }

  notifyTick(): void {
    this.versionCounter += 1;
    for (const fn of this.listeners) fn();
  }

  get version(): number {
    return this.versionCounter;
  }

  get(entityKey: string, instanceId?: string): EntityTimeSeries | undefined {
    if (instanceId !== undefined && this.instances.get(entityKey) !== instanceId) return undefined;
    return this.entities.get(entityKey);
  }

  clear(): void {
    this.entities.clear();
    this.instances.clear();
    this.notifyTick();
  }

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => {
      this.listeners.delete(fn);
    };
  }
}

export const ringSeriesStore = new RingSeriesRegistry();
