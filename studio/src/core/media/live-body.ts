import { MediaFailure } from './media-error.ts';

/** One fetch and one consumer per long-lived HTTP session. The reader is
 * advanced only after the previous chunk was accepted by the decoder. */
export async function readLiveBody(
  url: string,
  signal: AbortSignal,
  onSession: (key: string) => void,
  consume: (chunk: Uint8Array<ArrayBuffer>) => void | Promise<void>,
  notAcceptable: 'liveRequest' | 'standardFlvRejected' = 'liveRequest',
) {
  const response = await fetch(url, {
    credentials: 'omit', redirect: 'error', referrerPolicy: 'no-referrer', cache: 'no-store', signal,
  });
  if (!response.ok || !response.body) {
    await response.body?.cancel().catch(() => {});
    throw MediaFailure.http(response.status === 406 ? notAcceptable : 'liveRequest', response.status);
  }
  const reader = response.body.getReader();
  try {
    signal.throwIfAborted();
    const key = response.headers.get('X-Yams-Session-Id');
    if (key) onSession(key);
    for (;;) {
      const { value, done } = await reader.read();
      signal.throwIfAborted();
      if (done) return;
      if (value.length) await consume(value);
    }
  } finally {
    await reader.cancel().catch(() => {});
    reader.releaseLock();
  }
}
