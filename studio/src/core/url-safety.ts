/**
 * Restrict externally configurable monitoring URLs (Prometheus, Grafana, Jaeger)
 * to `http://` or `https://` without embedded userinfo credentials so server-supplied
 * or stored values can never execute `javascript:` / `data:` / `blob:` payloads.
 */
export function sanitizeExternalHttpUrl(
  raw: string | null | undefined,
  fallback = '',
): string {
  const trimmed = raw?.trim() ?? '';
  if (!trimmed) return fallback;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
      return fallback;
    }
    parsed.username = '';
    parsed.password = '';
    return parsed.toString();
  } catch {
    return fallback;
  }
}
