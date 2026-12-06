export interface MetricCell {
  label: string;
  value: string;
  tone?: 'default' | 'ok' | 'warn' | 'err' | 'accent';
}

export type ColumnRole = 'pub' | 'hub' | 'sub';

export interface TopologyRatchetDims {
  pubW: number;
  pubH: number;
  hubW: number;
  hubH: number;
  subW: number;
  subH: number;
}

export const DEFAULT_RATCHET_DIMS: TopologyRatchetDims = {
  pubW: 296,
  pubH: 168,
  hubW: 388,
  hubH: 180,
  subW: 340,
  subH: 168,
};

// Persist grow-only card dimensions per stream so switching routes/tabs never causes re-shrink/jitter
export const streamRatchetStore = new Map<string, TopologyRatchetDims>();

export function getRatchetDims(streamKey: string): TopologyRatchetDims {
  const existing = streamRatchetStore.get(streamKey);
  if (existing) return existing;
  const init = { ...DEFAULT_RATCHET_DIMS };
  streamRatchetStore.set(streamKey, init);
  return init;
}

export interface CardNodeData extends Record<string, unknown> {
  nodeKey: string;
  columnRole: ColumnRole;
  minWidthPx: number;
  onMeasure?: (role: ColumnRole, widthPx: number, heightPx: number) => void;
  selected: boolean;
  badge: string;
  title: string;
  subtitle: string;
  cells: MetricCell[];
  footerLeft?: string;
  footerRight?: string;
  status: 'ok' | 'warn' | 'err' | 'closed';
  turnRelayed?: boolean;
  pliThrottleFlash?: boolean;
}
