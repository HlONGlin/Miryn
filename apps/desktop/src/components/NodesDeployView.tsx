import { useEffect, useState } from 'react';
import { bridge, errorText, isAndroid, isNative, type NodeInfo, type PoolPeerProbe } from '../lib/tauriBridge';
import { copyText, useMirynStore, type NodeTab } from '../stores/useMirynStore';
import { MeshEcosystemView } from './MeshEcosystemView';

const tabs: { id: NodeTab; label: string; mobileLabel: string }[] = [
  { id: 'connection', label: '节点连接与节点池', mobileLabel: '节点连接' },
  { id: 'deploy', label: '一键部署向导', mobileLabel: '一键部署' },
  { id: 'ecosystem', label: '外部组网生态', mobileLabel: '外部组网' },
];
type DeployTarget = 'docker' | 'linux' | 'windows';
type NodeDraft = { url: string; key: string; token: string };

function randomHex(length: number) {
  return Array.from(crypto.getRandomValues(new Uint8Array(length)), (byte) => byte.toString(16).padStart(2, '0')).join('');
}

function normalizeHost(input: string) {
  const value = input.trim();
  const ipv6 = /^\[[a-f0-9:.]+\]$/i.test(value);
  if (!ipv6 && !/^[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?$/i.test(value)) return '';
  try { return new URL('http://' + value).hostname; }
  catch { return ''; }
}

function LiveNode({ node }: { node: NodeInfo }) {
  return <div className="panel-card">
    <div className="workbench-heading">
      <strong className="setting-title">{node.info.node_name}</strong>
      <span className="route-badge p2p"><span className="dot online" />在线</span>
    </div>
    <div className="node-stat-val mono">{node.rttMs} <small>ms</small></div>
    <div className="setting-desc">在线设备 {node.info.online_devices} · 活跃中继 {node.info.active_relays}</div>
    <div className="setting-desc mono wrap-text">{node.info.quic_relay_addr}</div>
  </div>;
}

function PoolConfig() {
  const { easytierNodePool, easytierPoolUrl, notify } = useMirynStore();
  const savedPeers = easytierNodePool.join('\n');
  const savedUrl = easytierPoolUrl ?? '';
  const [peers, setPeers] = useState(savedPeers);
  const [url, setUrl] = useState(savedUrl);
  const [pending, setPending] = useState<'test' | 'save' | 'discover'>();
  const [results, setResults] = useState<PoolPeerProbe[]>();
  const [failure, setFailure] = useState('');
  useEffect(() => setPeers(savedPeers), [savedPeers]);
  useEffect(() => setUrl(savedUrl), [savedUrl]);

  async function update(action: 'test' | 'save' | 'discover') {
    const entries = peers.split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
    setPending(action);
    setFailure('');
    try {
      if (action === 'discover') {
        const report = await bridge.discoverEasyTierNodes();
        if (report.nodes.length === 0) {
          setFailure(`已扫描 ${report.scannedCount} 个候选节点，当前网络未测通社区节点`);
        } else {
          setPeers(report.nodes.map((node) => node.uri).join('\n'));
          setResults(report.nodes.map((node) => ({ peer: node.uri, available: true, rttMs: node.rttMs })));
          notify(`已基于本机网络优选出 ${report.nodes.length} 个可用节点，点击「保存节点池」生效`);
        }
      } else if (action === 'test') setResults(await bridge.testEasyTierPool(entries, url.trim() || undefined));
      else {
        await bridge.saveEasyTierPool(entries, url.trim() || undefined);
        await useMirynStore.getState().refresh();
        notify('已保存 EasyTier 节点池');
      }
    } catch (error) { setFailure(errorText(error)); }
    finally { setPending(undefined); }
  }

  return <section className="panel-card workbench-form">
    <div>
      <h3 className="setting-title">EasyTier 默认节点池</h3>
      <p className="setting-desc">默认初始为空；点击「自动优选」可基于本机网络自动搜索并实测可用节点，或每行手动填写 tcp / udp / ws / wss / txt 地址。</p>
    </div>
    <label className="workbench-field">默认节点列表
      <textarea className="mono" rows={3} value={peers} autoComplete="off" spellCheck={false}
        placeholder="默认为空 · 点击下方「自动优选」或手动填入节点地址" onChange={(event) => { setPeers(event.target.value); setResults(undefined); }} />
    </label>
    <label className="workbench-field">在线订阅 URL（可选）
      <input className="mono" inputMode="url" placeholder="https://your-node/peers.txt" value={url}
        onChange={(event) => { setUrl(event.target.value); setResults(undefined); }} />
    </label>
    <div className="workbench-actions">
      <button type="button" className="btn btn-secondary" disabled={!isNative || !!pending} onClick={() => void update('discover')}>
        {pending === 'discover' ? '自动优选中…' : '自动优选'}
      </button>
      <button type="button" className="btn btn-secondary" disabled={!isNative || !!pending} onClick={() => void update('test')}>
        {pending === 'test' ? '检测中…' : '测速检测'}
      </button>
      <button type="button" className="btn btn-primary" disabled={!isNative || !!pending} onClick={() => void update('save')}>
        {pending === 'save' ? '保存中…' : '保存节点池'}
      </button>
    </div>
    {failure && <p className="bridge-error wrap-text" role="alert">{failure}</p>}
    {results && <ul className="pool-list" aria-live="polite">
      {results.length === 0 && <li className="setting-desc">当前没有候选节点。</li>}
      {results.map((result) => <li key={result.peer}>
        <span className={result.available ? 'dot online' : 'dot offline'} />
        <span className="mono wrap-text">{result.peer}</span>
        <span className="setting-desc">{result.available ? result.rttMs + ' ms' : 'TCP 不可达'}</span>
      </li>)}
    </ul>}
  </section>;
}

function DeployWizard({ fill }: { fill: (url: string, token: string) => void }) {
  const [target, setTarget] = useState<DeployTarget>('docker');
  const [host, setHost] = useState('');
  const [coordinator, setCoordinator] = useState(false);
  const [secrets, setSecrets] = useState(() => ({ secret: randomHex(24), token: randomHex(32) }));
  const addr = normalizeHost(host);
  const url = addr ? 'http://' + addr + ':8787' : '';
  const peer = 'tcp://' + addr + ':11010';
  const { secret, token } = secrets;
  const handleCopy = () => void copyText(command, '已复制部署命令');
  const windows = target === 'windows';
  const docker = target === 'docker';
  const dockerBuild = 'docker build -f deploy/Dockerfile --build-arg INSTALL_EASYTIER=' + coordinator + ' -t miryn-node .';
  const dockerRun = 'docker run -d --name miryn-node --restart unless-stopped -p 8787:8787/tcp -p 14433:14433/udp ' +
    (coordinator ? '-p 11010:11010/tcp -p 11010:11010/udp ' : '') +
    "-v /opt/miryn:/data -e 'MIRYN_DB_URL=sqlite:///data/miryn.db?mode=rwc' " +
    "-e 'MIRYN_SECRET=" + secret + "' -e 'MIRYN_API_TOKEN=" + token + "' " +
    "-e 'MIRYN_PUBLIC_QUIC_ADDR=" + addr + ":14433' -e 'MIRYN_CONTROL_URL=" + url + "' " +
    (coordinator ? "-e MIRYN_ENABLE_EASYTIER=true -e 'MIRYN_EASYTIER_PEER=" + peer + "' " : '') + 'miryn-node';
  const linux = "sudo env 'MIRYN_SECRET=" + secret + "' 'MIRYN_API_TOKEN=" + token + "' 'MIRYN_PUBLIC_QUIC_ADDR=" + addr +
    ":14433' 'MIRYN_CONTROL_URL=" + url + "' " +
    (coordinator ? "'MIRYN_EASYTIER_PEER=" + peer + "' " : '') + 'bash deploy/install-linux.sh --mode server';
  const windowsCommand = "cargo build --release -p miryn-host; if ($LASTEXITCODE -eq 0) { powershell -File deploy/windows/install-service.ps1 -Mode Host -ServerUrl '" +
    url + "' -ApiToken '" + token + "' -AccessKey '" + secret + "' }";
  const command = !addr ? '' : docker ? dockerBuild + ' && ' + dockerRun : windows ? windowsCommand : linux;

  return <section className="panel-card workbench-form">
    <label className="workbench-field">部署目标
      <select value={target} onChange={(event) => setTarget(event.target.value as DeployTarget)}>
        <option value="docker">Docker 单容器（推荐）</option>
        <option value="linux">Linux 一键脚本</option>
        <option value="windows">Windows 自启宿主</option>
      </select>
    </label>
    <label className="workbench-field">服务器公网 IP 或域名
      <input className="mono" value={host} placeholder="例如 node.example.com" spellCheck={false} autoComplete="off"
        onChange={(event) => setHost(event.target.value)} />
    </label>
    <div className="workbench-actions">
      <button type="button" className="btn btn-secondary" onClick={() => setSecrets({ secret: randomHex(24), token: randomHex(32) })}>
        一键随机生成密钥与令牌
      </button>
      {!windows && <label className="workbench-check">
        <input type="checkbox" checked={coordinator} onChange={(event) => setCoordinator(event.target.checked)} />启用 EasyTier 协调节点
      </label>}
    </div>
    <div className="code-snippet">
      <code className="mono" tabIndex={isAndroid && command ? 0 : undefined}>{command || '输入服务器地址后生成部署命令'}</code>
      <button type="button" className="btn btn-primary" disabled={!command} onClick={handleCopy}>复制命令</button>
    </div>
    <ol className="deploy-steps">
      <li>{windows ? '准备已运行的 Miryn 节点，并在源代码目录打开管理员 PowerShell。' : '在服务器放行 8787/TCP、14433/UDP' + (coordinator ? '、11010/TCP+UDP。' : '。')}</li>
      <li>{windows ? '将生成的命令粘贴到 PowerShell 并执行。令牌须与目标节点相同。' :
        '在服务器的 Miryn 源代码目录执行命令。' + (!docker && coordinator ? '请先把 easytier-core 放入 /usr/local/bin。' : '')}</li>
      <li>将服务器地址和令牌填入「节点连接与节点池」，测试并保存连接。</li>
    </ol>
    {windows && <label className="workbench-field">现有节点 API 令牌
      <input type="password" autoComplete="off" value={token}
        onChange={(event) => setSecrets({ secret, token: event.target.value.replace(/[^a-zA-Z0-9._~-]/g, '') })} />
    </label>}
    <div className="workbench-actions">
      <button type="button" className="btn btn-secondary" disabled={!addr} onClick={() => fill(url, token)}>一键填入上方连接配置</button>
    </div>
  </section>;
}

export function NodesDeployView() {
  const { nodeInfo, serverUrl, accessKey, apiToken, setConnectionConfig, notify, nodeTab } = useMirynStore();
  const [draft, setDraft] = useState<NodeDraft>({ url: serverUrl ?? '', key: accessKey, token: apiToken });
  const [checking, setChecking] = useState(false);
  const [failure, setFailure] = useState('');
  useEffect(() => setDraft({ url: serverUrl ?? '', key: accessKey, token: apiToken }), [serverUrl, accessKey, apiToken]);

  function chooseTab(id: NodeTab) { useMirynStore.setState({ nodeTab: id }); }
  async function apply() {
    setChecking(true);
    setFailure('');
    try {
      await setConnectionConfig(draft.url, draft.key, draft.token);
      notify(draft.url.trim() ? '已保存连接配置并刷新设备' : '已保存免服配置');
    } catch (error) { setFailure(errorText(error)); }
    finally { setChecking(false); }
  }

  return <section className={isAndroid ? 'view active android-page' : 'view active'} id="view-nodes">
    {!isAndroid && <h2 className="section-title">节点与部署</h2>}
    <div className="workbench-tabs" role="tablist" aria-label="节点与部署">
      {tabs.map(({ id, label, mobileLabel }, index) => <button key={id} type="button" role="tab" id={'node-tab-' + id}
        aria-controls={'node-tabpanel-' + id} aria-selected={id === nodeTab} tabIndex={id === nodeTab ? 0 : -1}
        onClick={() => chooseTab(id)} onKeyDown={(event) => {
          if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;
          event.preventDefault();
          const next = tabs[(index + tabs.length + (event.key === 'ArrowRight' ? 1 : -1)) % tabs.length].id;
          chooseTab(next);
          document.getElementById('node-tab-' + next)?.focus();
        }}>{isAndroid ? mobileLabel : label}</button>)}
    </div>
    <div className="workbench-content" role="tabpanel" id={'node-tabpanel-' + nodeTab} aria-labelledby={'node-tab-' + nodeTab}>
      {nodeTab === 'connection' && <>
        <div className="panel-card node-summary">
          <span className="dot online" />
          <p className="setting-desc">{nodeInfo ? '已接入自建节点 · 提供设备同步与公网中继。'
            : serverUrl ? '当前未连到自建节点 · 局域网发现和免服房间可直接使用。'
            : '当前处于免服模式，局域网发现与免服房间均可直接使用。接入自建节点可使用专用中继与设备列表同步。'}</p>
        </div>
        <div className="workbench-overview">
          <form className="panel-card workbench-form" onSubmit={(event) => { event.preventDefault(); void apply(); }}>
            <label className="workbench-field">节点控制地址
              <input type="url" value={draft.url} className="mono" placeholder="http://your-server-ip:8787" autoComplete="off"
                onChange={(event) => setDraft({ ...draft, url: event.target.value })} />
            </label>
            <div className="credential-columns">
              <label className="workbench-field">本机固定密码（可选）
                <input type="password" value={draft.key} autoComplete="off" onChange={(event) => setDraft({ ...draft, key: event.target.value })} />
              </label>
              <label className="workbench-field">服务端 API 令牌
                <input type="password" value={draft.token} autoComplete="off" onChange={(event) => setDraft({ ...draft, token: event.target.value })} />
              </label>
            </div>
            <div className="workbench-actions">
              <button type="submit" className="btn btn-primary" disabled={!isNative || checking}>
                {checking ? '连接中…' : '测试并保存连接'}
              </button>
              {failure && <span className="bridge-error wrap-text" role="alert">{failure}</span>}
            </div>
          </form>
          {nodeInfo && <LiveNode node={nodeInfo} />}
        </div>
        <PoolConfig />
      </>}
      {nodeTab === 'deploy' && <DeployWizard fill={(url, token) => { setDraft({ ...draft, url, token }); chooseTab('connection'); }} />}
      {nodeTab === 'ecosystem' && <MeshEcosystemView />}
    </div>
  </section>;
}
