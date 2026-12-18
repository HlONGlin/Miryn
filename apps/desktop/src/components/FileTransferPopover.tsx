import { useEffect, useRef, useState } from 'react';
import { ArrowLeft, Download, Folder, FolderOpen, Upload } from 'lucide-react';
import { bridge, errorText, isAndroid, isNative, type FileReceipt, type FileTransferDirInfo, type RemoteFileEntry } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';
import { FileTransferDirectorySheet } from './FileTransferDirectorySheet';
import { MobileSheet } from './MobileSheet';
import { touchFeedback } from '../lib/useMobileDesktopInput';
import { FileQueue, type Transfer } from '../lib/fileQueue';

const labels = {
  queued: '排队中', active: '传输中', verifying: '校验中', cancelling: '取消中',
  cancelled: '已取消', failed: '失败', complete: '已完成',
};
const base64Limit = 64 * 1024 * 1024;

function base64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onerror = () => reject(reader.error ?? Error('无法读取文件'));
    reader.onload = () => resolve(String(reader.result).split(',', 2)[1] ?? '');
    reader.readAsDataURL(file);
  });
}

function sizeText(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 ** 2) return `${(bytes / 1024).toFixed(1)} KiB`;
  if (bytes < 1024 ** 3) return `${(bytes / 1024 ** 2).toFixed(1)} MiB`;
  return `${(bytes / 1024 ** 3).toFixed(1)} GiB`;
}

