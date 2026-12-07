import { useEffect, useRef, useState } from 'react';
import { ArrowLeft, Download, Folder, FolderOpen, Upload } from 'lucide-react';
import { bridge, errorText, isAndroid, isNative, type FileReceipt, type FileTransferDirInfo, type RemoteFileEntry } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';
import { FileTransferDirectorySheet } from './FileTransferDirectorySheet';
import { MobileSheet } from './MobileSheet';
import { touchFeedback } from '../lib/useMobileDesktopInput';

type Transfer = { name: string; percent: number; status: 'active' | 'verifying' | 'complete' | 'failed'; savedPath?: string };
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
  const [transfer, setTransfer] = useState<Transfer>();
  const [refresh, setRefresh] = useState(0);
  const [picking, setPicking] = useState(false);
  const [localDir, setLocalDir] = useState<FileTransferDirInfo | null>(null);
  const [dirSheet, setDirSheet] = useState(false);
  const transferring = useRef(false);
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

  async function transferFile(name: string, disk: boolean, work: (id: string) => Promise<FileReceipt>) {
    if (transferring.current) return;
    transferring.current = true;
    const id = crypto.randomUUID();
    const update = (percent: number, status: Transfer['status'], savedPath?: string) => setTransfer({ name, percent, status, savedPath });
    update(0, 'active');
    let unlisten: (() => void) | undefined;
    try {
      unlisten = await bridge.fileProgress((progress) => {
        if (progress.transferId !== id) return;
        const done = progress.sent === progress.total;
        update(done ? 99 : Math.floor(progress.sent / progress.total * 100), done ? 'verifying' : 'active');
      }, disk);
      const receipt = await work(id);
      update(100, 'complete', receipt.remotePath);
      setRefresh((value) => value + 1);
      notify(`文件已校验并保存 · ${receipt.remotePath}`);
    } catch (error) {
      update(0, 'failed');
      notify(errorText(error));
    } finally {
      transferring.current = false;
      unlisten?.();
    }
  }

  function uploadPath(path: string) {
    const name = path.replaceAll(String.fromCharCode(92), '/').split('/').at(-1) || path;
    return transferFile(name, true, (id) => bridge.fileFromDisk(deviceId, path, id));
  }

  async function pick() {
    if (!remote) { input.current?.click(); return; }
    const scope = pickerScope.current;
    setPicking(true);
    let path: string | null = null;
    try {
      path = await bridge.pickUpload();
      if (path && scope && pickerScope.current === scope) await uploadPath(path);
    } catch (error) { notify(errorText(error)); }
    finally {
      if (isAndroid && path) await bridge.discardUpload(path).catch(() => {});
      setPicking(false);
    }
  }

  function uploadFallback(file: File) {
    if (!isNative) { notify('已接收预览文件'); return; }
    if (file.size > base64Limit) { notify('请点击选择文件，从磁盘流式发送大文件'); return; }
    void transferFile(file.name, false, async (id) => bridge.fileTransfer(deviceId, file.name, await base64(file), id));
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
      if (bounds && x >= bounds.left && x <= bounds.right && y >= bounds.top && y <= bounds.bottom && paths[0]) {
        void uploadPath(paths[0]);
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
  const busy = picking || transfer?.status === 'active' || transfer?.status === 'verifying';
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
      <input ref={input} type="file" hidden onChange={(event) => {
        const file = event.currentTarget.files?.[0];
        event.currentTarget.value = '';
        if (file) uploadFallback(file);
      }} />
      <button type="button" ref={dropArea} className="drop-area" disabled={(isNative && !remote) || busy}
        onClick={() => void pick()} onDragOver={(event) => event.preventDefault()} onDrop={(event) => {
          event.preventDefault();
          if (event.dataTransfer.files[0]) uploadFallback(event.dataTransfer.files[0]);
        }}>
        <Upload size={15} />
        {isNative && !remote ? '当前会话没有文件传输通道' : isAndroid ? '选择要发送的文件' : '拖拽文件至此，或点击选择文件'}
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
              <button className="btn btn-ghost" type="button" disabled={busy} onClick={() => void transferFile(entry.name, true,
                (id) => bridge.downloadFile(deviceId, entry.path, entry.name, id))}><Download size={13} />下载</button>
            </>}
          </div>)}
      </div>
    </>}
    {transfer && <div aria-live="polite" className="file-transfer-state">
      <div className="flex items-center justify-between gap-2">
        <span className="mono truncate" title={transfer.name}>{transfer.name}</span>
        <span className="mono shrink-0">{transfer.status === 'verifying' ? '校验中' : transfer.status === 'failed' ? '传输失败' : `${transfer.percent}%`}</span>
      </div>
      <div className="progress-bar" role="progressbar" aria-label={transfer.name} aria-valuenow={transfer.percent}>
        <div style={{ width: `${transfer.percent}%` }} />
      </div>
      {transfer.savedPath && <div className="mono truncate" style={{ fontSize: '11px', opacity: 0.82, marginTop: '4px' }} title={transfer.savedPath}>
        已保存至：{transfer.savedPath}
      </div>}
    </div>}
  </>;
  return isAndroid
    ? <MobileSheet title="文件快传" className="android-remote-sheet" onClose={onClose}><div className="android-remote-files">{content}</div></MobileSheet>
    : <div className="file-popover show" aria-label="文件快传">{content}</div>;
}
