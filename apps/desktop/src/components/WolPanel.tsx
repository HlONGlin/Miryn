import { useEffect, useRef, useState } from 'react';
import { Power } from 'lucide-react';
import { loadDeviceAliases } from '../lib/deviceAliases';
import { bridge, errorText, isAndroid } from '../lib/tauriBridge';
import { touchFeedback } from '../lib/useMobileDesktopInput';
import { useMirynStore } from '../stores/useMirynStore';
import { MobileSheetHandle } from './MobileSheetHandle';

interface WolFieldsProps {
  mac: string;
  broadcast: string;
  disabled: boolean;
  onMac: (value: string) => void;
  onBroadcast: (value: string) => void;
}

function WolFields({ mac, broadcast, disabled, onMac, onBroadcast }: WolFieldsProps) {
  return <>
    <label className="wol-field">
      <span>MAC 地址</span>
      <span className="credential-field">
        <input className="mono" value={mac} onChange={(event) => onMac(event.target.value)}
          placeholder="AA:BB:CC:DD:EE:FF" autoCapitalize="characters" autoComplete="off"
          spellCheck={false} disabled={disabled} />
      </span>
    </label>
    <label className="wol-field">
      <span>广播地址（可选）</span>
      <span className="credential-field">
        <input className="mono" value={broadcast} onChange={(event) => onBroadcast(event.target.value)}
          placeholder="留空自动广播，如 192.168.1.255" autoComplete="off" spellCheck={false} disabled={disabled} />
      </span>
    </label>
  </>;
}

export function WolPanel() {
  const { savedDevices, waking, wake, notify } = useMirynStore();
  const [mac, setMac] = useState('');
  const [broadcast, setBroadcast] = useState('');
  const [pending, setPending] = useState(false);
  const aliases = loadDeviceAliases();
  const hosts = savedDevices.filter((device) => device.macAddress);

  async function send() {
    if (pending || !mac.trim()) return;
    setPending(true);
    try {
      const result = await bridge.sendWolManual(mac.trim(), broadcast.trim());
      if (result.sent) touchFeedback();
      notify(result.message);
    } catch (error) { notify(errorText(error)); }
    finally { setPending(false); }
  }

  return <div className="wol-panel">
    {hosts.length > 0 && <div className="wol-hosts" aria-label="常用主机">
      {hosts.map((host) => <button type="button" key={host.id} className="quick-capsule wol-host"
        disabled={!!waking[host.id]} onClick={() => void wake(host)}>
        <Power size={15} /><span>{waking[host.id] ? '发送中…' : aliases[host.id] || host.name}</span>
      </button>)}
    </div>}
    <form className="wol-form" onSubmit={(event) => { event.preventDefault(); void send(); }}>
      <WolFields mac={mac} broadcast={broadcast} onMac={setMac} onBroadcast={setBroadcast} disabled={pending} />
      <button type="submit" className="btn btn-primary" disabled={pending || !mac.trim()}>
        {pending ? '发送中…' : '发送唤醒魔术包'}
      </button>
    </form>
  </div>;
}

export interface WolSettingsTarget { id: string; name: string; mac?: string; broadcast?: string }

export function WolSettingsDialog({ target, onClose }: { target: WolSettingsTarget; onClose: () => void }) {
  const { setSavedDeviceMac, notify } = useMirynStore();
  const [mac, setMac] = useState(target.mac ?? '');
  const [broadcast, setBroadcast] = useState(target.broadcast ?? '');
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const dialog = useRef<HTMLDialogElement>(null);
  useEffect(() => { if (!dialog.current?.open) dialog.current?.showModal(); }, []);

  async function save(clear = false) {
    if (pending) return;
    setPending(true);
    setError('');
    try {
      await setSavedDeviceMac(target.id, clear ? undefined : mac.trim(), clear ? undefined : broadcast.trim());
      onClose();
      notify(clear ? '已清除唤醒设置' : '已保存唤醒设置');
    } catch (error) { setError(errorText(error)); }
    finally { setPending(false); }
  }

  return <dialog ref={dialog} className="cmd-modal bridge-dialog wol-dialog" aria-labelledby="wol-settings-title"
    onCancel={(event) => { event.preventDefault(); if (!pending) onClose(); }}
    onClick={(event) => { if (!pending && event.target === event.currentTarget) onClose(); }}>
    {isAndroid && !pending && <MobileSheetHandle onDismiss={onClose} />}
    <form className="bridge-body wol-form" onSubmit={(event) => { event.preventDefault(); if (mac.trim()) void save(); }}>
      <h2 id="wol-settings-title">编辑唤醒 MAC</h2>
      <p className="wol-device-name">{target.name}</p>
      <WolFields mac={mac} broadcast={broadcast} onMac={setMac} onBroadcast={setBroadcast} disabled={pending} />
      {error && <p role="alert" className="wol-error">{error}</p>}
      <div className="wol-dialog-actions">
        {(target.mac || target.broadcast) && <button type="button" className="btn btn-secondary" disabled={pending}
          onClick={() => void save(true)}>清空</button>}
        <button type="button" className="btn btn-secondary" disabled={pending} onClick={onClose}>取消</button>
        <button type="submit" className="btn btn-primary" disabled={pending || !mac.trim()}>保存</button>
      </div>
    </form>
  </dialog>;
}
