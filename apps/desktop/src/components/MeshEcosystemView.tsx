import { useCallback, useEffect, useState } from 'react';
import { Check } from 'lucide-react';
import { bridge, errorText, isAndroid, isNative, type MeshEcosystemDiag, type MeshKind } from '../lib/tauriBridge';
import { copyText, useMirynStore } from '../stores/useMirynStore';
import { MobileSheet } from './MobileSheet';

const ecosystem = {
  tailscale: { label: 'Tailscale', detail: '推荐', download: 'https://tailscale.com/download', join: '在两台设备上登录同一个 Tailscale 账号，等待分配 Tailnet IP。' },
  zerotier: { label: 'ZeroTier', detail: '', download: 'https://www.zerotier.com/download/', join: '加入网络后，在 ZeroTier 控制台为两台设备勾选 Auth，再重新检测。' },
  netbird: { label: 'NetBird', detail: '', download: 'https://netbird.io/download', join: '运行登录指令，在浏览器完成登录，然后让另一台设备加入同一网络。' },
  wireguard: { label: 'WireGuard', detail: '纯用户态免驱', download: '', join: '' },
} satisfies Record<MeshKind, { label: string; detail: string; download: string; join: string }>;
const kinds = Object.keys(ecosystem) as MeshKind[];
const wireguardExample = '[Interface]\nPrivateKey = <本机私钥>\nAddress = 10.42.0.2/24\n\n[Peer]\nPublicKey = <对端公钥>\nAllowedIPs = 10.42.0.1/32\nEndpoint = peer.example.com:51820\nPersistentKeepalive = 25';

function MeshOnboardingWizard({ kind, diag, refresh, pending }: {
  kind: MeshKind; diag?: MeshEcosystemDiag; refresh: () => void; pending: boolean;
}) {
  const { eco, toggleMesh, importWireGuard, navigate, notify } = useMirynStore();
  const [networkId, setNetworkId] = useState('');
  const [text, setText] = useState('');
  const [count, setCount] = useState<number>();
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState('');
  const wg = kind === 'wireguard';
  const imported = wg && (diag?.installed || count !== undefined);
  const ready = wg ? imported : diag?.connected;
  const step = ready ? 3 : wg ? text ? 2 : 1 : diag?.running ? 2 : 1;

  async function inspect(usePicker: boolean) {
    setBusy(true);
    setFailure('');
    try {
      const config = usePicker ? await bridge.pickWireGuardConf() : text;
      if (config === null) return;
      setText(config);
      setCount(await bridge.validateWireGuard(config));
    } catch (error) { setFailure(errorText(error)); setCount(undefined); }
    finally { setBusy(false); }
  }

  async function complete() {
    setBusy(true);
    setFailure('');
    try {
      if (wg && text) {
        const added = await importWireGuard(text);
        notify('已导入 WireGuard 配置 · ' + added + ' 台对端');
      } else if (!eco[kind]) await toggleMesh(kind);
      if (useMirynStore.getState().eco[kind]) navigate('devices');
    } catch (error) { setFailure(errorText(error)); }
    finally { setBusy(false); }
  }

  const network = networkId.trim();
  return <div className="panel-card workbench-form mesh-wizard" aria-label={ecosystem[kind].label + ' 添加向导'}>
    <ol className="wizard-steps">
      {(wg ? ['导入配置', '校验对端', '启用联动'] : ['检测安装', '登录或加入网络', '启用联动']).map((label, index) =>
        <li key={label} aria-current={step === index + 1 ? 'step' : undefined} data-complete={step > index + 1}>
          {step > index + 1 ? <Check size={14} /> : <span className="mono">{index + 1}</span>}{label}
        </li>
      )}
    </ol>
    {wg ? <>
      <div className="workbench-actions">
        <button type="button" className="btn btn-secondary" disabled={!isNative || busy} onClick={() => void inspect(true)}>从文件导入 .conf</button>
        <button type="button" className="btn btn-secondary" disabled={!isNative || busy || !text.trim()} onClick={() => void inspect(false)}>校验配置</button>
        {imported && <span className="setting-desc" role="status">已校验 · {count ?? diag?.peerCount} 台对端</span>}
      </div>
      <label className="workbench-field">粘贴 WireGuard 配置
        <textarea rows={4} className="mono" spellCheck={false} autoComplete="off" value={text}
          onChange={(event) => { setText(event.target.value); setCount(undefined); setFailure(''); }} />
      </label>
      <details>
        <summary className="setting-desc">标准配置模板</summary>
        <pre className="wireguard-example mono">{wireguardExample}</pre>
      </details>
    </> : <>
      <p className="setting-desc">{diag?.hint ?? '重新检测以读取本机客户端状态。'}</p>
      {!diag?.installed && <div className="workbench-actions">
        <button type="button" className="btn btn-secondary" onClick={() => void copyText(ecosystem[kind].download, '已复制官方下载网址')}>复制官方下载网址</button>
      </div>}
      <p className="setting-desc">{ecosystem[kind].join}</p>
      {kind === 'zerotier' && !diag?.connected && <label className="workbench-field">16 位 Network ID
        <input className="mono" maxLength={16} value={networkId} onChange={(event) => setNetworkId(event.target.value)} />
      </label>}
      <div className="workbench-actions">
        {kind === 'zerotier' && /^[a-f\d]{16}$/i.test(network) &&
          <button type="button" className="btn btn-secondary" onClick={() => void copyText('zerotier-cli join ' + network, '已复制加入网络指令')}>复制加入指令</button>}
        {kind === 'netbird' && !diag?.connected &&
          <button type="button" className="btn btn-secondary" onClick={() => void copyText('netbird up', '已复制 NetBird 登录指令')}>复制登录指令</button>}
        <button type="button" className="btn btn-secondary" disabled={!isNative || pending} onClick={refresh}>
          {pending ? '检测中…' : '重新检测'}
        </button>
      </div>
    </>}
    <div className="workbench-actions">
      <button type="button" className="btn btn-primary" onClick={() => void complete()}
        disabled={!isNative || busy || !ready || (wg && !!text && count === undefined)}>
        {eco[kind] && !text ? '前往我的设备' : '开启联动并查看设备'}
      </button>
    </div>
    {failure && <p className="bridge-error wrap-text" role="alert">{failure}</p>}
  </div>;
}

