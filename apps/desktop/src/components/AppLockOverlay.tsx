import { useEffect, useRef, useState } from 'react';
import { Lock } from 'lucide-react';
import { bridge, errorText } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';
import { MirynLogo } from './MirynLogo';

export function AppLockOverlay() {
  const { lockState, lockApp, unlockApp, notify } = useMirynStore();
  const [pin, setPin] = useState('');
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    let active = true;
    const subscription = bridge.lockChanged((status) => {
      if (!active) return;
      const store = useMirynStore.getState();
      store.applyLock(status);
      if (!status.locked) void store.refresh();
    });
    void subscription.then(() => {
      if (active) void useMirynStore.getState().refreshLockState();
    }).catch((err) => notify(errorText(err)));
    const sync = () => void useMirynStore.getState().refreshLockState();
    window.addEventListener('focus', sync);
    return () => {
      active = false;
      window.removeEventListener('focus', sync);
      void subscription.then((stop) => stop()).catch(() => {});
    };
  }, [notify]);

  useEffect(() => {
    if (lockState.locked) {
      setPin('');
      setError('');
      window.setTimeout(() => inputRef.current?.focus(), 40);
    }
  }, [lockState.locked]);

  useEffect(() => {
    if (!lockState.hasPin || lockState.locked || lockState.autoLockMinutes <= 0) return;
    let timer: number | undefined;
    let leftAt: number | undefined;
    const ms = lockState.autoLockMinutes * 60_000;
    function schedule() {
      leftAt ??= Date.now();
      window.clearTimeout(timer);
      timer = window.setTimeout(lockIfDue, Math.max(0, leftAt + ms - Date.now()));
    }
    function lockIfDue() {
      if (leftAt === undefined || Date.now() - leftAt < ms) return;
      leftAt = undefined;
      window.clearTimeout(timer);
      const { hasPin, locked } = useMirynStore.getState().lockState;
      if (hasPin && !locked) void lockApp().catch(() => {});
    }
    function cancel() {
      if (document.hidden) return;
      lockIfDue();
      leftAt = undefined;
      window.clearTimeout(timer);
      timer = undefined;
    }
    function onVisibility() {
      if (document.hidden) schedule();
      else cancel();
    }
    window.addEventListener('blur', schedule);
    window.addEventListener('focus', cancel);
    document.addEventListener('visibilitychange', onVisibility);
    if (document.hidden || !document.hasFocus()) schedule();
    return () => {
      window.clearTimeout(timer);
      window.removeEventListener('blur', schedule);
      window.removeEventListener('focus', cancel);
      document.removeEventListener('visibilitychange', onVisibility);
    };
  }, [lockState.hasPin, lockState.locked, lockState.autoLockMinutes, lockApp]);

  if (!lockState.locked) return null;

  if (!lockState.hasPin) return <div className="app-lock-overlay" role="status">
    <div className="app-lock-card">正在等待系统桌面可用</div>
  </div>;

  async function submit(event: React.FormEvent) {
    event.preventDefault();
    if (!pin.trim() || pending) return;
    setPending(true);
    setError('');
    try {
      const ok = await unlockApp(pin.trim());
      if (!ok) {
        setError('PIN 码不正确，请重试');
        setPin('');
        inputRef.current?.focus();
      } else {
        setPin('');
        notify('Miryn 已解锁');
      }
    } catch (err) {
      setError(errorText(err));
    } finally {
      setPending(false);
    }
  }

  return <div className="app-lock-overlay" role="dialog" aria-modal="true" aria-labelledby="app-lock-title">
    <form className="app-lock-card" onSubmit={(event) => void submit(event)}>
      <div className="app-lock-logo">
        <MirynLogo size={36} />
        <span className="app-lock-badge"><Lock size={13} /></span>
      </div>
      <h2 id="app-lock-title" className="setting-title">Miryn 已安全锁定</h2>
      <p className="setting-desc">请输入安全锁 PIN 码以继续访问远程设备与隧道</p>
      <label className="credential-field">
        <input
          ref={inputRef}
          type="password"
          inputMode="numeric"
          autoComplete="off"
          aria-label="安全锁 PIN 码"
          placeholder="输入 PIN 码"
          value={pin}
          disabled={pending}
          onChange={(event) => { setPin(event.target.value); setError(''); }}
        />
      </label>
      {error && <p className="bridge-error" role="alert">{error}</p>}
      <button type="submit" className="btn btn-primary" disabled={!pin.trim() || pending}>
        {pending ? '验证中…' : '解锁'}
      </button>
    </form>
  </div>;
}
