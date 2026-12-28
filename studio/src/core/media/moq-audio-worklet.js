// Standalone AudioWorklet module, loaded from a same-origin Vite asset.
class MoqAudioCapture extends AudioWorkletProcessor {
  constructor({ processorOptions: { frames, capacity } }) {
    super();
    this.frames = frames;
    // Each buffer is either here or in flight on the port. A blocked main
    // thread cannot cause the rendering thread to queue unbounded PCM.
    this.free = Array.from({ length: capacity }, () => new Float32Array(2 * frames));
    this.port.onmessage = ({ data }) => {
      if (data === 'start') this.started = true;
      else this.free.push(data);
    };
    this.used = 0;
  }

  process(inputs) {
    if (this.overrun) return false;
    if (!this.started) return true;
    const [left, right = left] = inputs[0];
    // Graph startup can produce empty quanta before the source is connected.
    // Capture starts with the first samples, including genuine silent PCM.
    if (this.nextFrame === undefined) {
      if (!left?.length) return true;
      this.nextFrame = currentFrame;
    }
    // After capture starts, an empty quantum can mean a muted track in
    // Firefox. Preserve its duration using the next render's sample index.
    const end = currentFrame + (left?.length ?? 0);
    for (; this.nextFrame < end; this.nextFrame++) {
      const pcm = this.free[0];
      if (!pcm) {
        // Some Opus encoders collapse timestamp gaps. Report one terminal
        // overrun to prevent all subsequent audio from drifting behind video.
        this.overrun = true;
        this.port.postMessage(null);
        return false;
      }
      const i = this.nextFrame - currentFrame;
      pcm[this.used] = i < 0 ? 0 : left[i];
      pcm[this.frames + this.used] = i < 0 ? 0 : right[i];
      if (++this.used === this.frames) {
        this.free.shift();
        const frame = this.nextFrame + 1 - this.frames;
        this.port.postMessage({ frame, pcm }, [pcm.buffer]);
        this.used = 0;
      }
    }
    return true;
  }
}

registerProcessor('yams-moq-audio', MoqAudioCapture);
