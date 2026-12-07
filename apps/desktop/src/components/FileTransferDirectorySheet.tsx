import { useEffect, useState } from 'react';
import { Check, FolderOpen, RotateCcw } from 'lucide-react';
import { bridge, errorText, type FileTransferDirInfo } from '../lib/tauriBridge';
import { MobileSheet } from './MobileSheet';

export function FileTransferDirectorySheet({ onSaved, onClose }: {
  onSaved: (info: FileTransferDirInfo) => void;
  onClose: () => void;
}) {
  const [info, setInfo] = useState<FileTransferDirInfo | null>(null);
  const [loading, setLoading] = useState(true);
  const [customDir, setCustomDir] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    let alive = true;
    void bridge.pickFileTransferDir().then((current) => {
      if (alive) setInfo(current);
    }).catch((cause) => {
      if (alive) setError(errorText(cause));
    }).finally(() => {
      if (alive) setLoading(false);
    });
    return () => { alive = false; };
  }, []);

  async function save(dir: string | null) {
    setBusy(true);
    setError('');
    try {
      onSaved(await bridge.setFileTransferDir(dir));
      onClose();
    } catch (cause) { setError(errorText(cause)); }
    finally { setBusy(false); }
  }

  return <MobileSheet title="修改文件快传目录" onClose={() => { if (!busy) onClose(); }}>
    <div className="android-transfer-sheet" aria-busy={loading || busy}>
      {loading && <p className="setting-desc" role="status">正在检查可写目录…</p>}
      {!!info?.presets?.length && <div className="android-transfer-presets">
        {info.presets.map((preset) => <button type="button" key={preset.dir} className="android-transfer-preset"
          disabled={busy} onClick={() => void save(preset.isDefault ? null : preset.dir)}>
          <FolderOpen size={18} aria-hidden />
          <span><strong>{preset.label}</strong><code>{preset.dir}</code></span>
          {preset.dir === info.dir && <Check size={17} aria-label="当前目录" />}
        </button>)}
      </div>}
      <form className="android-transfer-custom" onSubmit={(event) => {
        event.preventDefault();
        if (!busy && customDir.trim()) void save(customDir.trim());
      }}>
        <label className="workbench-field">自定义目录
          <input value={customDir} onChange={(event) => setCustomDir(event.target.value)}
            placeholder="例如 工作资料 或 /storage/…" disabled={busy} autoComplete="off" spellCheck={false} />
        </label>
        <p className="setting-desc">输入文件夹名称会在默认目录下创建子文件夹，也可输入可写的绝对路径。</p>
        {error && <p className="android-transfer-error" role="alert">{error}</p>}
        <button type="submit" className="btn btn-primary" disabled={loading || busy || !customDir.trim()}>
          {busy ? '正在保存…' : '使用自定义目录'}
        </button>
      </form>
      {info && !info.isDefault && <button type="button" className="btn btn-secondary" disabled={busy}
        onClick={() => void save(null)}><RotateCcw size={15} />恢复默认</button>}
    </div>
  </MobileSheet>;
}
