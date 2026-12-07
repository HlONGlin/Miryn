import { useEffect, useState, type ReactNode } from 'react';
import { ChevronRight, Copy, Keyboard, Lock, Network, Plus, Shield, Timer, Trash2, type LucideIcon } from 'lucide-react';
import { defaultMacros, loadMacros, saveMacros, type MacroItem } from '../lib/macros';
import { bridge, errorText, type Socks5Status, type TunnelRuleInfo } from '../lib/tauriBridge';
import { copyText, useMirynStore } from '../stores/useMirynStore';

export function MobileSettingGroup({ title, children }: { title: string; children: ReactNode }) {
  return <section className="android-setting-group">
    <h3>{title}</h3>
    <div className="android-setting-card">{children}</div>
  </section>;
}

export function MobileSettingRow({ icon: Icon, title, description, children }: {
  icon: LucideIcon; title: string; description?: string; children?: ReactNode;
}) {
  return <div className="android-setting-row">
    <span className="android-setting-icon"><Icon size={18} aria-hidden /></span>
    <div className="android-setting-copy"><strong>{title}</strong>{description && <span>{description}</span>}</div>
    {children}
  </div>;
}

function MobileSettingDetails({ icon, title, description, children }: {
  icon: LucideIcon; title: string; description: string; children: ReactNode;
}) {
  return <details className="android-setting-details">
    <summary><MobileSettingRow icon={icon} title={title} description={description}>
      <ChevronRight className="android-setting-chevron" size={16} aria-hidden />
    </MobileSettingRow></summary>
    <div className="android-setting-details-body">{children}</div>
  </details>;
}

