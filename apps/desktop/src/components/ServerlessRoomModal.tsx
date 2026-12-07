import { MobileSheetHandle } from './MobileSheetHandle';
import { useEffect, useRef, useState } from 'react';
import { CheckCircle2, Database, Globe, Loader2, Radar, Shuffle, Sparkles, X } from 'lucide-react';
import { bridge, errorText, type DiscoveryReport } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';

type Stage = 'choose' | 'probing' | 'results';

interface Props {
  open: boolean;
  onClose: () => void;
}

export function ServerlessRoomModal({ open, onClose }: Props) {
  if (!open) return null;
  return <RoomWizardDialog onClose={onClose} />;
}

function RoomWizardDialog({ onClose }: { onClose: () => void }) {
  const {
    easytierNodePool, easytierPoolUrl, startPublicRoom, saveEasyTierPool, notify,
  } = useMirynStore();
  const dialog = useRef<HTMLDialogElement>(null);
  const cancelledRef = useRef(false);
  const [stage, setStage] = useState<Stage>('choose');
  const [report, setReport] = useState<DiscoveryReport | null>(null);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState('');
  const [manualPeer, setManualPeer] = useState('');
  const hasDefaultPool = easytierNodePool.length > 0;

  useEffect(() => {
    dialog.current?.showModal();
    return () => { cancelledRef.current = true; };
  }, []);

  function close() {
    if (busy) return;
    cancelledRef.current = true;
    onClose();
  }

  async function runAutoDiscover() {
    cancelledRef.current = false;
    setFailure('');
    setStage('probing');
    try {
      const result = await bridge.discoverEasyTierNodes();
      if (cancelledRef.current) return;
      setReport(result);
      setStage('results');
    } catch (error) {
      if (cancelledRef.current) return;
      setFailure(errorText(error));
      setStage('choose');
    }
  }

  async function startWithDefault() {
    if (!hasDefaultPool || busy) return;
    setBusy(true);
    setFailure('');
    try {
      const room = await startPublicRoom(undefined, 'easytier');
      notify(`已通过默认节点池开启房间 (${room.rttMs ?? 0} ms)`);
      onClose();
    } catch (error) {
      setFailure(errorText(error));
    } finally { setBusy(false); }
  }

  async function startWithIroh() {
    if (busy) return;
    setBusy(true);
    setFailure('');
    try {
      await startPublicRoom(undefined, 'iroh');
      notify('已开启 iroh P2P 固定直连');
      onClose();
    } catch (error) {
      setFailure(errorText(error));
    } finally { setBusy(false); }
  }

  async function startWithIrohEphemeral() {
    if (busy) return;
    setBusy(true);
    setFailure('');
    try {
      await startPublicRoom(undefined, 'iroh_ephemeral');
      notify('已开启 iroh P2P 随机打洞（临时不保存）');
      onClose();
    } catch (error) {
      setFailure(errorText(error));
    } finally { setBusy(false); }
  }

  async function startWithManualPeer() {
    const peer = manualPeer.trim();
    if (!peer || busy) return;
    setBusy(true);
    setFailure('');
    try {
      const room = await startPublicRoom(peer, 'easytier');
      notify(`已连接指定节点并开启房间 (${room.rttMs ?? 0} ms)`);
      onClose();
    } catch (error) {
      setFailure(errorText(error));
    } finally { setBusy(false); }
  }

  async function applyDiscovered(saveToDefault: boolean) {
    if (!report || report.nodes.length === 0 || busy) return;
    const uris = report.nodes.map((node) => node.uri);
    setBusy(true);
    setFailure('');
    try {
      if (saveToDefault) {
        await saveEasyTierPool(uris, easytierPoolUrl ?? undefined);
        const room = await startPublicRoom(undefined, 'easytier');
        notify(`已更新默认节点池（${uris.length} 个）并开启房间 (${room.rttMs ?? 0} ms)`);
      } else {
        const room = await startPublicRoom(undefined, 'easytier', uris);
        notify(`已使用本次优选节点开启房间 (${room.rttMs ?? 0} ms)`);
      }
      onClose();
    } catch (error) {
      setFailure(errorText(error));
    } finally { setBusy(false); }
  }

  return <dialog
    className="cmd-modal bridge-dialog room-wizard-dialog"
    ref={dialog}
    aria-labelledby="room-wizard-title"
    onCancel={(event) => { event.preventDefault(); close(); }}
    onClick={(event) => { if (event.target === event.currentTarget) close(); }}
  >
    <MobileSheetHandle onDismiss={close} disabled={busy} />
    <div className="bridge-form">
      <header className="cmd-head">
        <div className="bridge-heading">
          <h2 className="setting-title" id="room-wizard-title">
            {stage === 'choose' && '开启免服远程房间'}
            {stage === 'probing' && '正在自动优选节点'}
            {stage === 'results' && '本机节点优选结果'}
          </h2>
          <div className="setting-desc">
            {stage === 'choose' && '无需自建服务器，选择连接方式或基于当前网络自动筛选低延迟节点'}
            {stage === 'probing' && '自动拉取社区在线节点源并执行本机真实握手测速'}
            {stage === 'results' && (report && report.nodes.length > 0
              ? `已从 ${report.scannedCount} 个候选中筛选出 ${report.nodes.length} 个本机可用节点`
              : `已扫描 ${report?.scannedCount ?? 0} 个候选节点，当前网络暂未测通社区节点`)}
          </div>
        </div>
        <button type="button" className="close-icon-btn" aria-label="关闭" disabled={busy} onClick={close}>
          <X size={16} />
        </button>
      </header>

      <div className="bridge-body" aria-busy={stage === 'probing'}>
        {stage === 'choose' && <>
          <div className="room-pool-banner" data-empty={!hasDefaultPool}>
            <span className={hasDefaultPool ? 'dot online' : 'dot offline'} />
            <div className="room-pool-banner-text">
              <strong>{hasDefaultPool ? `默认节点池已就绪 · ${easytierNodePool.length} 个节点` : '默认节点池为空（0 个节点）'}</strong>
              <span className="setting-desc">
                {hasDefaultPool
                  ? `已保存：${easytierNodePool.slice(0, 2).join('、')}${easytierNodePool.length > 2 ? ' 等' : ''}`
                  : '默认节点池初始为空，仅在执行「自动优选」并确认更新后写入。'}
              </span>
            </div>
          </div>

          <div className="room-strategy-grid">
            <button type="button" className="room-strategy-card recommended" disabled={busy} onClick={() => void runAutoDiscover()}>
              <span className="room-strategy-icon"><Sparkles size={16} /></span>
              <span className="room-strategy-body">
                <span className="room-strategy-title">
                  <strong>自动优选节点</strong>
                  <span className="room-pill accent">推荐</span>
                </span>
                <span className="setting-desc">自动搜索社区实时节点，基于本机网络实测握手延迟后决定是否更新默认池</span>
              </span>
            </button>

            <button
              type="button"
              className="room-strategy-card"
              disabled={!hasDefaultPool || busy}
              title={hasDefaultPool ? '直接从默认节点池启动' : '默认节点池为空，请先执行自动优选'}
              onClick={() => void startWithDefault()}
            >
              <span className="room-strategy-icon"><Database size={16} /></span>
              <span className="room-strategy-body">
                <span className="room-strategy-title">
                  <strong>使用默认节点池</strong>
                  <span className="room-pill">{hasDefaultPool ? `${easytierNodePool.length} 个可用` : '尚未优选'}</span>
                </span>
                <span className="setting-desc">
                  {hasDefaultPool ? '复用固定房间码，重启自动恢复，节点掉线时切换备用节点' : '当前默认节点池为空，请先执行一次「自动优选」更新节点池'}
                </span>
              </span>
            </button>

            <button type="button" className="room-strategy-card" disabled={busy} onClick={() => void startWithIroh()}>
              <span className="room-strategy-icon"><Globe size={16} /></span>
              <span className="room-strategy-body">
                <span className="room-strategy-title">
                  <strong>iroh P2P 固定直连</strong>
                  <span className="room-pill">永久固定</span>
                </span>
                <span className="setting-desc">复用本机永久固定 P2P 短码，重启自动恢复。关闭房间后可手动重新开启</span>
              </span>
            </button>

            <button type="button" className="room-strategy-card" disabled={busy} onClick={() => void startWithIrohEphemeral()}>
              <span className="room-strategy-icon"><Shuffle size={16} /></span>
              <span className="room-strategy-body">
                <span className="room-strategy-title">
                  <strong>iroh P2P 随机打洞</strong>
                  <span className="room-pill">临时不保存</span>
                </span>
                <span className="setting-desc">每次随机生成一次性身份与完整直连票据，直接随机打洞、不做保存、关闭即销毁</span>
              </span>
            </button>
          </div>

          <details className="room-settings">
            <summary>手动指定单个 EasyTier 节点（可选）</summary>
            <div className="room-settings-row">
              <label className="credential-field">
                <input
                  aria-label="手动指定节点地址"
                  className="mono"
                  placeholder="tcp://node:11010、wss://... 或 txt://..."
                  value={manualPeer}
                  disabled={busy}
                  spellCheck={false}
                  autoComplete="off"
                  onChange={(event) => setManualPeer(event.target.value)}
                />
              </label>
              <button type="button" className="btn btn-secondary" disabled={!manualPeer.trim() || busy} onClick={() => void startWithManualPeer()}>
                {busy ? '连接中…' : '直连开启'}
              </button>
            </div>
          </details>
        </>}

        {stage === 'probing' && <div className="room-probe-loading">
          <div className="room-probe-spinner">
            <Radar size={26} />
          </div>
          <strong>正在基于当前本机网络自动搜索与实测节点…</strong>
          <p className="setting-desc">
            1. 并发拉取社区在线节点监控源 → 2. 过滤控制台与失效地址 → 3. 本机真实 EasyTier 握手测速（约 3–6 秒）
          </p>
        </div>}

        {stage === 'results' && report && <>
          {report.nodes.length > 0 ? <>
            <ul className="room-node-list" aria-live="polite">
              {report.nodes.map((node) => <li key={node.uri} className="room-node-row">
                <span className="dot online" />
                <div className="room-node-info">
                  <div className="room-node-uri mono">{node.uri}</div>
                  <div className="setting-desc room-node-meta">{node.label}</div>
                </div>
                <div className="room-node-badges">
                  <span className="room-pill">{node.protocol}</span>
                  <span className={node.relayCapable ? 'room-pill relay' : 'room-pill'}>
                    {node.relayCapable ? '可中转' : '仅打洞'}
                  </span>
                  <span className="room-node-rtt mono">{node.rttMs} ms</span>
                </div>
              </li>)}
            </ul>
            <div className="room-save-hint">
              <CheckCircle2 size={15} />
              <span>是否将这批 <strong>{report.nodes.length}</strong> 个可用节点写入默认节点池？更新后下次可直接点「使用默认」快速开启。</span>
            </div>
          </> : <div className="room-empty-result">
            <strong>当前网络环境未能连上社区公益节点</strong>
            <p className="setting-desc">
              可能受代理规则、公司/校园防火墙或节点临时波动影响。你可以重新探测，或直接改用内置 <strong>iroh P2P 零配置通道</strong> 开启房间。
            </p>
          </div>}
        </>}

        {failure && <p className="bridge-error" role="alert">{failure}</p>}
      </div>

      <footer className="bridge-footer">
        {stage === 'choose' && <>
          <button type="button" className="btn btn-secondary" disabled={busy} onClick={close}>取消</button>
          <button type="button" className="btn btn-secondary" disabled={!hasDefaultPool || busy} onClick={() => void startWithDefault()}>
            使用默认
          </button>
          <button type="button" className="btn btn-secondary" disabled={busy} onClick={() => void startWithIroh()}>
            iroh P2P
          </button>
          <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void runAutoDiscover()}>
            {busy ? <><Loader2 size={13} className="spin" /> 处理中…</> : '自动优选'}
          </button>
        </>}

        {stage === 'probing' && <button type="button" className="btn btn-secondary" onClick={close}>取消</button>}

        {stage === 'results' && report && (report.nodes.length > 0 ? <>
          <button type="button" className="btn btn-secondary" disabled={busy} onClick={close}>取消</button>
          <button type="button" className="btn btn-secondary" disabled={busy} onClick={() => void applyDiscovered(false)}>
            仅本次使用
          </button>
          <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void applyDiscovered(true)}>
            {busy ? <><Loader2 size={13} className="spin" /> 开启中…</> : '更新默认节点池并开启'}
          </button>
        </> : <>
          <button type="button" className="btn btn-secondary" disabled={busy} onClick={close}>取消</button>
          <button type="button" className="btn btn-secondary" disabled={busy} onClick={() => void runAutoDiscover()}>
            重新优选
          </button>
          <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void startWithIroh()}>
            {busy ? <><Loader2 size={13} className="spin" /> 开启中…</> : '改用 iroh P2P 开启'}
          </button>
        </>)}
      </footer>
    </div>
  </dialog>;
}
