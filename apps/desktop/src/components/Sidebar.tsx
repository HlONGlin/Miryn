import { LocalHostCard } from './LocalHostCard';
import { useMirynStore, type View } from '../stores/useMirynStore';
import { MirynLogo } from './MirynLogo';

export function Sidebar() {
  const { activeView, navigate, sidebarOpen, devices, activeSession } = useMirynStore();
  const navClass = (view: View) => activeView === view ? 'nav-btn active' : 'nav-btn';
  return (
    <aside className={sidebarOpen ? "sidebar open" : "sidebar"} id="sidebar">
      <div>
        
        <div className="brand-lockup" data-tauri-drag-region>
          <MirynLogo size={28} />
          <span className="brand-wordmark">Miryn</span>
        </div>

        <nav className="nav-group" aria-label="主导航">
          <button type="button" className={navClass("devices")} data-nav="devices" onClick={() => navigate("devices")}>
            <span className="nav-btn-left">
              <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><rect x="2" y="3" width="20" height="14" rx="2"/><line x1="8" y1="21" x2="16" y2="21"/><line x1="12" y1="17" x2="12" y2="21"/></svg>
              我的设备
            </span>
            <span className="nav-count mono" id="nav-online-count">{devices.filter((device) => device.status === "online").length}</span>
          </button>

          <button type="button" className={navClass("nodes")} data-nav="nodes" onClick={() => navigate("nodes")}>
            <span className="nav-btn-left">
              <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><rect x="2" y="2" width="20" height="8" rx="2"/><rect x="2" y="14" width="20" height="8" rx="2"/><line x1="6" y1="6" x2="6.01" y2="6"/><line x1="6" y1="18" x2="6.01" y2="18"/></svg>
              节点与部署
            </span>
          </button>

          <button type="button" className={navClass("settings")} data-nav="settings" onClick={() => navigate("settings")}>
            <span className="nav-btn-left">
              <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.604.852.997 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>
              偏好设置
            </span>
          </button>
        </nav>

        <button type="button" className={activeSession ? "active-session-box visible" : "active-session-box"} id="active-session-pill" onClick={() => activeSession && navigate(activeSession.type)}>
          <span className="active-session-text" id="active-session-label">{activeSession && (activeSession.type === "desktop" ? "桌面" : "SSH") + " · " + activeSession.device.name}</span>
          <span className="dot online"></span>
        </button>
      </div>

      <LocalHostCard />
    </aside>
  );
}
