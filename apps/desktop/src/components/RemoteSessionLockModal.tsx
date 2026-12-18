import { Lock, ShieldAlert } from 'lucide-react';
import { useEffect, useState } from 'react';
import { bridge, errorText, isNative, type RemoteSessionLockStatus } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';

const idleStatus: RemoteSessionLockStatus = {
  activeSession: false,
  locked: false,
  mode: 'unlocked',
  reason: null,
};

export function RemoteSessionLockModal() {
  const { lockState, notify } = useMirynStore();
  const [status, setStatus] = useState<RemoteSessionLockStatus>(idleStatus);
  const [pin, setPin] = useState('');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (!isNative) return;
    let active = true;
    let dispose: (() => void) | undefined;
    void bridge.getRemoteSessionLockStatus().then((next) => {
      if (active) setStatus(next);
    }).catch(() => {});
    void bridge.remoteSessionLockChanged((next) => {
      if (!active) return;
      setStatus(next);
      if (!next.locked) {
        setPin('');
        setError('');
      }
    }).then((unlisten) => {
      if (active) dispose = unlisten;
      else unlisten();
    }).catch(() => {});
    return () => {
      active = false;
      dispose?.();
    };
  }, []);

  if (!isNative || lockState.locked || !status.locked || status.mode !== 'localFallback') {
    return null;
  }

  async function handleUnlock() {
    if (busy) return;
    if (lockState.hasPin && !pin.trim()) {
      setError('请输入本机安全锁 PIN 以允许远程操作');
      return;
    }
    setBusy(true);
    setError('');
    try {
      await bridge.unlockRemoteSession(lockState.hasPin ? pin.trim() : undefined);
      setPin('');
      notify('已本地解锁，允许远端键鼠操作');
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  }

  async function handleReject() {
    if (busy) return;
    setBusy(true);
    setError('');
    try {
      await bridge.rejectRemoteSession();
      setPin('');
      notify('已拒绝本次远程操作并断开连接');
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="app-lock-overlay" role="dialog" aria-modal="true" aria-labelledby="remote-session-lock-title">
      <form
        className="app-lock-card"
        onSubmit={(event) => {
          event.preventDefault();
          void handleUnlock();
        }}
      >
        <div className="app-lock-logo" aria-hidden="true">
          <ShieldAlert size={28} />
          <span className="app-lock-badge"><Lock size={11} /></span>
        </div>
        <h2 id="remote-session-lock-title" className="setting-title" style={{ textAlign: 'center' }}>
          远程连接已建立 · 等待本地解锁
        </h2>
        <p className="setting-desc" style={{ textAlign: 'center', lineHeight: 1.55 }}>
          {status.reason ?? '系统锁屏未生效，已自动启用本地解锁保护。解锁前远端无法查看画面或发送任何键鼠操作。'}
        </p>
        {lockState.hasPin && (
          <label className="credential-field">
            <input
              type="password"
              autoFocus
              autoComplete="off"
              inputMode="numeric"
              aria-label="安全锁 PIN"
              placeholder="输入本机安全锁 PIN"
              value={pin}
              disabled={busy}
              onChange={(event) => {
                setPin(event.target.value);
                if (error) setError('');
              }}
            />
          </label>
        )}
        {error && <p className="bridge-error" role="alert" style={{ textAlign: 'center' }}>{error}</p>}
        <div style={{ display: 'flex', flexDirection: 'column', gap: '8px', marginTop: '4px' }}>
          <button type="submit" className="btn btn-primary" disabled={busy}>
            {busy ? '正在验证…' : '本地解锁并允许远程操作'}
          </button>
          <button type="button" className="btn btn-ghost" disabled={busy} onClick={() => void handleReject()}>
            拒绝并断开本次远控
          </button>
        </div>
      </form>
    </div>
  );
}
