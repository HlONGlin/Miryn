import { useEffect } from 'react';
import { isAndroid, isNative } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';
import { MobileSheet } from './MobileSheet';
import { EcoSwitch } from './SettingsView';

export function NetworkDrawer() {
  const open = useMirynStore((state) => state.drawerOpen);
  const mesh = useMirynStore((state) => state.meshStatus);
  const { serverUrl, nodeInfo, refresh } = useMirynStore();
  useEffect(() => { if (open && isNative) void refresh(); }, [open, refresh]);
  if (!open) return null;
  const close = () => useMirynStore.setState({ drawerOpen: false });
  if (isAndroid) {
    const metrics = [
      ['路径 MTU', `${mesh.mtu} B`],
      ['NAT 类型', mesh.natType || '—'],
      ['对等节点', `${mesh.peerCount} 台`],
      ['当前延迟', mesh.rttMs == null ? '—' : `${mesh.rttMs} ms`],
    ];
    return <MobileSheet title="网络与组网状态" onClose={close}>
      <dl className="android-network-metrics">
        {metrics.map(([label, value]) => <div key={label}><dt>{label}</dt><dd className="mono">{value}</dd></div>)}
      </dl>
      <section className="drawer-block">
        <h3 className="setting-title">节点连接</h3>
        <p className="mono wrap-text">{serverUrl ?? '尚未配置'}</p>
        <div className="setting-row"><span>控制面 RTT</span><strong>{nodeInfo ? `${nodeInfo.rttMs} ms` : '—'}</strong></div>
        <div className="setting-row"><span>EasyTier</span><span>{mesh.easytierAvailable ? '运行中' : mesh.easytierBinaryFound ? '待启用' : '不可用'}</span></div>
      </section>
      <section className="drawer-block">
        <h3 className="setting-title">外部组网</h3>
        <div className="setting-row"><span>Tailscale</span><EcoSwitch kind="tailscale" /></div>
        <div className="setting-row"><span>ZeroTier</span><EcoSwitch kind="zerotier" /></div>
        <div className="setting-row"><span>NetBird</span><EcoSwitch kind="netbird" /></div>
        <div className="setting-row"><span>WireGuard · {mesh.wireguardConfigured ? '已配置' : '未配置'}</span><EcoSwitch kind="wireguard" /></div>
        <button type="button" className="btn btn-secondary" onClick={() => useMirynStore.getState().openMeshWizard()}>打开组网向导</button>
      </section>
    </MobileSheet>;
  }
  return (
    <div className="overlay-backdrop open-drawer" onClick={(event) => { if (event.target === event.currentTarget) close(); }} id="drawer-overlay">
    <div className="net-drawer" role="dialog" aria-label="网络与组网状态">
      <div className="drawer-head">
        <div style={{"display":"flex","alignItems":"center","gap":"8px"}}>
          <span className="dot online"></span>
          <strong style={{"fontSize":"14px"}}>网络与组网状态</strong>
        </div>
        <button type="button" className="close-icon-btn" id="close-drawer-btn" onClick={close} aria-label="关闭抽屉">✕</button>
      </div>

      <div className="drawer-block">
        <div style={{"display":"flex","justifyContent":"space-between","alignItems":"center"}}>
          <span style={{"fontSize":"12.5px","fontWeight":600}}>EasyTier Userspace</span>
          <span className="route-badge p2p mono" style={{"fontSize":"10.5px"}}>{mesh.easytierAvailable ? "运行中 · --no-tun" : mesh.easytierBinaryFound ? "已找到 sidecar" : "未找到 sidecar"}</span>
        </div>
        <div className="kv-grid mono" style={{"marginTop":"4px"}}>
          <div>NAT 类型：<strong style={{"color":"var(--text-primary)"}}>{mesh.natType}</strong></div>
          <div>当前延迟：<strong style={{"color":"var(--emerald)"}}>{mesh.rttMs == null ? "—" : mesh.rttMs + " ms"}</strong></div>
          <div>虚拟网卡：<strong style={{"color":"var(--text-primary)"}}>零驱动占用</strong></div>
          <div>路径 MTU：<strong style={{"color":"var(--text-primary)"}}>{mesh.mtu} B</strong></div>
        </div>
      </div>

      <div className="drawer-block">
        <div className="setting-title">节点连接</div>
        <div className="mono break-all">{serverUrl ?? (isNative ? '尚未配置' : '预览')}</div>
        <div className="kv-grid mono">
          <span>控制面 RTT</span><strong>{nodeInfo ? `${nodeInfo.rttMs} ms` : '—'}</strong>
          <span>WireGuard</span><span className="route-badge">{mesh.wireguardConfigured ? '已配置' : '未配置'}</span>
        </div>
      </div>

      <div className="drawer-block">
        <div style={{"fontSize":"12.5px","fontWeight":600}}>智能链路调度策略</div>
        <div className="mono" style={{"fontSize":"11.5px","color":"var(--text-secondary)"}}>LAN 直连 → P2P (QUIC) → 国内边缘中继</div>
        <div style={{"fontSize":"11.5px","color":"var(--text-muted)"}}>未写入系统路由表，与本地代理软件零冲突。</div>
      </div>

      <div className="drawer-block">
        <div style={{"fontSize":"12.5px","fontWeight":600,"marginBottom":"2px"}}>外部组网快捷开关</div>
        <button type="button" className="quick-text-button" onClick={() => useMirynStore.getState().openMeshWizard()}>添加向导 →</button>
        <div className="setting-row" style={{"padding":"7px 0"}}>
          <span style={{"fontSize":"12px"}}>Tailscale LocalAPI</span>
          <EcoSwitch kind="tailscale" />
        </div>
        <div className="setting-row" style={{"padding":"7px 0"}}>
          <span style={{"fontSize":"12px"}}>ZeroTier 9993</span>
          <EcoSwitch kind="zerotier" />
        </div>
        <div className="setting-row" style={{ padding: "7px 0" }}>
          <span style={{ fontSize: "12px" }}>NetBird</span>
          <EcoSwitch kind="netbird" />
        </div>
        <div className="setting-row" style={{"padding":"7px 0"}}>
          <span style={{"fontSize":"12px"}}>WireGuard .conf</span>
          <EcoSwitch kind="wireguard" />
        </div>
      </div>
    </div>
  </div>
  );
}
