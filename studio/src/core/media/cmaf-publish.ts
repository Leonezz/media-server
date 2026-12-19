import { MediaFailure } from './media-error.ts';
import { mediaUrl, type StreamTarget } from './media-request.ts';

export async function uploadCmaf(
  target: StreamTarget, file: Blob, method: 'POST' | 'PUT', signal: AbortSignal,
) {
  if (!file.size) throw new MediaFailure('emptyUpload');
  signal.throwIfAborted();
  // Submit the Blob directly. Reading it into JS would cost a second copy of the whole file.
  const response = await fetch(mediaUrl('cmaf', target), {
    method, body: file, headers: { 'Content-Type': 'video/mp4' },
    credentials: 'omit', redirect: 'error', referrerPolicy: 'no-referrer', signal,
  });
  await response.body?.cancel().catch(() => {});
  signal.throwIfAborted();
  if (response.status !== 200) {
    throw MediaFailure.http('uploadUnconfirmed', response.status);
  }
}
