import { useMemo } from 'react';
import { Check, ExternalLink } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { sanitizeExternalHttpUrl } from '@/core/url-safety';

export function GrafanaTab({
  extGrafanaUrl,
  setExtGrafanaUrl,
  extGrafanaEmbedUrl,
  setExtGrafanaEmbedUrl,
  savedFlag,
  onSaveUrls,
}: {
  extGrafanaUrl: string;
  setExtGrafanaUrl: (v: string) => void;
  extGrafanaEmbedUrl: string;
  setExtGrafanaEmbedUrl: (v: string) => void;
  savedFlag: boolean;
  onSaveUrls: () => void;
}) {
  const resolvedGrafanaIframeUrl = useMemo(() => {
    const embed = extGrafanaEmbedUrl.trim();
    if (embed) return sanitizeExternalHttpUrl(embed);
    const base = sanitizeExternalHttpUrl(extGrafanaUrl);
    if (!base) return '';
    return `${base.replace(/\/+$/, '')}/d/yams-overview/yams-media-server?orgId=1&kiosk&theme=dark&refresh=5s`;
  }, [extGrafanaEmbedUrl, extGrafanaUrl]);

  return (
    <div className="flex-1 flex flex-col gap-3 min-h-0">
      <div className="p-3 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-wrap items-center justify-between gap-2.5 text-xs shrink-0">
        <div className="flex flex-wrap items-center gap-2 flex-1 min-w-[280px] mono-num">
          <span className="font-sans font-semibold text-zinc-200 shrink-0">Grafana 地址:</span>
          <input
            value={extGrafanaUrl}
            onChange={(e) => setExtGrafanaUrl(e.target.value)}
            placeholder="http://127.0.0.1:3000"
            className="h-7 w-48 px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-200"
          />
          <span className="font-sans text-zinc-400 shrink-0">指定嵌入面板 URL:</span>
          <input
            value={extGrafanaEmbedUrl}
            onChange={(e) => setExtGrafanaEmbedUrl(e.target.value)}
            placeholder="留空默认加载预置 YAMS Media Server 大盘 (?kiosk&theme=dark)"
            className="h-7 flex-1 min-w-[220px] px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-200"
          />
        </div>

        <div className="flex items-center gap-2">
          <Button size="xs" variant="primary" onClick={onSaveUrls}>
            {savedFlag ? <Check className="w-3 h-3" /> : null}
            <span>{savedFlag ? '已保存' : '保存地址'}</span>
          </Button>
          {resolvedGrafanaIframeUrl ? (
            <a
              href={resolvedGrafanaIframeUrl}
              target="_blank"
              rel="noreferrer"
              className="h-7 px-2.5 rounded border border-zinc-700 bg-zinc-900 text-zinc-200 hover:bg-zinc-800 flex items-center gap-1 text-xs"
            >
              <span>新窗口打开</span>
              <ExternalLink className="w-3 h-3" />
            </a>
          ) : (
            <span className="h-7 px-2.5 rounded border border-zinc-800 bg-zinc-950 text-zinc-500 flex items-center gap-1 text-xs">
              <span>新窗口打开</span>
              <ExternalLink className="w-3 h-3" />
            </span>
          )}
        </div>
      </div>

      {resolvedGrafanaIframeUrl ? (
        <iframe
          src={resolvedGrafanaIframeUrl}
          title="Grafana Embedded Dashboard"
          className="flex-1 w-full min-h-0 rounded-xl border border-zinc-800 bg-zinc-950"
        />
      ) : (
        <div className="flex-1 w-full min-h-0 rounded-xl border border-zinc-800 bg-zinc-950 flex items-center justify-center text-xs text-zinc-500 px-6 text-center">
          请输入有效的 http:// 或 https:// Grafana 地址（不允许内嵌凭据或其他协议）
        </div>
      )}
    </div>
  );
}
