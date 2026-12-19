import { Cable, Monitor, Settings } from 'lucide-react';
import { lazy, Suspense, useEffect, useLayoutEffect } from 'react';
import { AppLockOverlay } from './components/AppLockOverlay';
import { BridgeConnectModal } from './components/BridgeConnectModal';
import { IncomingApprovalModal } from './components/IncomingApprovalModal';
import { RemoteSessionLockModal } from './components/RemoteSessionLockModal';
import { CommandPalette } from './components/CommandPalette';
import { DevicesView } from './components/DevicesView';
import { DesktopWindowShell } from './components/DesktopWindowShell';
import { Header } from './components/Header';
import { MobileHeader, MobileHostView, MobileNavigation, MobileQuickView } from './components/MobileHome';
import { NetworkDrawer } from './components/NetworkDrawer';
import { NodesDeployView } from './components/NodesDeployView';
import { PipDesktopView } from './components/PipDesktopView';
import { RemoteDesktopView } from './components/RemoteDesktopView';
import { SettingsView } from './components/SettingsView';
import { Sidebar } from './components/Sidebar';
import { Toast } from './components/Toast';
import { bridge, errorText, isAndroid, isNative, parseSmartTarget } from './lib/tauriBridge';
import { useMirynStore } from './stores/useMirynStore';

const SshTerminalView = lazy(() => import('./components/SshTerminalView').then(({ SshTerminalView }) => ({ default: SshTerminalView })));

export default function App() {
  const params = new URLSearchParams(window.location.search);
  const isPip = params.get('pip') === '1';
  const pipDeviceId = params.get('deviceId') ?? '';
  const { theme, chrome } = useMirynStore();

  useLayoutEffect(() => {
    document.documentElement.dataset.theme = theme;
    document.documentElement.dataset.chrome = chrome;
    if (isAndroid) {
      document.documentElement.dataset.platform = 'android';
      document.querySelector('meta[name="theme-color"]')?.setAttribute('content', theme === 'dark' ? '#090909' : '#F8F8F8');
      if (isNative) void bridge.androidSystemBars(theme === 'dark').catch(() => {});
    }
  }, [theme, chrome]);

  if (params.get('desktopWindow') === '1' && isNative && !isAndroid) return <DesktopWindowShell />;
  if (isPip) {
    return <PipDesktopView deviceId={pipDeviceId} />;
  }
  return <MainWindow />;
}

