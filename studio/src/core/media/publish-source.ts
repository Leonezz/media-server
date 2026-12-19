import { MediaFailure } from './media-error.ts';
import { createSyntheticTestSource } from '../test-source.ts';

export interface PublishInput {
  app: string;
  stream: string;
  width: number;
  height: number;
  fps: number;
  sourceKind: 'test' | 'camera' | 'screen' | 'file';
  localFile?: File | null;
}

export async function openPublishSource(input: PublishInput) {
  const { width, height, fps, sourceKind, localFile } = input;
  if (sourceKind === 'test') {
    return createSyntheticTestSource({ width, height, fps, label: `${input.app}/${input.stream}` });
  }
  let stream: MediaStream;
  let release: (() => void) | undefined;
  if (sourceKind === 'camera') {
    stream = await navigator.mediaDevices.getUserMedia({ video: { width, height, frameRate: fps }, audio: true });
  } else if (sourceKind === 'screen') {
    stream = await navigator.mediaDevices.getDisplayMedia({ video: { frameRate: fps }, audio: true });
  } else {
    if (!localFile) throw new MediaFailure('chooseSource');
    const video = document.createElement('video') as HTMLVideoElement & {
      captureStream?: (fps?: number) => MediaStream;
      mozCaptureStream?: (fps?: number) => MediaStream;
    };
    const capture = video.captureStream ?? video.mozCaptureStream;
    if (!capture) throw new MediaFailure('captureUnsupported');
    video.src = URL.createObjectURL(localFile);
    release = () => { video.pause(); URL.revokeObjectURL(video.src); };
    video.loop = true;
    video.muted = true;
    try {
      await video.play();
      stream = capture.call(video, fps);
    } catch (error) {
      release();
      throw error;
    }
  }
  return { stream, stop() { release?.(); for (const track of stream.getTracks()) track.stop(); } };
}
