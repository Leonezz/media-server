import messages from './request-error.zh-CN.json' with { type: 'json' };

const failures = {
  network: 'Network request failed',
  body: 'Failed to read the response body',
  invalidJson: 'Invalid JSON response',
  invalidResponse: 'Unexpected response structure',
  eventStreamMissing: 'Missing event stream',
  targetChanged: 'Server target changed',
  queryRejected: 'PromQL query rejected',
};

export class RequestError extends Error {
  readonly kind: keyof typeof failures;

  constructor(kind: keyof typeof failures, cause?: unknown) {
    super(failures[kind], { cause });
    this.kind = kind;
  }
}

export class HttpError<Status extends number = number> extends Error {
  readonly status: Status;

  constructor(status: Status) {
    super(`HTTP ${status}`);
    this.status = status;
  }
}

export const noJaegerTraces = messages.noJaegerTraces;

// Browser exceptions can quote URLs or response fragments, even for JSON parsing.
export function requestErrorText(action: keyof typeof messages.actions, error: unknown): string {
  const reason = error instanceof HttpError && Number.isInteger(error.status)
    && error.status >= 100 && error.status <= 599 ? `HTTP ${error.status}`
    : error instanceof RequestError ? messages.reasons[error.kind]
    : error instanceof DOMException && error.name === 'TimeoutError' ? messages.reasons.timeout
    : messages.reasons.unexpected;
  return `${messages.actions[action]}: ${reason}`;
}