function MainWindow() {
  const { activeView, activeSession, telemetry, lockState, retryDesktop, sessionPending, bridgePrompt,
    openBridge, desktopPoppedOut, navigate, disconnect } = useMirynStore();

  useEffect(() => {
    const { bootstrap, refresh } = useMirynStore.getState();
    void bootstrap();
    let refreshing = false;
    let lastRefresh = 0;
    const timer = isNative ? window.setInterval(() => {
      if (refreshing || document.hidden) return;
      if (!useMirynStore.getState().drawerOpen && Date.now() - lastRefresh < 15_000) return;
      lastRefresh = Date.now();
      refreshing = true;
      void refresh().finally(() => { refreshing = false; });
    }, 5_000) : undefined;
    function shortcuts(event: KeyboardEvent) {
      if (event.isComposing || useMirynStore.getState().lockState.locked) return;
      const { cmdOpen, rdOpts, activeView, keyboardLocked, bridgePrompt } = useMirynStore.getState();
      if (bridgePrompt || document.querySelector('.incoming-approval[open]')) return;
      if (activeView === 'desktop' && keyboardLocked) return;
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 'k') {
        event.preventDefault();
        useMirynStore.setState({ cmdOpen: !cmdOpen, drawerOpen: false });
      } else if (event.key === 'Escape') {
        useMirynStore.setState({ cmdOpen: false, drawerOpen: false, sidebarOpen: false, rdOpts: { ...rdOpts, file: false } });
      }
    }
    document.addEventListener('keydown', shortcuts, true);
    return () => { document.removeEventListener('keydown', shortcuts, true); window.clearInterval(timer); };
  }, []);

  useEffect(() => {
    if (!isNative) return;
    let active = true;
    let dispose: (() => void) | undefined;
    void bridge.publicRoomChanged((publicRoom) => {
      if (!active) return;
      useMirynStore.setState((state) => ({
        publicRoom,
        defaultPublicRoomPeer: publicRoom?.bootstrapPeer || state.defaultPublicRoomPeer,
      }));
    }).then((unlisten) => {
      if (active) dispose = unlisten;
      else unlisten();
    }).catch((error) => { if (active) useMirynStore.getState().notify(errorText(error)); });
    return () => { active = false; dispose?.(); };
  }, []);

  useEffect(() => {
    if (!isNative || lockState.locked) return;
    let active = true;
    let dispose: (() => void) | undefined;
    async function receive() {
      const input = await bridge.takeInstantLink();
      if (active && input && parseSmartTarget(input)) useMirynStore.getState().openBridge({ input });
    }
    function handleError(error: unknown) {
      if (active) useMirynStore.getState().notify(errorText(error));
    }
    void bridge.instantLink(() => { void receive().catch(handleError); }).then((unlisten) => {
      if (!active) { unlisten(); return; }
      dispose = unlisten;
      return receive();
    }).catch(handleError);
    return () => { active = false; dispose?.(); };
  }, [lockState.locked]);
  useEffect(() => {
    if (!isNative) return;
    let active = true;
    let dispose: (() => void) | undefined;
    const closed = !isAndroid && bridge.desktopWindowClosed(id => {
      if (active) useMirynStore.getState().desktopWindowClosed(id);
    }).catch(error => { if (active) useMirynStore.getState().notify(errorText(error)); });
    const inputErrors = bridge.desktopInputError(({ sessionId, value }) => {
      const store = useMirynStore.getState();
      if (active && !store.desktopPoppedOut && store.activeSession?.sessionId === sessionId) store.notify(value);
    }).catch(error => { if (active) useMirynStore.getState().notify(errorText(error)); });
    void bridge.desktopEnded(({ sessionId, value }) => {
      if (active) useMirynStore.getState().desktopEnded(sessionId, `桌面连接已结束 · ${value}`);
    }).then((stop) => {
      if (active) dispose = stop;
      else stop();
    }).catch((error) => { if (active) useMirynStore.getState().notify(errorText(error)); });
    return () => {
      active = false;
      dispose?.();
      void inputErrors.then(stop => stop?.());
      if (closed) void closed.then(stop => stop?.());
    };
  }, []);

  return <>
    <div className="app-shell" data-android={isAndroid} ref={(el) => { if (el) el.inert = lockState.locked; }} style={lockState.locked ? { visibility: 'hidden' } : undefined}>
      {!isAndroid && <Sidebar />}
      <main className="main-pane">
        {isAndroid ? <MobileHeader /> : <Header />}
        {isAndroid && activeView === 'quick' && <MobileQuickView />}
        {isAndroid && activeView === 'host' && <MobileHostView />}
        {desktopPoppedOut && activeSession?.type === 'desktop' && !lockState.locked &&
          <div role="status" className="desktop-popout-banner">
            <Monitor size={16} />
            <span>正在独立窗口控制 {activeSession.device.name}</span>
            <button className="btn btn-primary" onClick={() => navigate('desktop')}>切换到远控窗口</button>
            <button className="btn" disabled={sessionPending} onClick={() => void disconnect()}>断开</button>
          </div>}
        {retryDesktop && !sessionPending && !activeSession && !lockState.locked && !bridgePrompt &&
          <div role="status" className="cmd-head">
            <span>与 {retryDesktop.device?.name} 的桌面连接已断开</span>
            <button className="btn btn-primary" onClick={() => openBridge(retryDesktop)}>重新连接</button>
            <button className="btn" onClick={() => useMirynStore.setState({ retryDesktop: null })}>关闭</button>
          </div>}
        {activeView === 'devices' && <DevicesView />}
        {activeView === 'nodes' && <NodesDeployView />}
        {activeView === 'settings' && <SettingsView />}
        {!desktopPoppedOut && !lockState.locked && activeSession?.type === 'desktop' && activeView === 'desktop' && telemetry &&
          <RemoteDesktopView key={activeSession.sessionId} device={activeSession.device} telemetry={telemetry} viewOnly={!!activeSession.viewOnly} />}
        {activeSession?.type === 'ssh' && <Suspense>
          <SshTerminalView session={activeSession} visible={activeView === 'ssh'} />
        </Suspense>}
      </main>
      {isAndroid ? <MobileNavigation activeView={activeView} /> : <nav className="mobile-nav" aria-label="移动端导航">
        <button aria-current={activeView === 'devices' ? 'page' : undefined} onClick={() => useMirynStore.getState().navigate('devices')}><Monitor size={18} />设备</button>
        <button aria-current={['nodes', 'desktop', 'ssh'].includes(activeView) ? 'page' : undefined}
          onClick={() => useMirynStore.getState().navigate(activeSession?.type ?? 'nodes')}><Cable size={18} />连接</button>
        <button aria-current={activeView === 'settings' ? 'page' : undefined} onClick={() => useMirynStore.getState().navigate('settings')}><Settings size={18} />设置</button>
      </nav>}
    </div>
    {!lockState.locked && <>
      <BridgeConnectModal />
      <CommandPalette />
      <NetworkDrawer />
    </>}
    <IncomingApprovalModal />
    <RemoteSessionLockModal />
    <AppLockOverlay />
    {!lockState.locked && <Toast />}
  </>;
}
