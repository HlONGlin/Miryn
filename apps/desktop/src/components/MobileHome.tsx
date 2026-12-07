import { Activity, Cable, ChevronLeft, ChevronRight, Monitor, Moon, Network, Server, Settings, Shield, Sun } from 'lucide-react';
import { useMirynStore, type View } from '../stores/useMirynStore';
import { LocalHostCard } from './LocalHostCard';
import { MirynLogo } from './MirynLogo';
import { QuickConnectPanel } from './QuickConnectPanel';

const tabs = [
  ['devices', '设备', Monitor], ['quick', '快连', Cable],
  ['host', '被控', Shield], ['settings', '我的', Settings],
] as const;

const viewTitles: Partial<Record<View, string>> = {
  devices: '设备',
  quick: '快连',
  host: '被控',
  settings: '我的',
  nodes: '节点与部署',
};

export function MobileHeader() {
  const { activeView, theme, toggleTheme, navigate } = useMirynStore();
  const previous = activeView === 'nodes' ? 'quick' : activeView === 'desktop' || activeView === 'ssh' ? 'devices' : null;
  const title = viewTitles[activeView] ?? 'Miryn';
  return <header className="android-header">
    <div className="android-header-left">
      {previous ? <button type="button" className="android-icon-btn" aria-label="返回"
        onClick={() => navigate(previous)}><ChevronLeft size={22} /></button> : <MirynLogo size={24} />}
      <h1 className="android-header-title">{title}</h1>
    </div>
    <button type="button" className="android-icon-btn" aria-label="切换浅色或深色配色"
      aria-pressed={theme === 'dark'} onClick={toggleTheme}>
      {theme === 'dark' ? <Sun size={20} /> : <Moon size={20} />}
    </button>
  </header>;
}

export function MobileNavigation({ activeView }: { activeView: View }) {
  if (activeView === 'desktop' || activeView === 'ssh') return null;
  const selected = activeView === 'nodes' ? 'quick' : activeView;
  return <nav className="android-nav" aria-label="主导航">
    {tabs.map(([view, label, Icon]) => <button key={view} type="button"
      aria-current={selected === view ? 'page' : undefined}
      onClick={() => useMirynStore.getState().navigate(view)}>
      <span><Icon size={21} /></span>{label}
    </button>)}
  </nav>;
}

export function MobileQuickView() {
  const { navigate, openMeshWizard, activeSession } = useMirynStore();
  return <section className="view active android-page" aria-label="快连">
    <QuickConnectPanel mobile />
    {activeSession && <button type="button" className="android-entry" onClick={() => navigate(activeSession.type)}>
      {activeSession.type === 'desktop' ? '继续远程桌面' : '继续 SSH'} · {activeSession.device.name}
    </button>}
    <div className="android-card android-entry-list">
      <button type="button" className="android-entry android-subpage-entry" onClick={() => {
        useMirynStore.setState({ nodeTab: 'connection' });
        navigate('nodes');
      }}><Server size={18} />自建节点与部署 <ChevronRight size={17} /></button>
      <button type="button" className="android-entry android-subpage-entry" onClick={openMeshWizard}>
        <Network size={18} />组网配置 <ChevronRight size={17} />
      </button>
      <button type="button" className="android-entry android-subpage-entry" onClick={() => useMirynStore.setState({ drawerOpen: true })}>
        <Activity size={18} />网络状态 <ChevronRight size={17} />
      </button>
    </div>
  </section>;
}

export function MobileHostView() {
  const { publicRoom, navigate } = useMirynStore();
  return <section className="view active android-page" aria-label="被控">
    <LocalHostCard />
    <div className="android-card android-entry-list">
      <button type="button" className="android-entry" onClick={() => navigate('quick')}>
        {publicRoom ? '管理免服房间' : '配置免服房间'} <span aria-hidden>›</span>
      </button>
    </div>
  </section>;
}

