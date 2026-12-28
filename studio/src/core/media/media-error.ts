import messages from './media-error.zh-CN.json' with { type: 'json' };

export type MediaIssue = keyof typeof messages;
export type MoqTrackRole = 'catalog' | 'video' | 'audio';

export function mediaHint(issue?: MediaIssue) {
  return issue && messages[issue];
}

// Browser exceptions may quote a URL, SDP line or media payload. Keep the
// original cause for inspection and build UI text only from reviewed fields.
export class MediaFailure extends Error {
  readonly code: MediaIssue;
  #hint: string;

  constructor(code: MediaIssue, options?: ErrorOptions) {
    super(code, options);
    this.code = code;
    this.#hint = messages[code];
  }

  static from(code: MediaIssue, cause: unknown) {
    return cause instanceof MediaFailure ? cause : new MediaFailure(code, { cause });
  }

  static text(error: unknown, fallback: MediaIssue = 'playback') {
    return error instanceof MediaFailure && #hint in error ? error.#hint : messages[fallback];
  }

  static replayLimit(max: number) {
    if (!Number.isSafeInteger(max) || max < 0) return new MediaFailure('playback');
    const failure = new MediaFailure('invalidReplay');
    failure.#hint = messages.invalidReplay.replace('{max}', String(max));
    return failure;
  }

  static http(
    code: 'signaling' | 'liveRequest' | 'standardFlvRejected' | 'uploadUnconfirmed' | 'moqUnavailable' | 'hlsPlayback'
      | 'dashManifest' | 'dashTransport' | 'dashPlayback',
    status: number, options?: ErrorOptions,
  ) {
    const failure = new MediaFailure(code, options);
    if (Number.isInteger(status) && status >= 100 && status <= 599) {
      const detail = ` (HTTP ${status})`;
      failure.message += detail;
      failure.#hint += detail;
    }
    if (code === 'uploadUnconfirmed') failure.#hint += messages.uploadAdvice;
    return failure;
  }

  static track(
    operation: 'PUBLISH' | 'SUBSCRIBE', role: MoqTrackRole,
    code: 'trackUnanswered' | 'trackRefused' | 'trackUnexpected',
    value?: bigint | number,
  ) {
    const failure = new MediaFailure(code);
    if ((operation !== 'PUBLISH' && operation !== 'SUBSCRIBE') ||
        (role !== 'video' && role !== 'audio' && role !== 'catalog')) return failure;
    const prefix = `${operation} '${role}' `;
    let suffix = '';
    if (typeof value === 'bigint' && value >= 0n && value < (1n << 64n)) suffix = ` (code=${value})`;
    if (typeof value === 'number' && Number.isSafeInteger(value) && value >= 0) suffix = ` (${value})`;
    failure.message = prefix + code + suffix;
    failure.#hint = prefix + failure.#hint + suffix;
    return failure;
  }
}
