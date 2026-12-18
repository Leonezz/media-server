import type { BoxParser, UTCTiming } from 'dashjs';
import { assetRequest } from './media-request.ts';

// Only the callbacks used by dash.js's HTTP driver. The player still owns
// retries, ABR, MPD updates, ISO box parsing, presentation and MSE.
type Progress = {
  lengthComputable: boolean; loaded?: number; total?: number;
  data?: ArrayBuffer; noTrace?: boolean;
};
interface DashRequest {
  url: string;
  method: string;
  headers?: Record<string, string>;
  responseType?: string;
  timeout?: number;
  customData: {
    abort?: () => void;
    onabort?: () => void;
    onprogress?: (event: Progress) => void;
    onloadend?: () => void;
    ontimeout?: (event: Progress) => void;
  };
}

interface DashResponse {
  url?: string;
  status?: number;
  statusText?: string;
  headers?: Record<string, string>;
  data?: ArrayBuffer | string;
}

// YAMS embeds its clock in the MPD. External time services would bypass the
// scoped media loaders, including when the MPD suggests a different host.
export function directClock(this: { parent: { getUTCTimingSources(): UTCTiming[] } }) {
  const getSources = this.parent.getUTCTimingSources;
  return {
    getUTCTimingSources: () => getSources().filter(s => s.schemeIdUri === 'urn:mpeg:dash:utc:direct:2014'),
  };
}

// Both built-in loaders follow redirects. Install per-player replacements
// instead of changing fetch or XMLHttpRequest for the rest of Studio.
export function dashTransport(manifest: string, lifetime: AbortSignal) {
  return function loader() {
    let parser: BoxParser | undefined;
    const pending = new Set<AbortController>();
    const reset = () => { for (const item of pending) item.abort(); };
    async function load(req: DashRequest, res: DashResponse) {
      const controller = new AbortController();
      const events = req.customData;
      pending.add(controller);
      events.abort = () => controller.abort();
      const timeout = AbortSignal.timeout(req.timeout && req.timeout > 0 ? req.timeout : 30000);
      const signal = AbortSignal.any([lifetime, controller.signal, timeout]);
      const binary = req.responseType === 'arraybuffer';
      const limit = binary ? 64 * 1024 * 1024 : 2 * 1024 * 1024;
      let body: ReadableStreamDefaultReader<Uint8Array<ArrayBuffer>> | undefined;
      try {
        signal.throwIfAborted();
        if (req.method !== 'GET') throw Error('Unexpected DASH method');
        const range = new Headers(req.headers).get('Range');
        const response = await fetch(assetRequest(manifest, req.url, {
          signal, headers: range ? { Range: range } : {},
        }));
        signal.throwIfAborted();
        res.url = response.url;
        res.status = response.status;
        res.statusText = response.statusText;
        res.headers = Object.fromEntries(response.headers);
        body = response.body?.getReader();
        if (!response.ok || !body) return;
        let bytes = new Uint8Array(0);
        let size = 0;
        let loaded = 0;
        for (;;) {
          const { value, done } = await body.read();
          signal.throwIfAborted();
          if (done) {
            body.releaseLock();
            body = undefined;
            break;
          }
          if (!value.length) continue;
          loaded += value.length;
          if (loaded > limit) throw Error('DASH response too large');
          if (size + value.length > bytes.length) {
            const larger = new Uint8Array(Math.min(limit, Math.max(bytes.length * 2, size + value.length)));
            larger.set(bytes.subarray(0, size));
            bytes = larger;
          }
          bytes.set(value, size);
          size += value.length;
          // Only FetchLoader is configured with a parser. Deliver complete
          // CMAF chunks before the end of a low-latency segment.
          const info = binary && parser?.findLastTopIsoBoxCompleted(['moov', 'mdat'], bytes.subarray(0, size), 0);
          if (info && info.found) {
            const end = info.startOffsetOfLastFoundTargetBox + info.sizeOfLastFoundTargetBox;
            events.onprogress?.({ data: bytes.slice(0, end).buffer, lengthComputable: false, noTrace: true });
            bytes.copyWithin(0, end, size);
            size -= end;
          }
        }
        res.data = binary ? bytes.slice(0, size).buffer : new TextDecoder().decode(bytes.subarray(0, size));
        events.onprogress?.({ lengthComputable: true, loaded, total: loaded });
      } catch {
        res.status = 0;
        res.data = undefined;
        if (timeout.aborted) events.ontimeout?.({ lengthComputable: false });
      } finally {
        pending.delete(controller);
        void body?.cancel().catch(() => {});
        if (controller.signal.aborted || lifetime.aborted) events.onabort?.();
        else events.onloadend?.();
      }
    }
    return {
      load, reset, resetInitialSettings: reset,
      abort: (req: DashRequest) => req.customData.abort?.(),
      setConfig: ({ boxParser }: { boxParser: BoxParser }) => { parser = boxParser; },
    };
  };
}