export function FileTransferPopover({ open, remote, deviceId, onClose }: {
  open: boolean; remote: boolean; deviceId: string; onClose: () => void;
}) {
  const notify = useMirynStore((state) => state.notify);
  const [tab, setTab] = useState<'send' | 'browse'>('send');
  const [dir, setDir] = useState('');
  const [entries, setEntries] = useState<RemoteFileEntry[]>([]);
  const [loading, setLoading] = useState(false);
  const [browseError, setBrowseError] = useState('');
  const [items, setItems] = useState<Transfer[]>([]);
  const [queue] = useState(() => new FileQueue(setItems));
  const [refresh, setRefresh] = useState(0);
  const [picking, setPicking] = useState(false);
  const [localDir, setLocalDir] = useState<FileTransferDirInfo | null>(null);
  const [dirSheet, setDirSheet] = useState(false);
  useEffect(() => {
    const unsubscribe = useMirynStore.subscribe(({ lockState }) => {
      if (lockState.locked) {
        pickerScope.current = null;
        queue.clear();
      }
    });
    return () => { unsubscribe(); queue.clear(); };
  }, [deviceId, queue]);
  const pickerScope = useRef<object | null>(null);
  const dropArea = useRef<HTMLButtonElement>(null);
  const input = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (!open) { setDirSheet(false); return; }
    void bridge.getFileTransferDir().then(setLocalDir).catch(() => {});
  }, [open]);

  useEffect(() => {
    pickerScope.current = open ? {} : null;
    return () => { pickerScope.current = null; };
  }, [deviceId, open]);

  async function changeLocalDir() {
    if (isAndroid) { setDirSheet(true); return; }
    try {
      const updated = await bridge.pickFileTransferDir();
      if (updated) {
        setLocalDir(updated);
        notify(`本机快传目录已更新 · ${updated.dir}`);
      }
    } catch (error) { notify(errorText(error)); }
  }

  async function openLocalDir() {
    try {
      await bridge.openFileTransferDir();
      if (isAndroid) notify('已复制目录路径，可粘贴到文件管理器');
    }
    catch (error) { notify(errorText(error)); }
  }

  function transferFile(name: string, disk: boolean, work: (id: string, signal: AbortSignal) => Promise<FileReceipt>, cleanup?: () => void) {
    if (useMirynStore.getState().lockState.locked) { cleanup?.(); return; }
    queue.enqueue(name, async (signal, progress) => {
      const id = crypto.randomUUID();
      const unlisten = await bridge.fileProgress((event) => {
        if (event.transferId === id) progress(event.sent, event.total);
      }, disk);
      const cancel = () => { void bridge.cancelFileTransfer(id).catch(() => {}); };
      try {
        signal.throwIfAborted();
        signal.addEventListener('abort', cancel, { once: true });
        const receipt = await work(id, signal);
        if (!signal.aborted) setRefresh(value => value + 1);
        return receipt.remotePath;
      } finally {
        signal.removeEventListener('abort', cancel);
        unlisten();
      }
    }, cleanup);
  }

  function uploadPath(path: string) {
    const name = path.replaceAll(String.fromCharCode(92), '/').split('/').at(-1) || path;
    transferFile(name, true, id => bridge.fileFromDisk(deviceId, path, id),
      isAndroid ? () => { void bridge.discardUpload(path).catch(() => {}); } : undefined);
  }

  async function pick() {
    if (!remote) { input.current?.click(); return; }
    const scope = pickerScope.current;
    setPicking(true);
    try {
      const paths = isAndroid ? [await bridge.pickUpload()] : await bridge.pickUploads();
      queue.batch(() => {
        for (const path of paths) {
          if (!path) continue;
          if (scope && pickerScope.current === scope) uploadPath(path);
          else if (isAndroid) void bridge.discardUpload(path).catch(() => {});
        }
      });
    } catch (error) { notify(errorText(error)); }
    finally { setPicking(false); }
  }

  function uploadFallback(file: File) {
    if (!isNative) { notify('已接收预览文件'); return; }
    transferFile(file.name, false, async (id, signal) => {
      if (file.size > base64Limit) throw Error('请从磁盘选择大文件以流式发送');
      const bytes = await base64(file);
      signal.throwIfAborted();
      return bridge.fileTransfer(deviceId, file.name, bytes, id);
    });
  }

  useEffect(() => {
    if (!open || tab !== 'send' || !remote || isAndroid) return;
    let alive = true;
    let dispose: (() => void) | undefined;
    void bridge.droppedFiles((paths, point) => {
      if (!alive) return;
      const bounds = dropArea.current?.getBoundingClientRect();
      const x = point.x / window.devicePixelRatio;
      const y = point.y / window.devicePixelRatio;
      if (bounds && x >= bounds.left && x <= bounds.right && y >= bounds.top && y <= bounds.bottom) {
        queue.batch(() => paths.forEach(uploadPath));
      }
    }).then((stop) => { if (alive) dispose = stop; else stop(); }).catch((error) => { if (alive) notify(errorText(error)); });
    return () => { alive = false; dispose?.(); };
  }, [deviceId, open, tab, remote]);

  useEffect(() => {
    if (!open || tab !== 'browse' || !remote) return;
    let alive = true;
    setLoading(true);
    setBrowseError('');
    void bridge.listRemoteFiles(deviceId, dir || null).then((list) => {
      if (alive) setEntries(list);
    }).catch((error) => {
      if (alive) { setEntries([]); setBrowseError(errorText(error)); }
    }).finally(() => { if (alive) setLoading(false); });
    return () => { alive = false; };
  }, [deviceId, dir, open, tab, remote, refresh]);

  if (!open) return null;
  const busy = picking || (isAndroid && items.some(item => ['queued', 'active', 'verifying', 'cancelling'].includes(item.status)));
  const content = <>
    <div className="flex items-center justify-between gap-2">
      <div className="seg file-tabs" role="group" aria-label="文件快传方向">
        <button type="button" className={tab === 'send' ? 'seg-btn active' : 'seg-btn'} aria-pressed={tab === 'send'}
          onClick={() => { if (isAndroid) touchFeedback(); setTab('send'); }}>发送文件</button>
        <button type="button" className={tab === 'browse' ? 'seg-btn active' : 'seg-btn'} aria-pressed={tab === 'browse'} disabled={!remote}
          onClick={() => { if (isAndroid) touchFeedback(); setTab('browse'); }}>远端文件</button>
      </div>
      {!isAndroid && <button type="button" className="close-icon-btn" aria-label="关闭文件快传" onClick={onClose}>✕</button>}
    </div>
    {localDir && <div className="remote-file-directory" style={{ fontSize: '11.5px', gap: '6px' }}>
      <span className="truncate mono" style={{ flex: 1, opacity: 0.85 }} title={`本机保存/接收目录：${localDir.dir}`}>
        本机目录：{localDir.dir}
      </span>
      <button type="button" className="quick-text-button" style={{ flexShrink: 0 }} onClick={() => void changeLocalDir()}>{isAndroid ? '修改目录' : '更改'}</button>
      <button type="button" className="quick-text-button" style={{ flexShrink: 0, display: 'inline-flex', alignItems: 'center', gap: '3px' }} onClick={() => void openLocalDir()}>
        <FolderOpen size={12} />{isAndroid ? '复制路径' : '打开'}
      </button>
    </div>}
    {isAndroid && dirSheet && <FileTransferDirectorySheet onClose={() => setDirSheet(false)} onSaved={(info) => {
      setLocalDir(info);
      notify(`本机快传目录已更新 · ${info.dir}`);
    }} />}
    {tab === 'send' ? <>
      <input ref={input} type="file" multiple hidden onChange={(event) => {
        const files = Array.from(event.currentTarget.files ?? []);
        event.currentTarget.value = '';
        queue.batch(() => files.forEach(uploadFallback));
      }} />
      <button type="button" ref={dropArea} className="drop-area" disabled={(isNative && !remote) || busy}
        onClick={() => void pick()} onDragOver={(event) => event.preventDefault()} onDrop={(event) => {
          event.preventDefault();
          if (!isNative || isAndroid) queue.batch(() => Array.from(event.dataTransfer.files).forEach(uploadFallback));
        }}>
        <Upload size={15} />
        {isNative && !remote ? '当前会话没有文件传输通道' : isAndroid ? '选择要发送的文件' : '拖入多个文件，或点击多选'}
      </button>
    </> : <>
      <div className="remote-file-directory mono">
        <button type="button" className="close-icon-btn" disabled={!dir} aria-label="上一级"
          onClick={() => setDir(dir.split('/').slice(0, -1).join('/'))}><ArrowLeft size={15} /></button>
        <span className="truncate" title={dir || '/'}>/{dir}</span>
      </div>
      <div className="remote-files">
        {loading ? <p>正在读取…</p> : browseError ? <p role="alert">{browseError}</p> : !entries.length ? <p>此目录为空</p> :
          entries.map((entry) => <div className="remote-file-row" key={entry.path}>
            {entry.is_dir ? <button className="remote-file-name truncate" type="button" title={entry.name} onClick={() => setDir(entry.path)}>
              <Folder size={14} /><span className="truncate">{entry.name}</span>
            </button> : <>
              <span className="truncate" title={entry.name}>{entry.name}</span>
              <span className="mono shrink-0">{sizeText(entry.size)}</span>
              <button className="btn btn-ghost" type="button" onClick={() => transferFile(entry.name, true,
                (id) => bridge.downloadFile(deviceId, entry.path, entry.name, id))}><Download size={13} />下载</button>
            </>}
          </div>)}
      </div>
    </>}
    {items.length > 0 && <section className="file-transfer-state" aria-label="传输队列">
      <div className="flex items-center justify-between">
        <strong>传输队列 · {items.filter(item => item.status === 'complete').length}/{items.length} 已完成</strong>
        <button className="quick-text-button" onClick={() => queue.dismissFinished()}>清除已结束</button>
      </div>
      <div style={{ maxHeight: 'min(28vh, 200px)', overflowY: 'auto' }}>
        {items.map(item => <div key={item.id} style={{ padding: '6px 0' }}>
          <div className="flex items-center justify-between gap-2">
            <span className="truncate" title={item.name}>{item.name}</span>
            <span className="mono shrink-0">{item.status === 'active' ? item.percent + '%' : labels[item.status]}</span>
            {['queued', 'active', 'verifying'].includes(item.status) &&
              <button className="quick-text-button shrink-0" onClick={() => queue.cancel(item.id)}>取消</button>}
            {['failed', 'cancelled'].includes(item.status) &&
              <button className="quick-text-button shrink-0" disabled={!item.retryable && busy}
                onClick={() => item.retryable ? queue.retry(item.id) : void pick()}>{item.retryable ? '重试' : '重选'}</button>}
          </div>
          <div className="progress-bar" role="progressbar" aria-label={item.name} aria-valuenow={item.percent}>
            <div style={{ width: item.percent + '%' }} />
          </div>
          {(item.savedPath || item.error) && <div className="mono truncate" title={item.error || item.savedPath}>
            {item.error || item.savedPath}
          </div>}
        </div>)}
      </div>
    </section>}
  </>;
  return isAndroid
    ? <MobileSheet title="文件快传" className="android-remote-sheet" onClose={onClose}><div className="android-remote-files">{content}</div></MobileSheet>
    : <div className="file-popover show" aria-label="文件快传">{content}</div>;
}
