import { Minus, Square, X } from 'lucide-react';
import { useEffect } from 'react';
import { bridge, errorText, type DesktopWindowSession } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';
import { MirynLogo } from './MirynLogo';
import { RemoteDesktopView } from './RemoteDesktopView';
import { Toast } from './Toast';

function report(error: unknown) {
  useMirynStore.getState().notify(errorText(error));
}

export function DesktopWindowShell() {
  const { activeSession: session, telemetry, lockState, sessionPending, disconnect } = useMirynStore();

  useEffect(() => {
    let active = true;
    let latest: DesktopWindowSession | undefined;
    let ready = false;
    const { getState, setState } = useMirynStore;

    function close() {
      if (!active) return;
      active = false;
      setState({ activeSession: null, telemetry: null, keyboardLocked: false });
      void bridge.closeDesktopWindow().catch(report);
    }

    function applySession(next: DesktopWindowSession) {
      if (!active) return;
      latest = next;
      if (!ready) return;
      const { sessionId, device, viewOnly, options, telemetry } = next;
      setState({ activeSession: { sessionId, type: 'desktop', device, viewOnly },
        activeView: 'desktop', rdOpts: options, telemetry, keyboardLocked: false });
    }

    function syncTheme(event: StorageEvent) {
      if (event.key === 'miryn-theme') setState({ theme: event.newValue === 'dark' ? 'dark' : 'light' });
    }
    window.addEventListener('storage', syncTheme);
    const listeners = [
      bridge.desktopWindowSessionChanged(applySession),
      bridge.lockChanged(state => {
        if (!active) return;
        getState().applyLock(state);
        if (state.locked) close();
      }),
      bridge.desktopEnded(({ sessionId, value }) => {
        if (active && latest?.sessionId === sessionId) {
          getState().notify(`桌面连接已结束 · ${value}`);
          close();
        }
      }),
      bridge.desktopInputError(({ sessionId, value }) => {
        if (active && latest?.sessionId === sessionId) getState().notify(value);
      }),
    ];

    // Subscribe before reading the snapshot so a device switch cannot be lost.
    void Promise.all(listeners).then(async () => {
      if (!active) return;
      const [snapshot, lockState, boot] = await Promise.all([
        bridge.getDesktopWindowSession(), bridge.getLockState(), bridge.bootstrap(),
      ]);
      if (!active) return;
      getState().applyLock(lockState);
      const current = latest ?? snapshot;
      if (lockState.locked || !current) return close();
      setState({ prefs: boot.prefs, chrome: boot.platform === 'windows' ? 'windows' : 'linux' });
      ready = true;
      applySession(current);
    }).catch(error => {
      if (active) { report(error); close(); }
    });

    return () => {
      active = false;
      window.removeEventListener('storage', syncTheme);
      for (const listener of listeners) void listener.then(stop => stop(), () => {});
    };
  }, []);

  return <div className="desktop-win-shell">
    {!lockState.locked && session && telemetry && <>
      <header className="desktop-win-titlebar" data-tauri-drag-region>
        <div className="desktop-win-meta" data-tauri-drag-region>
          <MirynLogo size={19} />
          <strong>{session.device.name}</strong>
          {telemetry.route && <span>{telemetry.route}</span>}
          {session.viewOnly && <span>只读</span>}
        </div>
        <div className="desktop-win-controls">
          <button className="desktop-win-btn" onClick={() => void bridge.focusMainWindow().catch(report)}>主界面</button>
          <button className="desktop-win-btn" aria-label="最小化" onClick={() => void bridge.window('minimize').catch(report)}><Minus size={15} /></button>
          <button className="desktop-win-btn" aria-label="最大化或还原" onClick={() => void bridge.window('toggle_maximize').catch(report)}><Square size={13} /></button>
          <button className="desktop-win-btn close" aria-label="关闭并断开" title="关闭并断开" disabled={sessionPending}
            onClick={() => void disconnect()}><X size={16} /></button>
        </div>
      </header>
      <RemoteDesktopView key={session.sessionId} device={session.device} telemetry={telemetry} viewOnly={!!session.viewOnly} />
    </>}
    {!lockState.locked && <Toast />}
  </div>;
}
