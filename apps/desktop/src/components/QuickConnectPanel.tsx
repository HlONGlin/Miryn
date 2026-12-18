import { useRef, useState } from 'react';
import { ArrowRight, ClipboardPaste, Link2, RefreshCw, X } from 'lucide-react';
import { bridge, errorText, isNative, parseSmartTarget } from '../lib/tauriBridge';
import { copyText, useMirynStore } from '../stores/useMirynStore';
import { ServerlessRoomModal } from './ServerlessRoomModal';

export function QuickConnectPanel({ mobile = false }: { mobile?: boolean }) {
  const {
    serverConfigured, navigate, lanPeerCount, meshStatus, refresh, openBridge, sessionPending,
    publicRoom, startPublicRoom, stopPublicRoom, rotatePublicRoom, hostRunning, devices, connect, notify, easytierNodePool, lastRoomEngine,
  } = useMirynStore();
  const [input, setInput] = useState('');
  const [quickPassword, setQuickPassword] = useState('');
  const inputRef = useRef<HTMLInputElement>(null);
  const [clipboardMatch, setClipboardMatch] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [roomPending, setRoomPending] = useState(false);
  const [roomModalOpen, setRoomModalOpen] = useState(false);
  const detected = parseSmartTarget(input);
  const lanMatch = detected?.kind === 'device' && devices.some((device) =>
    device.id === detected.id && (device.source === 'lan' || device.route === '局域网自动发现'));
  const targetLabel = lanMatch && detected?.label !== '即时链接' ? '局域网直连' : detected?.label;
  const mobileLabel = targetLabel === '设备码' ? '9 位设备码' : targetLabel;

  function acceptClipboard(text: string) {
    const target = parseSmartTarget(text);
    if (!target) return false;
    setInput(target.input);
    setClipboardMatch(true);
    return true;
  }

  async function paste() {
    try {
      const text = (isNative ? await bridge.readClipboard() : await navigator.clipboard?.readText())?.trim();
      if (!text) { notify('剪贴板中没有可读取的文字'); return; }
      if (!acceptClipboard(text)) notify('剪贴板中没有可识别的连接地址');
    } catch (error) { notify(errorText(error)); }
  }

  async function rescan() {
    setRefreshing(true);
    try { await refresh(); }
    finally { setRefreshing(false); }
  }

  async function updateRoom(action: 'rotate' | 'stop') {
    setRoomPending(true);
    try {
      if (action === 'stop') {
        await stopPublicRoom();
        return;
      }
      const room = await rotatePublicRoom();
      if (room.fallbackUsed) notify('公益节点不可达，已自动切换至 iroh 免服直连');
    } catch (error) {
      notify(errorText(error));
    } finally { setRoomPending(false); }
  }

  const lanStatus = lanPeerCount ? '局域网发现 · ' + lanPeerCount + ' 台' : '局域网就绪';

  return <section className={mobile ? 'quick-connect-panel android-quick-connect' : 'quick-connect-panel'} aria-label="智能快速直连">
    <form className="quick-connect-input" onSubmit={(event) => {
      event.preventDefault();
      if (!detected || sessionPending) return;
      const local = detected.kind === 'device' && devices.find((device) => device.id === detected.id && device.source === 'local');
      if (local) connect(local, local.hasDesktop ? 'desktop' : 'ssh');
      else {
        const inlinePassword = quickPassword.trim();
        setQuickPassword('');
        openBridge({
          input: detected.input,
          initialPassword: inlinePassword || undefined,
          useSavedKey: !inlinePassword,
          autoConnect: true,
        });
      }
    }}>
      {mobile ? <>
        <div className="android-quick-heading">
          <h2>快速直连</h2>
          <span className="android-target-badge" data-recognized={!!mobileLabel} aria-live="polite">{mobileLabel}</span>
        </div>
        <div className="android-quick-slot">
          <Link2 size={19} aria-hidden="true" />
          <input ref={inputRef} aria-label="智能快速直连地址" value={input} className={input ? 'mono' : undefined}
            onChange={(event) => { setInput(event.target.value); setClipboardMatch(false); }}
            onPaste={(event) => { if (acceptClipboard(event.clipboardData.getData('text'))) event.preventDefault(); }}
            placeholder="IP、设备码、房间码、链接" enterKeyHint="go" autoCapitalize="none" spellCheck={false} autoComplete="off" />
          {input ? <button type="button" className="android-quick-action" aria-label="清空连接地址" onClick={() => {
            setInput(''); setClipboardMatch(false); inputRef.current?.focus();
          }}><X size={18} /></button> : <button type="button" className="android-quick-action" onClick={() => void paste()}>
            <span><ClipboardPaste size={15} /> 粘贴</span>
          </button>}
        </div>
        {clipboardMatch && mobileLabel && <p className="android-clipboard-hint" role="status">
          <ClipboardPaste size={15} /> 已从剪贴板识别{mobileLabel}
        </p>}
        <div className="android-quick-slot">
          <input type="password" aria-label="远端连接密码（选填）" value={quickPassword}
            onChange={(event) => setQuickPassword(event.target.value)}
            placeholder="连接密码（留空则使用已保存密钥或弹窗验证）" autoComplete="off" />
        </div>
        <button type="submit" className="btn btn-primary android-quick-submit" disabled={!detected || sessionPending}>
          {sessionPending ? <><span className="spinner" /> 正在智能连接…</> : <>一键连接 <ArrowRight size={17} /></>}
        </button>
      </> : <>
        <label className="credential-field quick-code-field">
          <input aria-label="智能快速直连地址" value={input} onChange={(event) => setInput(event.target.value)}
            placeholder="输入 9 位设备码、IP、房间码或链接" spellCheck={false} autoComplete="off" />
        </label>
        <label className="credential-field quick-pass-field">
          <input type="password" aria-label="远端连接密码（选填）" value={quickPassword}
            onChange={(event) => setQuickPassword(event.target.value)}
            placeholder="访问密码（留空自动用已保存密钥）" autoComplete="off" />
        </label>
        {detected && <span className="bridge-badge" aria-live="polite">{targetLabel}</span>}
        <button type="submit" className="btn btn-primary" disabled={!detected || sessionPending}>一键连接</button>
      </>}
    </form>
    <div className="quick-connect-status">
      {mobile ? <button type="button" className="quick-capsule" aria-label={`${lanStatus}，刷新设备`}
        aria-busy={refreshing} disabled={refreshing} onClick={() => void rescan()}>
        <span className="dot online" />{lanStatus}<RefreshCw size={14} className={refreshing ? 'spin' : undefined} />
      </button> : <span className="quick-capsule">
        <span className="dot online" />
        {lanStatus}
        <button type="button" className="copy-mini-btn" title="重扫局域网与设备列表" aria-label="重扫局域网与设备列表"
          disabled={refreshing} onClick={() => void rescan()}><RefreshCw size={12} /></button>
      </span>}
      {!publicRoom && <span className="quick-capsule" title={hostRunning ? undefined : '请先开启本机被控'}>
        <button type="button" className="quick-text-button" disabled={roomPending || !hostRunning} onClick={() => setRoomModalOpen(true)}>
          {easytierNodePool.length > 0 ? `开启免服房间 · ${easytierNodePool.length} 节点` : '开启免服房间'}
        </button>
      </span>}
      {!publicRoom && lastRoomEngine && hostRunning && <span className="quick-capsule">
        <button type="button" className="quick-text-button" disabled={roomPending} onClick={() => {
          setRoomPending(true);
          const mode = lastRoomEngine;
          void startPublicRoom(undefined, mode)
            .then((room) => notify(`已开启固定房间 · ${room.engineLabel}`))
            .catch((err) => notify(errorText(err)))
            .finally(() => setRoomPending(false));
        }}>
          沿用上次（{lastRoomEngine === 'iroh' ? 'iroh P2P' : lastRoomEngine === 'auto' ? '自动选择' : 'EasyTier'}）
        </button>
      </span>}
      {meshStatus.externalPeerCount > 0 && <span className="quick-capsule">虚拟组网 · {meshStatus.externalPeerCount} 台</span>}
      {!mobile && !serverConfigured && <button type="button" className="quick-text-button quick-node-link" onClick={() => {
        useMirynStore.setState({ nodeTab: 'connection' });
        navigate('nodes');
      }}>配置自建节点 →</button>}
    </div>
    {publicRoom && <div className="quick-room-bar">
      <span className="quick-capsule" title={publicRoom.peerLabel}>
        <span className="dot online" />
        {publicRoom.engine === 'iroh' ? 'iroh P2P' : 'EasyTier · ' + (publicRoom.rttMs ?? 0) + 'ms'}
      </span>
      <span className="quick-room-code mono" title={publicRoom.shareCode}>{publicRoom.shareCode}</span>
      <div className="workbench-actions">
        <button type="button" className="quick-text-button" onClick={() => void copyText(publicRoom.shareCode, '已复制指令码')}>复制指令码</button>
        <button type="button" className="quick-text-button" onClick={() => void copyText(publicRoom.instantLink, '已复制即时链接')}>复制链接</button>
        <button type="button" className="quick-text-button" disabled={roomPending}
          title={publicRoom.engineLabel.includes('随机打洞') ? '随机生成新的一次性打洞码，不做保存' : '正常重启码不变。重置后，旧码无法连接'}
          onClick={() => void updateRoom('rotate')}>{roomPending ? '处理中…' : publicRoom.engineLabel.includes('随机打洞') ? '换一个临时码' : '重置固定码'}</button>
        <button type="button" className="quick-text-button" disabled={roomPending} onClick={() => void updateRoom('stop')}>关闭</button>
      </div>
    </div>}
    <ServerlessRoomModal open={roomModalOpen} onClose={() => setRoomModalOpen(false)} />
  </section>;
}
