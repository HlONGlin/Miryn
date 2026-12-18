import { useEffect, useRef, useState } from 'react';
import { X } from 'lucide-react';
import { MobileSheetHandle } from './MobileSheetHandle';
import { bridge, errorText, isNative, parseSmartTarget, type BridgeMode, type BridgePreflight } from '../lib/tauriBridge';
import { useMirynStore, type BridgePrompt } from '../stores/useMirynStore';

export function BridgeConnectModal() {
  const prompt = useMirynStore((state) => state.bridgePrompt);
  return prompt && <ConnectForm prompt={prompt} />;
}

function ConnectForm({ prompt }: { prompt: BridgePrompt }) {
  const { sessionPending, connectionError, accessKey, serverUrl, startSession } = useMirynStore();
  const dialog = useRef<HTMLDialogElement>(null);
  const retry = useRef(!!prompt.route);
  const [result, setResult] = useState<BridgePreflight>();
  const [probeError, setProbeError] = useState('');
  const [tokenInput, setTokenInput] = useState('');
  const [apiToken, setApiToken] = useState<string>();
  const [peerInput, setPeerInput] = useState('');
  const [bootstrapPeer, setBootstrapPeer] = useState<string>();
  const [probeAttempt, setProbeAttempt] = useState(0);
  const target = parseSmartTarget(prompt.input);
  const isRoom = target?.kind === 'room';
  const needsToken = probeError === '目标节点要求有效的 API 令牌';
  const [mode, setMode] = useState<BridgeMode>('auto');
  const [auth, setAuth] = useState<'password' | 'approval'>(prompt.auth ?? 'password');
  const savedPassword = result?.resolvedServerUrl && result.resolvedServerUrl === serverUrl ? accessKey : '';
  const [enteredPassword, setEnteredPassword] = useState<string>();
  const [selectedType, setSelectedType] = useState<'desktop' | 'ssh'>();
  const [viewOnly, setViewOnly] = useState(!!prompt.viewOnly);
  const password = enteredPassword ?? savedPassword;
  const device = result?.targetDevice ?? prompt.device;
  const type = prompt.type ?? selectedType ?? (device?.hasSsh && !device.hasDesktop ? 'ssh' : 'desktop');
  const chooseType = !prompt.type && device?.hasDesktop && device.hasSsh;
  const option = result?.options.find((route) => route.mode === mode);
  const supported = device && (type === 'desktop' ? device.hasDesktop : device.hasSsh);
  const canConnect = result?.targetOnline && supported && option?.available &&
    (auth === 'approval' ? result.acceptsInteractiveApproval : !!password.trim() || !isNative);

  function close() {
    if (!sessionPending) useMirynStore.setState({ bridgePrompt: null, connectionError: '' });
  }

  useEffect(() => { dialog.current?.showModal(); }, []);

  useEffect(() => {
    let active = true;
    void bridge.bridgePreflight(prompt.input, apiToken, bootstrapPeer, prompt.savedDeviceId).then((preflight) => {
      if (!active) return;
      setResult(preflight);
      // Only reuse a fresh route to the same device. Never retain an entered password or API token.
      const route = preflight.options.find((item) => item.mode === prompt.route && item.available);
      const store = useMirynStore.getState();
      const saved = prompt.useSavedKey && preflight.resolvedServerUrl === store.serverUrl ? store.accessKey : '';
      const approval = prompt.auth === 'approval';
      if (retry.current && route && preflight.targetOnline && preflight.targetDevice?.hasDesktop &&
          preflight.targetDevice.id === prompt.device?.id && preflight.targetDeviceId === prompt.device.id &&
          (approval ? preflight.acceptsInteractiveApproval : !!saved)) {
        retry.current = false;
        void store.startSession({
          device: preflight.targetDevice, type: 'desktop', viewOnly: prompt.viewOnly,
          bridgeOptions: {
            bridgeMode: route.mode, targetServerUrl: preflight.resolvedServerUrl, targetAddrs: route.targetAddrs,
            directTarget: preflight.directTarget, apiToken,
            ...(approval ? { authMode: 'approval' } : { authMode: 'password', password: saved }),
          },
        });
      }
      retry.current = false;
      setMode(preflight.options.find((route) => route.mode === prompt.route && route.available)?.mode ??
        preflight.options.find((route) => route.recommended && route.available)?.mode ??
        preflight.options.find((route) => route.available)?.mode ?? 'auto');
    }).catch((error) => { if (active) { retry.current = false; setProbeError(errorText(error)); } });
    return () => { active = false; };
  }, [prompt, apiToken, bootstrapPeer, probeAttempt]);

  function applyBootstrapPeer() {
    setResult(undefined);
    setProbeError('');
    setBootstrapPeer(peerInput.trim() || undefined);
    setProbeAttempt((attempt) => attempt + 1);
  }

  return <dialog className="cmd-modal bridge-dialog bridge-connect-dialog" ref={dialog} aria-labelledby="bridge-title"
    onCancel={(event) => { event.preventDefault(); close(); }}
    onClick={(event) => { if (event.target === event.currentTarget) close(); }}>
    <MobileSheetHandle onDismiss={close} disabled={sessionPending} />
    <form className="bridge-form" onSubmit={(event) => {
      event.preventDefault();
      if (needsToken && tokenInput.trim() && tokenInput.trim() !== apiToken) {
        setProbeError('');
        setApiToken(tokenInput.trim());
        return;
      }
      if (!result || !device || !option || !canConnect || sessionPending) return;
      void startSession({
        device, type, viewOnly: type === 'desktop' && viewOnly, bridgeOptions: {
          bridgeMode: mode, targetServerUrl: result.resolvedServerUrl, targetAddrs: option.targetAddrs,
          apiToken, directTarget: result.directTarget,
          ...(auth === 'approval' ? { authMode: 'approval' } : { authMode: 'password', password: password.trim() }),
        },
      });
    }}>
      <header className="cmd-head">
        <div className="bridge-heading">
          <h2 className="setting-title" id="bridge-title">{device?.name ?? target?.label ?? prompt.input}</h2>
          <div className="setting-desc mono">{device && `${device.code} · ${device.os}`}</div>
        </div>
        {chooseType ? <div className="seg" role="group" aria-label="连接通道">
          <button type="button" className={type === 'desktop' ? 'seg-btn active' : 'seg-btn'} aria-pressed={type === 'desktop'}
            disabled={sessionPending} onClick={() => setSelectedType('desktop')}>远程桌面</button>
          <button type="button" className={type === 'ssh' ? 'seg-btn active' : 'seg-btn'} aria-pressed={type === 'ssh'}
            disabled={sessionPending} onClick={() => setSelectedType('ssh')}>SSH 终端</button>
        </div> : <span className="bridge-badge">{type === 'desktop' ? '远程桌面' : 'SSH 终端'}</span>}
        <button type="button" className="close-icon-btn" disabled={sessionPending} onClick={close} aria-label="关闭">
          <X size={16} />
        </button>
      </header>
      <div className="bridge-body">
        {isRoom && <details className="room-settings">
          <summary>自定义 EasyTier 引导节点</summary>
          <div className="room-settings-row">
            <label className="credential-field">
              <input aria-label="EasyTier 引导节点" className="mono" placeholder="tcp://your-node:11010"
                value={peerInput} onChange={(event) => setPeerInput(event.target.value)} disabled={sessionPending}
                autoComplete="off" spellCheck={false} />
            </label>
            <button type="button" className="btn btn-secondary" disabled={sessionPending} onClick={applyBootstrapPeer}>重新探测</button>
          </div>
        </details>}
        {result ? <>
          <p className="bridge-node mono">{result.resolvedServerUrl}</p>
          {result.fingerprint && <p className="bridge-fingerprint">
            <span>SHA-256 指纹</span> <strong className="mono" title={result.fingerprint}>{result.fingerprint.slice(0, 12).toUpperCase()}</strong>
            <span className="setting-desc">{target && 'fingerprintHint' in target && target.fingerprintHint ? '已核对链接中的指纹。拨号时将固定完整证书。' : '首次连接请与对方核对指纹。拨号时将固定此证书。'}</span>
          </p>}
          {!result.targetOnline && <p role="status" className="setting-desc">目标设备离线或不存在</p>}
          {result.targetOnline && !supported && <p role="status" className="setting-desc">该设备未提供此连接通道</p>}
          <fieldset className="bridge-routes" disabled={sessionPending}>
            <legend className="setting-title">选择组网与桥接方案</legend>
            {result.options.map((route) => <label key={route.mode} className="bridge-route" data-selected={mode === route.mode}
              data-available={route.available}>
              <input type="radio" name="bridge-mode" checked={mode === route.mode} disabled={!route.available}
                onChange={() => setMode(route.mode)} />
              <span className="bridge-option-text">
                <span>{route.label}{(route.mode === 'easytier_ephemeral' || route.mode === 'easytier_public_room') && <small className="mono"> --no-tun</small>}</span>
                {(route.reason || route.mode === 'auto') &&
                  <span className="setting-desc">{route.reason ?? 'LAN 直连 → 组网直连 → 公网中继'}</span>}
              </span>
              {route.recommended && <span className="bridge-badge">推荐</span>}
              {route.mode === 'easytier_ephemeral' && route.available && <span className="bridge-ready"><span className="dot online" />就绪</span>}
            </label>)}
          </fieldset>
          <fieldset className="bridge-auth" disabled={sessionPending}>
            <legend className="setting-title">身份验证方式</legend>
            <div className="seg" role="group" aria-label="身份验证方式">
              <button type="button" className={auth === 'password' ? 'seg-btn active' : 'seg-btn'} aria-pressed={auth === 'password'}
                onClick={() => setAuth('password')}>密码验证</button>
              <span className="bridge-approval-choice" title={result.acceptsInteractiveApproval ? undefined : '对方未提供桌面连接审批'}>
                <button type="button" className={auth === 'approval' ? 'seg-btn active' : 'seg-btn'}
                  aria-pressed={auth === 'approval'} disabled={!result.acceptsInteractiveApproval}
                  onClick={() => setAuth('approval')}>请求对方弹窗同意</button>
              </span>
            </div>
            {auth === 'password' && <label className="credential-field">
              <input type="password" aria-label="远端设备密码" autoComplete="off" value={password}
                placeholder={result.hasTempPassword ? '6 位临时密码或固定密码' : '设备访问密码'}
                onChange={(event) => setEnteredPassword(event.target.value)} />
            </label>}
          </fieldset>
          {type === 'desktop' && <label className="workbench-check">
            <input type="checkbox" checked={viewOnly} disabled={sessionPending} onChange={(event) => setViewOnly(event.target.checked)} />
            <span>只读观看模式（仅观看画面，禁止向远端发送鼠标与键盘输入）</span>
          </label>}
        </> : !probeError && <p className="setting-desc" role="status">正在预探测目标与桥接方案…</p>}
        {(probeError || connectionError) && <p className="bridge-error" role="alert">{probeError || connectionError}</p>}
        {needsToken && <label className="credential-field">
          <input type="password" aria-label="目标节点 API 令牌" autoComplete="off" value={tokenInput}
            placeholder="目标节点 API 令牌" onChange={(event) => setTokenInput(event.target.value)} />
        </label>}
      </div>
      <footer className="bridge-footer">
        <button type="button" className="btn btn-ghost" disabled={sessionPending} onClick={close}>取消</button>
        <button type="submit" className="btn btn-primary"
          disabled={needsToken ? !tokenInput.trim() || tokenInput.trim() === apiToken : !canConnect || sessionPending}>
          {needsToken ? '重新预探测' : sessionPending ? auth === 'approval' ? '等待对方同意…' : '正在连接…' : '连接'}
        </button>
      </footer>
    </form>
  </dialog>;
}
