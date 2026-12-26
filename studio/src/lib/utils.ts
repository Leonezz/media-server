import { type ClassValue, clsx } from 'clsx';
import { twMerge } from 'tailwind-merge';

export function cn(...inputs: ClassValue[]): string {
  return twMerge(clsx(inputs));
}

export function formatDurationMs(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return '0s';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const totalSec = Math.floor(ms / 1000);
  const h = Math.floor(totalSec / 3600);
  const m = Math.floor((totalSec % 3600) / 60);
  const s = totalSec % 60;
  if (h > 0) return `${h}h ${String(m).padStart(2, '0')}m`;
  if (m > 0) return `${m}m ${String(s).padStart(2, '0')}s`;
  return `${s}s`;
}

export function formatKbps(kbps: number | undefined | null): string {
  if (kbps === undefined || kbps === null || !Number.isFinite(kbps)) return '0 kbps';
  if (kbps >= 10_000) return `${(kbps / 1000).toFixed(2)} Mbps`;
  return `${Math.round(kbps).toLocaleString()} kbps`;
}

export function formatBytes(bytes: number | undefined | null): string {
  if (!bytes || !Number.isFinite(bytes)) return '0 B';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export function formatTimeClock(unixMs: number): string {
  const d = new Date(unixMs);
  return `${d.toTimeString().slice(0, 8)}.${String(d.getMilliseconds()).padStart(3, '0')}`;
}

export function shortId(id?: string | null): string {
  if (!id) return '-';
  if (id.length <= 10) return id;
  return id.slice(-6);
}

export function protocolBadgeStyle(proto: string): string {
  const p = proto.toLowerCase();
  if (p.includes('webrtc') || p.includes('whip') || p.includes('whep')) {
    return 'bg-sky-500/15 text-sky-300 border-sky-500/30';
  }
  if (p.includes('rtmp')) {
    return 'bg-orange-500/15 text-orange-300 border-orange-500/30';
  }
  if (p === 'srt' || p === 'srt_session') return 'bg-cyan-500/15 text-cyan-300 border-cyan-500/30';
  if (p === 'rist' || p === 'rist_session') return 'bg-teal-500/15 text-teal-300 border-teal-500/30';
  if (p.includes('gb28181')) return 'bg-amber-500/15 text-amber-300 border-amber-500/30';
  if (p.includes('rtsp')) {
    return 'bg-violet-500/15 text-violet-300 border-violet-500/30';
  }
  if (p.includes('fmp4') || p.includes('packager')) {
    return 'bg-amber-500/15 text-amber-300 border-amber-500/30';
  }
  if (p.includes('cmaf')) {
    return 'bg-pink-500/15 text-pink-300 border-pink-500/30';
  }
  if (p.includes('moq')) {
    return 'bg-lime-500/15 text-lime-300 border-lime-500/30';
  }
  if (p.includes('flv')) {
    return 'bg-teal-500/15 text-teal-300 border-teal-500/30';
  }
  if (p.includes('turn') || p.includes('stun')) {
    return 'bg-fuchsia-500/15 text-fuchsia-300 border-fuchsia-500/30';
  }
  return 'bg-zinc-800 text-zinc-300 border-zinc-700';
}
