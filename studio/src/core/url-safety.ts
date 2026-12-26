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
  if (!/^https?:\/\/[^/\\\s]/i.test(trimmed)) return fallback;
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

/** An omitted embed selects the built-in dashboard. Rejected input must stay disabled. */
export function monitoringUrl(raw: string | null | undefined): string | null {
  if (raw == null || !raw.trim()) return '';
  return sanitizeExternalHttpUrl(raw) || null;
}

/** Only the path prefix belongs to the base of a monitoring API. */
export function monitoringBaseUrl(raw: string | null): string {
  const safe = sanitizeExternalHttpUrl(raw);
  if (!safe) return '';
  const url = new URL(safe);
  return url.origin + url.pathname.replace(/\/+$/, '');
}

export function grafanaDashboardUrl(base: string, embed: string | null): string {
  if (embed === null) return '';
  if (embed.trim()) return sanitizeExternalHttpUrl(embed);
  const prefix = monitoringBaseUrl(base);
  return prefix
    ? prefix + '/d/yams-overview/yams-media-server?orgId=1&kiosk&theme=dark&refresh=5s'
    : '';
}
