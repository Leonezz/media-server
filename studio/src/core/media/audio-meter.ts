export function createAudioLevelMeter(
  source: MediaStream | HTMLMediaElement,
  onLevel: (leftDb: number, rightDb: number) => void,
): () => void {
  let ctx: AudioContext | null = null;
  let timer: number | undefined;
  try {
    ctx = new AudioContext();
    const splitter = ctx.createChannelSplitter(2);
    const leftAn = ctx.createAnalyser();
    const rightAn = ctx.createAnalyser();
    leftAn.fftSize = 256;
    rightAn.fftSize = 256;

    if (source instanceof MediaStream) {
      if (source.getAudioTracks().length === 0) {
        void ctx.close();
        return () => {};
      }
      const node = ctx.createMediaStreamSource(source);
      node.connect(splitter);
    } else {
      const node = ctx.createMediaElementSource(source);
      node.connect(splitter);
      node.connect(ctx.destination);
    }

    splitter.connect(leftAn, 0);
    splitter.connect(rightAn, 1);

    const bufL = new Float32Array(leftAn.fftSize);
    const bufR = new Float32Array(rightAn.fftSize);

    const calcDb = (arr: Float32Array): number => {
      let sum = 0;
      for (let i = 0; i < arr.length; i++) sum += arr[i] * arr[i];
      const rms = Math.sqrt(sum / arr.length);
      if (rms < 1e-5) return -60;
      return Math.max(-60, Math.min(0, 20 * Math.log10(rms)));
    };

    timer = window.setInterval(() => {
      if (ctx?.state === 'suspended') void ctx.resume().catch(() => {});
      leftAn.getFloatTimeDomainData(bufL);
      rightAn.getFloatTimeDomainData(bufR);
      const l = calcDb(bufL);
      const r = calcDb(bufR);
      onLevel(l, r <= -59.5 ? l : r);
    }, 100);
  } catch {
    // ignore AudioContext capture restrictions
  }

  return () => {
    if (timer !== undefined) window.clearInterval(timer);
    if (ctx && ctx.state !== 'closed') void ctx.close().catch(() => {});
  };
}