export function MeshEcosystemView() {
  const { eco, toggleMesh, refresh: refreshDevices, notify } = useMirynStore();
  const [diagnostics, setDiagnostics] = useState<Partial<Record<MeshKind, MeshEcosystemDiag>>>({});
  const [selected, setSelected] = useState<MeshKind>();
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState('');

  const refresh = useCallback(async () => {
    if (!isNative) return;
    setPending(true);
    setFailure('');
    try {
      await refreshDevices();
      const rows = await bridge.probeMeshEcosystem();
      setDiagnostics(Object.fromEntries(rows.map((row) => [row.kind, row])));
    } catch (error) { setFailure(errorText(error)); }
    finally { setPending(false); }
  }, [refreshDevices]);
  useEffect(() => { void refresh(); }, [refresh]);
  useEffect(() => {
    if (!isAndroid) return;
    function resume() {
      if (!document.hidden) void refresh();
    }
    document.addEventListener('visibilitychange', resume);
    return () => document.removeEventListener('visibilitychange', resume);
  }, [refresh]);

  return <>
    <div className="workbench-heading">
      <p className="setting-desc">两台设备加入同一虚拟网络后，可在「我的设备」发起直连。</p>
      <button type="button" className="btn btn-secondary" disabled={!isNative || pending} onClick={() => void refresh()}>
        {pending ? '检测中…' : '一键重新检测'}
      </button>
    </div>
    {failure && <p className="bridge-error wrap-text" role="alert">{failure}</p>}
    <div className="ecosystem-grid">
      {kinds.map((kind) => {
        const diag = diagnostics[kind];
        const info = ecosystem[kind];
        const status = diag?.connected ? 'connected' : diag?.installed ? 'installed' : 'idle';
        return <article key={kind} className="panel-card workbench-form mesh-ecosystem-card">
          <div className="workbench-heading">
            <h3 className="setting-title">{info.label}{info.detail && <span className="setting-desc"> · {info.detail}</span>}</h3>
            <button type="button" role="switch" className={eco[kind] ? "switch on" : "switch"} aria-label={info.label + ' 联动'} aria-checked={eco[kind]}
              disabled={!isNative || pending || (!eco[kind] && !diag?.connected && !(kind === 'wireguard' && diag?.installed))}
              onClick={() => void toggleMesh(kind).then(async () => {
                try {
                  const rows = await bridge.probeMeshEcosystem(kind);
                  setDiagnostics((current) => ({ ...current, [kind]: rows[0] }));
                } catch (error) { setFailure(errorText(error)); }
              })} />
          </div>
          <div className="eco-status" role="status">
            <span className="mesh-health-badge" data-status={status}>{diag ?
              diag.connected ? '已连接' : diag.installed ? '已安装未连' : '未安装' : '等待检测'}</span>
            {diag?.connected && <span className="setting-desc">{diag.mirynPeerCount} 台 Miryn 设备</span>}
          </div>
          {diag?.connected && <div className="mesh-direct-address">
            <div><span className="setting-desc">本机虚拟直连地址</span>
              <code className="mono">{diag.directAddress ?? diag.selfIp}</code></div>
            {diag.directAddress && <button type="button" className="btn btn-secondary"
              onClick={() => void copyText(diag.directAddress!, '已复制本机虚拟直连地址')}>复制</button>}
          </div>}
          {diag && !diag.connected && <p className="setting-desc wrap-text">{diag.statusText}</p>}
          <div className="workbench-actions">
            {isAndroid && diag?.installed && (kind === 'tailscale' || kind === 'zerotier') &&
              <button type="button" className="btn btn-primary"
                onClick={() => void bridge.androidLaunchMeshApp(kind).catch((error) => notify(errorText(error)))}>
                打开 {info.label}
              </button>}
            <button type="button" className="btn btn-secondary" aria-expanded={selected === kind}
              onClick={() => setSelected(selected === kind ? undefined : kind)}>
              {diag?.connected ? '查看状态 / 管理' : '开始引导添加'}
            </button>
          </div>
        </article>;
      })}
    </div>
    {selected && (isAndroid ? <MobileSheet title={`${ecosystem[selected].label} 添加向导`} onClose={() => setSelected(undefined)}>
      <MeshOnboardingWizard key={selected} kind={selected} diag={diagnostics[selected]}
        refresh={() => void refresh()} pending={pending} />
    </MobileSheet> : <MeshOnboardingWizard key={selected} kind={selected} diag={diagnostics[selected]}
      refresh={() => void refresh()} pending={pending} />)}
  </>;
}
