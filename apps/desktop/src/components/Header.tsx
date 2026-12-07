import { Lock } from 'lucide-react';
import { bridge, errorText } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';

export function Header() {
  const theme = useMirynStore((state) => state.theme);
  const toggleTheme = useMirynStore((state) => state.toggleTheme);
  const meshStatus = useMirynStore((state) => state.meshStatus);
  const lockState = useMirynStore((state) => state.lockState);
  const lockApp = useMirynStore((state) => state.lockApp);
  function windowAction(action: 'minimize' | 'toggle_maximize' | 'close') {
    void bridge.window(action).catch((error) => useMirynStore.getState().notify(errorText(error)));
  }
  return (
    <header className="main-header" data-tauri-drag-region>
        <div className="header-left" data-tauri-drag-region>
          <button type="button" className="mobile-menu-btn" id="mobile-menu-btn" onClick={() => useMirynStore.setState(({ sidebarOpen }) => ({ sidebarOpen: !sidebarOpen }))} aria-label="打开侧边栏">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2"><line x1="3" y1="6" x2="21" y2="6"/><line x1="3" y1="12" x2="21" y2="12"/><line x1="3" y1="18" x2="21" y2="18"/></svg>
          </button>

          <button type="button" className="search-trigger" id="cmd-trigger-btn" onClick={() => useMirynStore.setState({ cmdOpen: true, drawerOpen: false })}>
            <span className="search-trigger-inner">
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" style={{"flexShrink":0}}><circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/></svg>
              <span>输入 9 位设备码或搜索设备...</span>
            </span>
            <span className="kbd mono">Ctrl+K</span>
          </button>
        </div>

        <div className="header-right" data-tauri-drag-region>
          
          <button type="button" className="net-pill" id="net-pill-btn" onClick={() => useMirynStore.setState({ drawerOpen: true, cmdOpen: false })}>
            <span className={meshStatus.easytierAvailable ? "dot online" : "dot offline"}></span>
            <span className="mono">{meshStatus.easytierAvailable ? `免驱组网 · ${meshStatus.rttMs == null ? "—" : meshStatus.rttMs + "ms"}` : "免驱组网 · 待连接"}</span>
          </button>

          {lockState.hasPin && <button type="button" className="theme-toggle" title="立即锁定 Miryn" aria-label="立即锁定 Miryn"
            onClick={() => void lockApp().catch((error) => useMirynStore.getState().notify(errorText(error)))}>
            <Lock size={14} />
          </button>}

          <button type="button" className="theme-toggle" id="single-theme-toggle" aria-pressed={theme === "dark"} onClick={toggleTheme} title="切换白天 / 黑夜配色" aria-label="切换白天或黑夜配色">
            <svg id="icon-moon" style={{ display: theme === "light" ? "block" : "none" }} width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/></svg>
            <svg id="icon-sun" style={{ display: theme === "dark" ? "block" : "none" }} width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><circle cx="12" cy="12" r="5"/><line x1="12" y1="1" x2="12" y2="3"/><line x1="12" y1="21" x2="12" y2="23"/><line x1="4.22" y1="4.22" x2="5.64" y2="5.64"/><line x1="18.36" y1="18.36" x2="19.78" y2="19.78"/><line x1="1" y1="12" x2="3" y2="12"/><line x1="21" y1="12" x2="23" y2="12"/><line x1="4.22" y1="19.78" x2="5.64" y2="18.36"/><line x1="18.36" y1="5.64" x2="19.78" y2="4.22"/></svg>
          </button>

          <span className="header-sep"></span>

          <div className="win-chrome" aria-label="窗口控制">
            <button type="button" className="win-ctrl-btn" title="最小化" aria-label="最小化" onClick={() => windowAction("minimize")}>
              <svg width="11" height="11" viewBox="0 0 12 12"><line x1="2" y1="6" x2="10" y2="6" stroke="currentColor" strokeWidth="1.2"/></svg>
            </button>
            <button type="button" className="win-ctrl-btn" title="最大化" aria-label="最大化" onClick={() => windowAction("toggle_maximize")}>
              <svg width="11" height="11" viewBox="0 0 12 12"><rect x="2.5" y="2.5" width="7" height="7" fill="none" stroke="currentColor" strokeWidth="1.2"/></svg>
            </button>
            <button type="button" className="win-ctrl-btn close" title="关闭" aria-label="关闭" onClick={() => windowAction("close")}>
              <svg width="11" height="11" viewBox="0 0 12 12"><path d="M2.5 2.5L9.5 9.5M9.5 2.5L2.5 9.5" stroke="currentColor" strokeWidth="1.25"/></svg>
            </button>
          </div>

          <div className="gnome-chrome" aria-label="窗口控制">
            <button type="button" className="gnome-ctrl-btn" title="最小化" aria-label="最小化" onClick={() => windowAction("minimize")}>
              <svg width="10" height="10" viewBox="0 0 12 12"><line x1="2.5" y1="7" x2="9.5" y2="7" stroke="currentColor" strokeWidth="1.3"/></svg>
            </button>
            <button type="button" className="gnome-ctrl-btn" title="最大化" aria-label="最大化" onClick={() => windowAction("toggle_maximize")}>
              <svg width="10" height="10" viewBox="0 0 12 12"><rect x="2.5" y="2.5" width="7" height="7" rx="1" fill="none" stroke="currentColor" strokeWidth="1.3"/></svg>
            </button>
            <button type="button" className="gnome-ctrl-btn close" title="关闭" aria-label="关闭" onClick={() => windowAction("close")}>
              <svg width="10" height="10" viewBox="0 0 12 12"><path d="M3 3L9 9M9 3L3 9" stroke="currentColor" strokeWidth="1.35"/></svg>
            </button>
          </div>
        </div>
      </header>
  );
}