export function SettingsEnhancements({ mobile = false, quality, network }: {
  mobile?: boolean; quality?: ReactNode; network?: ReactNode;
}) {
  const { lockState, refreshLockState, lockApp, notify } = useMirynStore();

  // #03 Security Lock
  const [newPin, setNewPin] = useState('');
  const [currentPin, setCurrentPin] = useState('');
  const [lockBusy, setLockBusy] = useState(false);

  // #04 Port Forwarding
  const [rules, setRules] = useState<TunnelRuleInfo[]>([]);
  const [localPort, setLocalPort] = useState('18080');
  const [targetHost, setTargetHost] = useState('127.0.0.1');
  const [targetPort, setTargetPort] = useState('80');
  const [tunnelBusy, setTunnelBusy] = useState(false);

  // #05 SOCKS5 Proxy
  const [socks5, setSocks5] = useState<Socks5Status>({ running: false, port: 10808, listenAddr: '127.0.0.1:10808' });
  const [socksPort, setSocksPort] = useState('10808');
  const [socksBusy, setSocksBusy] = useState(false);

  // #09 Macros
  const [macros, setMacros] = useState<MacroItem[]>(() => loadMacros());
  const [macroLabel, setMacroLabel] = useState('');
  const [macroKeys, setMacroKeys] = useState('');
  const [macroDelay, setMacroDelay] = useState('40');

  useEffect(() => {
    let active = true;
    void bridge.listTunnelRules().then((items) => { if (active) setRules(items); }).catch(() => {});
    void bridge.getSocks5Status().then((st) => {
      if (active) {
        setSocks5(st);
        if (st.port) setSocksPort(String(st.port));
      }
    }).catch(() => {});
    return () => { active = false; };
  }, []);

  async function savePin(event: React.FormEvent) {
    event.preventDefault();
    if (lockBusy) return;
    setLockBusy(true);
    try {
      await bridge.setLockPin(newPin.trim(), lockState.hasPin ? currentPin.trim() : undefined, lockState.autoLockMinutes);
      await refreshLockState();
      setNewPin('');
      setCurrentPin('');
      notify(lockState.hasPin ? '安全锁 PIN 已更新' : '客户端安全锁已启用');
    } catch (error) { notify(errorText(error)); }
    finally { setLockBusy(false); }
  }

  async function removePin() {
    if (!currentPin.trim() || lockBusy) return;
    setLockBusy(true);
    try {
      await bridge.clearLockPin(currentPin.trim());
      await refreshLockState();
      setCurrentPin('');
      notify('已关闭客户端安全锁');
    } catch (error) { notify(errorText(error)); }
    finally { setLockBusy(false); }
  }

  async function changeAutoLock(minutes: number) {
    try {
      const next = await bridge.setAutoLockMinutes(minutes);
      useMirynStore.setState({ lockState: next });
      notify(minutes > 0 ? `失焦 ${minutes} 分钟后自动锁定` : '已关闭自动锁定');
    } catch (error) { notify(errorText(error)); }
  }

  async function addRule(event: React.FormEvent) {
    event.preventDefault();
    const lp = Number(localPort);
    const tp = Number(targetPort);
    if (!lp || lp > 65535 || !tp || tp > 65535 || !targetHost.trim()) {
      notify('请填写有效的本地端口、远端主机与远端端口');
      return;
    }
    setTunnelBusy(true);
    try {
      const created = await bridge.addTunnelRule(lp, targetHost.trim(), tp);
      setRules((prev) => [...prev.filter((r) => r.id !== created.id), created]);
      notify(`已添加端口映射 127.0.0.1:${lp} → ${targetHost.trim()}:${tp}`);
    } catch (error) { notify(errorText(error)); }
    finally { setTunnelBusy(false); }
  }

  async function deleteRule(id: string) {
    try {
      setRules(await bridge.removeTunnelRule(id));
      notify('已移除端口映射规则');
    } catch (error) { notify(errorText(error)); }
  }

  async function toggleSocks5() {
    if (socksBusy) return;
    setSocksBusy(true);
    try {
      if (socks5.running) {
        const next = await bridge.stopSocks5Proxy();
        setSocks5(next);
        notify('已停止内置 SOCKS5 代理');
      } else {
        const port = Number(socksPort) || 10808;
        const next = await bridge.startSocks5Proxy(port);
        setSocks5(next);
        notify(`内置 SOCKS5 代理已启动：${next.listenAddr}`);
      }
    } catch (error) { notify(errorText(error)); }
    finally { setSocksBusy(false); }
  }

  function addMacro(event: React.FormEvent) {
    event.preventDefault();
    const label = macroLabel.trim();
    const keys = macroKeys.split(',').map((k) => k.trim()).filter(Boolean);
    if (!label || keys.length === 0) return;
    const next: MacroItem[] = [
      ...macros,
      { id: crypto.randomUUID().slice(0, 8), label, keys, delayMs: Math.max(10, Number(macroDelay) || 40) },
    ];
    setMacros(next);
    saveMacros(next);
    setMacroLabel('');
    setMacroKeys('');
    notify(`已添加宏按键：${label}`);
  }

  function deleteMacro(id: string) {
    const next = macros.filter((m) => m.id !== id);
    setMacros(next);
    saveMacros(next);
  }

  const autoLock = <select aria-label="自动锁定时间" value={lockState.autoLockMinutes}
    onChange={(event) => void changeAutoLock(Number(event.target.value))}>
    <option value={0}>关闭自动锁定</option>
    <option value={1}>失焦 1 分钟</option>
    <option value={5}>失焦 5 分钟</option>
    <option value={15}>失焦 15 分钟</option>
  </select>;
  const pin = <div className="panel-card workbench-form">
      {!mobile && <div className="workbench-heading">
        <div>
          <div className="setting-title enh-title"><Shield size={15} />客户端安全锁（内置 Argon2 PIN）</div>
          <div className="setting-desc">PIN 仅以 Argon2 哈希保存于本机应用目录，不明文落盘；锁定后全屏遮罩并拦截敏感远控指令</div>
        </div>
        {lockState.hasPin && <button type="button" className="btn btn-secondary" onClick={() => void lockApp().catch((e) => notify(errorText(e)))}>
          <Lock size={13} /> 立即锁定
        </button>}
      </div>}
      <form className="enh-inline-form" onSubmit={(event) => void savePin(event)}>
        {lockState.hasPin && <label className="workbench-field">当前 PIN
          <input type="password" inputMode="numeric" autoComplete="off" value={currentPin}
            placeholder="输入当前 PIN" onChange={(event) => setCurrentPin(event.target.value)} />
        </label>}
        <label className="workbench-field">{lockState.hasPin ? '新 PIN（4~16 位）' : '设置 PIN（4~16 位）'}
          <input type="password" inputMode="numeric" autoComplete="off" value={newPin}
            placeholder="例如 246810" onChange={(event) => setNewPin(event.target.value)} />
        </label>
        {!mobile && <label className="workbench-field">失焦自动锁定{autoLock}</label>}
        <div className="workbench-actions">
          <button type="submit" className="btn btn-primary" disabled={lockBusy || newPin.trim().length < 4}>
            {lockState.hasPin ? '更新 PIN' : '启用安全锁'}
          </button>
          {lockState.hasPin && <button type="button" className="btn btn-secondary" disabled={lockBusy || !currentPin.trim()} onClick={() => void removePin()}>
            关闭安全锁
          </button>}
        </div>
      </form>
    </div>;

  const tunnel = <div className="panel-card workbench-form">
      {!mobile && <div>
        <div className="setting-title enh-title"><Network size={15} />内置端口映射与 SOCKS5 网络代理</div>
        <div className="setting-desc">基于当前已连接的 QUIC 加密隧道内置转发（无需安装外部插件），远程访问被控端内网服务或作为代理出口</div>
      </div>}

      <div className="enh-socks-bar">
        <label className="workbench-field enh-field-limited enh-socks-port">SOCKS5 本地端口
          <input className="mono" type="number" min={1024} max={65535} value={socksPort}
            disabled={socks5.running || socksBusy} onChange={(event) => setSocksPort(event.target.value)} />
        </label>
        <div className="enh-socks-status">
          <span className={socks5.running ? 'dot online' : 'dot offline'} />
          <span className="mono">{socks5.running ? `本地代理地址 ${socks5.listenAddr}` : 'SOCKS5 代理未启动'}</span>
          {socks5.running && <button type="button" className="copy-mini-btn" title="复制代理地址" onClick={() => void copyText(socks5.listenAddr, '已复制 SOCKS5 代理地址')}>
            <Copy size={12} />
          </button>}
        </div>
        <button type="button" className={socks5.running ? 'btn btn-secondary' : 'btn btn-primary'} disabled={socksBusy} onClick={() => void toggleSocks5()}>
          {socksBusy ? '处理中…' : socks5.running ? '停止代理' : '启动 SOCKS5'}
        </button>
      </div>

      <form className="enh-inline-form" onSubmit={(event) => void addRule(event)}>
        <label className="workbench-field">本地端口
          <input className="mono" type="number" min={1} max={65535} value={localPort} onChange={(event) => setLocalPort(event.target.value)} />
        </label>
        <label className="workbench-field">远端目标主机
          <input className="mono" value={targetHost} placeholder="127.0.0.1 或内网 IP" onChange={(event) => setTargetHost(event.target.value)} />
        </label>
        <label className="workbench-field">远端端口
          <input className="mono" type="number" min={1} max={65535} value={targetPort} onChange={(event) => setTargetPort(event.target.value)} />
        </label>
        <button type="submit" className="btn btn-secondary" disabled={tunnelBusy}>
          <Plus size={13} /> 添加映射
        </button>
      </form>

      {rules.length > 0 && <ul className="pool-list">
        {rules.map((rule) => <li key={rule.id}>
          <span className={rule.active ? 'dot online' : 'dot offline'} />
          <span className="mono wrap-text">127.0.0.1:{rule.localPort} → {rule.targetHost}:{rule.targetPort}</span>
          <button type="button" className="copy-mini-btn" aria-label="删除映射规则" onClick={() => void deleteRule(rule.id)}>
            <Trash2 size={13} />
          </button>
        </li>)}
      </ul>}
    </div>;

  const macroPanel = <div className="panel-card workbench-form">
      <div className="workbench-heading">
        {!mobile && <div>
          <div className="setting-title enh-title"><Keyboard size={15} />宏按键 / 云键盘管理</div>
          <div className="setting-desc">在远程桌面右侧「宏键盘」一键触发组合键序列（多步以英文逗号分隔，如 ControlLeft+AltLeft+Delete）</div>
        </div>}
        <button type="button" className="quick-text-button" onClick={() => { setMacros(defaultMacros); saveMacros(defaultMacros); notify('已恢复默认宏按键'); }}>
          恢复默认
        </button>
      </div>
      <form className="enh-inline-form" onSubmit={addMacro}>
        <label className="workbench-field">名称
          <input value={macroLabel} placeholder="例如：打开终端" onChange={(event) => setMacroLabel(event.target.value)} />
        </label>
        <label className="workbench-field">按键序列
          <input className="mono" value={macroKeys} placeholder="ControlLeft+AltLeft+KeyT" onChange={(event) => setMacroKeys(event.target.value)} />
        </label>
        <label className="workbench-field enh-field-limited enh-macro-delay">间隔 (ms)
          <input className="mono" type="number" min={10} max={2000} value={macroDelay} onChange={(event) => setMacroDelay(event.target.value)} />
        </label>
        <button type="submit" className="btn btn-secondary" disabled={!macroLabel.trim() || !macroKeys.trim()}>
          <Plus size={13} /> 添加宏
        </button>
      </form>
      <ul className="pool-list">
        {macros.map((macro) => <li key={macro.id}>
          <span className="setting-title" style={{ fontSize: 12 }}>{macro.label}</span>
          <span className="mono setting-desc wrap-text">{macro.keys.join(' → ')} ({macro.delayMs}ms)</span>
          <button type="button" className="copy-mini-btn" aria-label={`删除宏 ${macro.label}`} onClick={() => deleteMacro(macro.id)}>
            <Trash2 size={13} />
          </button>
        </li>)}
      </ul>
    </div>;

  if (!mobile) return <>{pin}{tunnel}{macroPanel}</>;

  return <>
    <MobileSettingGroup title="安全与锁屏">
      <MobileSettingDetails icon={Shield} title="PIN 锁屏"
        description={lockState.hasPin ? '已启用 · 修改 PIN 或关闭' : '未启用 · 设置 PIN'}>
        {pin}
      </MobileSettingDetails>
      <MobileSettingRow icon={Timer} title="自动锁定时间" description="应用失焦后自动锁定">
        {autoLock}
      </MobileSettingRow>
      {lockState.hasPin && <MobileSettingRow icon={Lock} title="锁定 Miryn">
        <button type="button" className="btn btn-secondary"
          onClick={() => void lockApp().catch((error) => notify(errorText(error)))}>立即锁定</button>
      </MobileSettingRow>}
    </MobileSettingGroup>
    {quality}
    <MobileSettingGroup title="高级与工具">
      <MobileSettingDetails icon={Keyboard} title="宏键盘管理" description="编辑常用组合键">
        {macroPanel}
      </MobileSettingDetails>
      <MobileSettingDetails icon={Network} title="端口转发 / SOCKS5" description="通过当前远程会话转发流量">
        {tunnel}
      </MobileSettingDetails>
      {network}
    </MobileSettingGroup>
  </>;
}
