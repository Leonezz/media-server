import type { EventPage, EventRecord } from '@/types/observability';

export interface FeedState {
  generation: number;
  eventCursor: string | null;
  events: EventRecord[];
}

export function applyPage(
  previous: FeedState, generation: number, expected: string | null, page: EventPage,
): FeedState {
  if (generation !== previous.generation || previous.eventCursor !== expected) return previous;
  if (typeof page?.cursor !== 'string' || !page.cursor ||
      !['ok', 'gap', 'reset'].includes(page.status) || !Array.isArray(page.events)) {
    throw new Error('Invalid event batch');
  }
  const events = page.status === 'ok' ? [...previous.events] : [];
  const seen = new Set(events.map((e) => e.runtime_id + '.' + e.seq));
  for (const event of page.events) {
    if (typeof event?.runtime_id !== 'string' || !event.runtime_id ||
        typeof event.seq !== 'string' || !/^\d+$/.test(event.seq)) {
      throw new Error('Invalid event identity');
    }
    const key = event.runtime_id + '.' + event.seq;
    if (!seen.has(key)) events.unshift(event);
    seen.add(key);
  }
  return { generation, eventCursor: page.cursor, events: events.slice(0, 300) };
}

export async function readEventPages(
  body: ReadableStream<Uint8Array>, apply: (page: EventPage) => void,
): Promise<void> {
  const reader = body.pipeThrough(new TextDecoderStream('utf-8', { fatal: true })).getReader();
  let pending = '';
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      pending += value;
      if (pending.length > 4 * 1024 * 1024) throw new Error('Event batch too large');
      const frames = pending.split(/\r?\n\r?\n/);
      pending = frames.pop() ?? '';
      for (const frame of frames) {
        const data = frame.split(/\r?\n/).filter((l) => l.startsWith('data:'))
          .map((l) => l.slice(5).trimStart()).join('\n');
        if (data) apply(JSON.parse(data) as EventPage);
      }
    }
  } finally {
    // A failing cancel must not replace a parse or delivery failure.
    await reader.cancel().catch(() => {});
    reader.releaseLock();
  }
}
