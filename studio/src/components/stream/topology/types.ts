import type { Dimensions } from '@xyflow/react';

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

export interface TopologyLayout {
  dims: TopologyRatchetDims;
  measured: Map<string, Dimensions>;
}

// React Flow owns the measurements. Keep actual sizes per node even when
// layout columns can only grow, so a metric refresh retains handle bounds.
export function updateTopologyLayout(
  previous: TopologyLayout,
  nodes: readonly { id: string; data: Pick<CardNodeData, 'columnRole'> }[],
  updates: ReadonlyMap<string, Dimensions>,
): TopologyLayout {
  let dims = previous.dims;
  const measured = new Map<string, Dimensions>();
  for (const { id, data } of nodes) {
    const size = updates.get(id) ?? previous.measured.get(id);
    if (!size) continue;
    measured.set(id, size);
    const w = `${data.columnRole}W` as const;
    const h = `${data.columnRole}H` as const;
    if (size.width > dims[w] + 1 || size.height > dims[h] + 1) {
      dims = { ...dims, [w]: Math.max(size.width, dims[w]), [h]: Math.max(size.height, dims[h]) };
    }
  }
  return { dims, measured };
}
