/**
 * Built-in deterministic broadcast test signal generator (`测试源`):
 * - Canvas SMPTE color bars + anti-freeze moving bar + HH:MM:SS.mmm millisecond sync clock + frame counter
 * - WebAudio 1kHz 40ms top-of-second sync tone (-12 dBFS) for audio/video skew & lip-sync verification
 */

export interface SyntheticTestSourceHandle {
  stream: MediaStream;
  canvas: HTMLCanvasElement;
  stop: () => void;
}

const SMPTE_BARS = [
  '#e4e4e7',
  '#facc15',
  '#22d3ee',
  '#22c55e',
  '#e879f9',
  '#ef4444',
  '#3b82f6',
];

export function createSyntheticTestSource(opts: {
  width: number;
  height: number;
  fps: number;
  label?: string;
}): SyntheticTestSourceHandle {
  const { width, height, fps, label = 'YAMS TEST SOURCE' } = opts;
  const canvas = document.createElement('canvas');
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext('2d')!;

  let frameCount = 0;
  let stopped = false;

  const drawFrame = () => {
    if (stopped) return;
    frameCount += 1;
    const now = new Date();
    const ms = now.getMilliseconds();
    const isTopOfSecond = ms < 45;

    // 1. Top 72% SMPTE color bars
    const barW = width / SMPTE_BARS.length;
    for (let i = 0; i < SMPTE_BARS.length; i++) {
      ctx.fillStyle = SMPTE_BARS[i];
      ctx.fillRect(i * barW, 0, barW + 1, height * 0.72);
    }

    // 2. Lower 28% dark slate + moving anti-freeze indicator bar
    ctx.fillStyle = '#09090b';
    ctx.fillRect(0, height * 0.72, width, height * 0.28);

    const sweepX = ((now.getTime() % 2000) / 2000) * (width - width * 0.1);
    ctx.fillStyle = '#38bdf8';
    ctx.fillRect(sweepX, height * 0.76, width * 0.1, Math.max(8, height * 0.025));

    // 3. Top-of-second white flash border (pairs with 1kHz beep for A/V sync check)
    if (isTopOfSecond) {
      ctx.strokeStyle = '#ffffff';
      ctx.lineWidth = Math.max(6, width * 0.008);
      ctx.strokeRect(4, 4, width - 8, height - 8);
    }

    // 4. Center high-contrast millisecond sync clock box
    const boxW = width * 0.62;
    const boxH = height * 0.28;
    const boxX = (width - boxW) / 2;
    const boxY = height * 0.24;
    ctx.fillStyle = 'rgba(9, 9, 11, 0.88)';
    ctx.fillRect(boxX, boxY, boxW, boxH);
    ctx.strokeStyle = isTopOfSecond ? '#22c55e' : '#3f3f46';
    ctx.lineWidth = 2;
    ctx.strokeRect(boxX, boxY, boxW, boxH);

    const timeStr = `${now.toTimeString().slice(0, 8)}.${String(ms).padStart(3, '0')}`;
    ctx.fillStyle = '#f4f4f5';
    ctx.textAlign = 'center';
    ctx.font = `bold ${Math.round(height * 0.095)}px "JetBrains Mono", monospace`;
    ctx.fillText(timeStr, width / 2, boxY + boxH * 0.54);

    ctx.fillStyle = '#a1a1aa';
    ctx.font = `${Math.round(height * 0.036)}px "JetBrains Mono", monospace`;
    ctx.fillText(
      `${label} · ${width}x${height}@${fps} · FRAME #${String(frameCount).padStart(6, '0')}`,
      width / 2,
      boxY + boxH * 0.83,
    );
  };

  drawFrame();
  const intervalMs = Math.max(15, Math.round(1000 / fps));
  let drawTimer: number | undefined;
  let worker: Worker | null = null;
  let workerUrl: string | null = null;
  try {
    const blob = new Blob([`setInterval(() => postMessage(0), ${intervalMs});`], {
      type: 'application/javascript',
    });
    workerUrl = URL.createObjectURL(blob);
    worker = new Worker(workerUrl);
    worker.onmessage = drawFrame;
  } catch {
    drawTimer = window.setInterval(drawFrame, intervalMs);
  }
  const videoStream = canvas.captureStream(fps);

  // AudioContext 1kHz 40ms top-of-second sync tone
  let audioCtx: AudioContext | null = null;
  let beepTimer: number | undefined;
  const combined = new MediaStream();
  for (const vt of videoStream.getVideoTracks()) {
    combined.addTrack(vt);
  }

  try {
    audioCtx = new AudioContext({ sampleRate: 48000 });
    const dest = audioCtx.createMediaStreamDestination();
    // Keep silent baseline oscillator so Opus encoder continuously emits packets
    const silentOsc = audioCtx.createOscillator();
    const silentGain = audioCtx.createGain();
    silentGain.gain.value = 0.0001;
    silentOsc.connect(silentGain).connect(dest);
    silentOsc.start();

    let lastSecTriggered = -1;
    beepTimer = window.setInterval(() => {
      if (!audioCtx || audioCtx.state === 'closed') return;
      if (audioCtx.state === 'suspended') {
        void audioCtx.resume().catch(() => {});
      }
      const d = new Date();
      const s = d.getSeconds();
      if (s !== lastSecTriggered && d.getMilliseconds() < 120) {
        lastSecTriggered = s;
        const osc = audioCtx.createOscillator();
        const gain = audioCtx.createGain();
        osc.frequency.value = 1000;
        gain.gain.setValueAtTime(0.18, audioCtx.currentTime);
        gain.gain.exponentialRampToValueAtTime(0.001, audioCtx.currentTime + 0.045);
        osc.connect(gain).connect(dest);
        osc.start();
        osc.stop(audioCtx.currentTime + 0.05);
      }
    }, 25);

    for (const at of dest.stream.getAudioTracks()) {
      combined.addTrack(at);
    }
  } catch {
    // AudioContext optional in headless environments
  }

  return {
    stream: combined,
    canvas,
    stop: () => {
      stopped = true;
      if (worker) {
        worker.terminate();
        worker = null;
      }
      if (workerUrl) {
        URL.revokeObjectURL(workerUrl);
        workerUrl = null;
      }
      if (drawTimer !== undefined) window.clearInterval(drawTimer);
      if (beepTimer !== undefined) window.clearInterval(beepTimer);
      for (const t of combined.getTracks()) t.stop();
      if (audioCtx && audioCtx.state !== 'closed') {
        void audioCtx.close().catch(() => {});
      }
    },
  };
}
