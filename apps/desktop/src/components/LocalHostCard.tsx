import { useState } from 'react';
import { Copy, Eye, EyeOff, KeyRound, Link2, Pencil, RefreshCw } from 'lucide-react';
import { AndroidControlStatus } from './AndroidControlStatus';
import { isAndroid, isNative } from '../lib/tauriBridge';
import { copyText, useMirynStore } from '../stores/useMirynStore';

export function LocalHostCard() {
  const { localDeviceCode, meshStatus, hostEnabled, hostRunning, hostQuicPort, hostPending, toggleHost } = useMirynStore();
  const { shareCode, tempPassword, refreshTempPassword, hostCertificateSha256, hasFixedPassword, accessKey, setFixedPassword, notify } = useMirynStore();
  const publicRoom = useMirynStore((state) => state.publicRoom);
  const [editingFixed, setEditingFixed] = useState(false);
  const [fixedDraft, setFixedDraft] = useState('');
  const [showFixed, setShowFixed] = useState(false);
  const [savingFixed, setSavingFixed] = useState(false);

  async function saveFixed(event: React.FormEvent) {
    event.preventDefault();
    if (savingFixed) return;
    setSavingFixed(true);
    try {
      await setFixedPassword(fixedDraft.trim());
      setEditingFixed(false);
      notify(fixedDraft.trim() ? '本机固定密码已保存并立即生效' : '已清除本机固定密码');
    } catch (error) {
      notify(error instanceof Error ? error.message : String(error));
    } finally { setSavingFixed(false); }
  }
  return (
      <div className="local-card">
        <div className="local-head">
          <span className="local-label">本机设备码</span>
          <span className="local-actions">
            <button type="button" className="copy-mini-btn" id="copy-local-code-btn" disabled={localDeviceCode === "—"} onClick={() => void copyText(localDeviceCode, "已复制本机设备码")}>
              <Copy size={12} /> 复制
            </button>
            {shareCode.includes('@') && <button type="button" className="copy-mini-btn" aria-label="复制跨服分享码"
              title={`复制跨服分享码 ${shareCode}`} onClick={() => void copyText(shareCode, '已复制跨服分享码')}>
              <Link2 size={13} />
            </button>}
          </span>
        </div>
        <div className="local-code mono" id="local-code-text">{localDeviceCode}</div>
        <div className="local-password">
          <span className="local-label">临时密码</span>
          <strong className="mono">{tempPassword || '—'}</strong>
          <span className="local-actions">
            <button type="button" className="copy-mini-btn" title="复制临时密码" aria-label="复制临时密码" disabled={!tempPassword}
              onClick={() => void copyText(tempPassword, '已复制临时密码')}><Copy size={12} /></button>
            <button type="button" className="copy-mini-btn" title="刷新临时密码" aria-label="刷新临时密码" disabled={!hostRunning || hostPending}
              onClick={() => void refreshTempPassword()}><RefreshCw size={12} /></button>
          </span>
        </div>
        <div className="local-password local-fixed-row">
          <span className="local-label"><KeyRound size={11} style={{ marginRight: 3, verticalAlign: -1 }} />固定密码</span>
          <strong className="mono">{hasFixedPassword ? (showFixed ? accessKey : '••••••') : '未设置'}</strong>
          <span className="local-actions">
            {hasFixedPassword && <>
              <button type="button" className="copy-mini-btn" title={showFixed ? '隐藏固定密码' : '显示固定密码'} aria-label="切换固定密码可见性"
                onClick={() => setShowFixed(!showFixed)}>{showFixed ? <EyeOff size={12} /> : <Eye size={12} />}</button>
              <button type="button" className="copy-mini-btn" title="复制固定密码" aria-label="复制固定密码"
                onClick={() => void copyText(accessKey, '已复制固定密码')}><Copy size={12} /></button>
            </>}
            <button type="button" className="copy-mini-btn" title={hasFixedPassword ? '修改固定密码' : '设置固定密码'} aria-label="设置或修改固定密码"
              onClick={() => { setFixedDraft(accessKey); setEditingFixed(!editingFixed); }}><Pencil size={11} /></button>
          </span>
        </div>
        {editingFixed && <form className="local-fixed-edit" onSubmit={(event) => void saveFixed(event)}>
          <input
            type="password"
            className="mono"
            autoComplete="off"
            placeholder="新固定密码（留空清除）"
            value={fixedDraft}
            disabled={savingFixed}
            onChange={(event) => setFixedDraft(event.target.value)}
          />
          <button type="submit" className="copy-mini-btn" disabled={savingFixed}>{savingFixed ? '…' : '保存'}</button>
          <button type="button" className="copy-mini-btn" disabled={savingFixed} onClick={() => setEditingFixed(false)}>取消</button>
        </form>}
        {isNative ? <div className="local-host">
          <div className="local-status">
            <span className={hostRunning ? 'dot online' : 'dot offline'} />
            <span>{hostRunning ? `可被远控 · ${hostQuicPort}` : hostEnabled ? '被控服务待启动' : '仅主控模式'}</span>
          </div>
          {publicRoom && <div className="local-status">
            <span className="dot online" />
            <span>{publicRoom.engineLabel.includes('随机打洞')
              ? '随机打洞 · 临时不保存'
              : publicRoom.engine === 'iroh'
                ? '永久固定 · 重启自动恢复'
                : '固定房间码 · 重启自动恢复'}</span>
          </div>}
          {hostCertificateSha256 && <div className="local-fingerprint">
            <span className="local-label">证书指纹</span>
            <button type="button" className="copy-mini-btn mono" title={hostCertificateSha256}
              aria-label="复制本机 SHA-256 证书指纹" onClick={() => void copyText(hostCertificateSha256, '已复制本机证书指纹')}>
              {hostCertificateSha256.slice(0, 12).toUpperCase()} <Copy size={12} />
            </button>
          </div>}
          <div className="local-host-toggle">
            <span className="local-label">允许被控</span>
            <button type="button" role="switch" aria-checked={hostEnabled} aria-label="允许被控"
              className={hostEnabled ? 'switch on' : 'switch'} disabled={hostPending || localDeviceCode === '—'}
              onClick={() => void toggleHost()} />
          </div>
          {isAndroid && <AndroidControlStatus />}
        </div> : <div className="local-status">
          <span className="dot online" />
          <span>{meshStatus.easytierAvailable ? '就绪 · 免驱直连' : '本机已就绪'}</span>
        </div>}
      </div>
  );
}
