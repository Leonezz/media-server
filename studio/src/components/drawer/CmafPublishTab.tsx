import { useEffect, useRef, useState } from 'react';
import { MediaFailure } from '@/core/media/media-error';
import { Button } from '@/components/ui/primitives';
import { uploadCmaf } from '@/core/media/cmaf-publish';
import { cmafLiveCommand } from '@/core/media/commands';
import { mediaUrl, type StreamTarget } from '@/core/media/media-request';
import { useStudioStore } from '@/core/store';

export function CmafPublishTab({ target, enabled, onOpenStream }: {
  target: StreamTarget;
  enabled: boolean;
  onOpenStream: () => void;
}) {
  const url = mediaUrl('cmaf', target);
  const generation = useStudioStore((s) => s.generation);
  const revision = useStudioStore((s) => s.discoveryRevision);
  const [file, setFile] = useState<File>();
  const [method, setMethod] = useState<'POST' | 'PUT'>('POST');
  const [state, setState] = useState<'idle' | 'sending' | 'sent' | 'failed'>('idle');
  const [message, setMessage] = useState('');
  const current = useRef<AbortController | null>(null);
  useEffect(() => {
    setState('idle');
    setMessage('');
    return () => {
      current.current?.abort();
      current.current = null;
    };
  }, [url, generation, revision, enabled]);

  const submit = async () => {
    if (!file || !enabled || current.current) return;
    const controller = current.current = new AbortController();
    setState('sending');
    setMessage('上传中，等待服务端确认…');
    try {
      await uploadCmaf(target, file, method,
        AbortSignal.any([controller.signal, AbortSignal.timeout(120000)]));
      if (controller !== current.current) return;
      setState('sent');
      setMessage('服务端已确认接收，文件推流结束。可在流详情查看归档。');
    } catch (error) {
      if (controller !== current.current) return;
      setState('failed');
      setMessage(controller.signal.aborted ? '已取消上传' :
        MediaFailure.text(error, 'upload'));
    } finally {
      if (current.current === controller) current.current = null;
    }
  };

  if (!enabled) return <p className="p-4 text-amber-300">当前服务未启用 CMAF 推流。</p>;
  const sending = state === 'sending';
  const command = cmafLiveCommand(target);
  return (
    <div className="p-4 space-y-4">
      <div className="space-y-2">
        <h3 className="font-medium text-zinc-100">上传分片 MP4</h3>
        <p className="text-zinc-400 leading-relaxed">文件需包含初始化段和媒体分片。CMAF 可接收 AC-3，MP3 需先转为 AAC 等受支持编码。按网络速度发送，关闭面板会取消上传。</p>
        <div className="flex gap-2 items-center">
          <select aria-label="CMAF 上传方式" value={method} disabled={sending}
            onChange={(e) => { setMethod(e.target.value as 'POST' | 'PUT'); setMessage(''); }}
            className="rounded border border-zinc-800 bg-zinc-950 p-1.5">
            <option>POST</option><option>PUT</option>
          </select>
          <code className="text-sky-300 break-all">{url}</code>
        </div>
        <input aria-label="CMAF 分片文件" type="file" disabled={sending} accept=".mp4,.fmp4,.cmfv,.cmfa"
          className="block w-full text-zinc-300 file:mr-2 file:rounded file:bg-zinc-800 file:px-3 file:py-2"
          onChange={(e) => { setFile(e.target.files?.[0]); setMessage(''); setState('idle'); }} />
        <div className="flex gap-2">
          {sending ? <Button variant="danger" onClick={() => current.current?.abort()}>取消上传</Button>
            : <Button variant="primary" disabled={!file?.size} onClick={() => void submit()}>开始上传</Button>}
          <Button variant="outline" disabled={sending} onClick={onOpenStream}>查看流详情</Button>
        </div>
        <p role="status" className={state === 'failed' ? 'text-amber-300' : 'text-zinc-300'}>{message}</p>
      </div>
      <div className="space-y-2 border-t border-zinc-800 pt-3">
        <div className="flex items-center justify-between">
          <h3 className="font-medium text-zinc-100">持续推流 · yam_client 测试源</h3>
          <Button size="xs" variant="outline" onClick={() => void navigator.clipboard.writeText(command)}>复制命令</Button>
        </div>
        <code className="block p-2.5 rounded bg-zinc-950 break-all text-amber-200">{command}</code>
      </div>
    </div>
  );
}
