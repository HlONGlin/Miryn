import { useEffect, useState } from 'react';
import { ChevronRight, Cpu, Download, ExternalLink, FolderOpen, Info, Monitor, Network, Palette, RefreshCw, RotateCcw, Sun } from 'lucide-react';
import {
  bridge,
  errorText,
  isAndroid,
  isNative,
  type AppVersionInfo,
  type HostInputDiagnostics,
  type RemoteSessionLockStatus,
  type AutostartStatus,
  type Chrome,
  type FileTransferDirInfo,
  type MeshKind,
  type UpdateCheckResult,
} from '../lib/tauriBridge';
import { meshLabels, useMirynStore } from '../stores/useMirynStore';
import { MirynLogo } from './MirynLogo';
import { MobileSettingGroup, MobileSettingRow, SettingsEnhancements } from './SettingsEnhancements';
import { FileTransferDirectorySheet } from './FileTransferDirectorySheet';

export function Switch({ on, label, onClick }: { on: boolean; label: string; onClick: () => void }) {
  return <button type="button" role="switch" aria-checked={on} aria-label={label} className={on ? 'switch on' : 'switch'} onClick={onClick} />;
}

export function EcoSwitch({ kind }: { kind: MeshKind }) {
  const on = useMirynStore((state) => state.eco[kind]);
  return <Switch on={on} label={meshLabels[kind] + ' 联动'} onClick={() => void useMirynStore.getState().toggleMesh(kind)} />;
}

export function SettingsView() {
  const { chrome, theme, toggleTheme, prefs, togglePref, lockOnConnect, toggleLockOnConnect, notify, importWireGuard } = useMirynStore();
  const [conf, setConf] = useState('');
  const [importing, setImporting] = useState(false);
  const [importError, setImportError] = useState('');
  const [transferDir, setTransferDir] = useState<FileTransferDirInfo | null>(null);
  const [dirBusy, setDirBusy] = useState(false);
  const [dirSheet, setDirSheet] = useState(false);
  const [autostart, setAutostart] = useState<AutostartStatus | null>(null);
  const [autostartBusy, setAutostartBusy] = useState(false);
  const [versionInfo, setVersionInfo] = useState<AppVersionInfo | null>(null);
  const [updateResult, setUpdateResult] = useState<UpdateCheckResult | null>(null);
  const [checkingUpdate, setCheckingUpdate] = useState(false);

  useEffect(() => {
    void bridge.getFileTransferDir().then(setTransferDir).catch(() => {});
    void bridge.getAppVersionInfo().then(setVersionInfo).catch(() => {});
    if (!isAndroid) {
      void bridge.getAutostartStatus().then(setAutostart).catch(() => {});
    }
  }, []);

  async function toggleAutostart() {
    if (autostartBusy || !autostart?.supported) return;
    setAutostartBusy(true);
    try {
      const next = await bridge.setAutostartEnabled(!autostart.enabled);
      setAutostart(next);
      notify(next.enabled ? '已开启开机自启动（静默驻留托盘）' : '已关闭开机自启动');
    } catch (error) { notify(errorText(error)); }
    finally { setAutostartBusy(false); }
  }

  async function checkUpdate() {
    if (checkingUpdate) return;
    setCheckingUpdate(true);
    try {
      const result = await bridge.checkAppUpdate();
      setUpdateResult(result);
      notify(result.message);
    } catch (error) { notify(errorText(error)); }
    finally { setCheckingUpdate(false); }
  }

  async function openReleaseLink(url: string) {
    try {
      await bridge.openExternalUrl(url);
      if (isAndroid) notify('已尝试打开浏览器并复制下载链接');
    } catch (error) { notify(errorText(error)); }
  }

  async function pickTransferDir() {
    if (isAndroid) { setDirSheet(true); return; }
    setDirBusy(true);
    try {
      const updated = await bridge.pickFileTransferDir();
      if (updated) {
        setTransferDir(updated);
        notify(`文件快传目录已更新为 ${updated.dir}`);
      }
    } catch (error) { notify(errorText(error)); }
    finally { setDirBusy(false); }
  }

  async function resetTransferDir() {
    setDirBusy(true);
    try {
      const updated = await bridge.setFileTransferDir(null);
      setTransferDir(updated);
      notify(`已恢复默认快传目录 · ${updated.dir}`);
    } catch (error) { notify(errorText(error)); }
    finally { setDirBusy(false); }
  }

  async function openTransferDir() {
    try {
      await bridge.openFileTransferDir();
      if (isAndroid) notify('已复制目录路径，可粘贴到文件管理器');
    } catch (error) { notify(errorText(error)); }
  }
  async function submitWireGuard() {
    setImporting(true);
    setImportError('');
    try {
      const peers = await importWireGuard(conf);
      setConf('');
      notify(`WireGuard 已启用 · ${peers} 个对等节点`);
    } catch (error) { setImportError(errorText(error)); }
    finally { setImporting(false); }
  }
  function setChrome(chrome: Chrome) {
    useMirynStore.setState({ chrome });
    notify(`窗口样式已切换为 ${chrome === 'windows' ? 'Windows 11' : 'Linux GNOME'}`);
  }
  if (isAndroid) return <section className="view active android-page android-settings" id="view-settings">
    <MobileSettingGroup title="外观与显示">
      <MobileSettingRow icon={Sun} title="应用配色" description="深色适合 OLED 屏幕">
        <div className="seg android-theme-seg" role="group" aria-label="应用配色">
          {(['light', 'dark'] as const).map((mode) => <button key={mode} type="button"
            className={theme === mode ? 'seg-btn active' : 'seg-btn'} aria-pressed={theme === mode}
            onClick={() => { if (theme !== mode) toggleTheme(); }}>{mode === 'light' ? '浅色' : '深色'}</button>)}
        </div>
      </MobileSettingRow>
    </MobileSettingGroup>
    <MobileSettingGroup title="文件快传">
      <MobileSettingRow icon={FolderOpen} title="接收与下载目录" description={transferDir?.isDefault ? '默认目录' : undefined}>
        <button type="button" className="btn btn-secondary" onClick={() => void pickTransferDir()}>修改目录</button>
      </MobileSettingRow>
      <div className="android-setting-folder">
        <code>{transferDir?.dir ?? '正在读取…'}</code>
        <div className="workbench-actions">
          <button type="button" className="btn btn-secondary" disabled={!transferDir || dirBusy}
            onClick={() => void openTransferDir()}>复制路径</button>
          {transferDir && !transferDir.isDefault && <button type="button" className="btn btn-secondary" disabled={dirBusy}
            onClick={() => void resetTransferDir()}>恢复默认</button>}
        </div>
      </div>
    </MobileSettingGroup>
    <SettingsEnhancements mobile quality={<MobileSettingGroup title="画质与编码偏好">
      <MobileSettingRow icon={Cpu} title="优先硬件编解码" description="优先使用设备的硬件加速">
        <Switch on={prefs.hwcodec} label="优先硬件编解码" onClick={() => void togglePref('hwcodec')} />
      </MobileSettingRow>
      <MobileSettingRow icon={Palette} title="YUV 4:4:4 锐利色彩" description="在带宽充足时保留文字细节">
        <Switch on={prefs.yuv444} label="YUV 4:4:4" onClick={() => void togglePref('yuv444')} />
      </MobileSettingRow>
      <MobileSettingRow icon={Monitor} title="自适应虚拟屏" description="连接至支持的宿主时匹配屏幕尺寸">
        <Switch on={prefs.vdd} label="自适应虚拟屏" onClick={() => void togglePref('vdd')} />
      </MobileSettingRow>
    </MobileSettingGroup>} network={<MobileSettingRow icon={Network} title="外部组网" description="管理 WireGuard 等组网联动">
      <button type="button" className="btn btn-secondary" aria-label="打开组网配置"
        onClick={() => useMirynStore.getState().openMeshWizard()}><ChevronRight size={18} /></button>
    </MobileSettingRow>} />
    <MobileSettingGroup title="关于与更新">
      <MobileSettingRow
        icon={Info}
        title={versionInfo ? `Miryn v${versionInfo.version}` : 'Miryn 版本'}
        description={versionInfo ? `${versionInfo.platform} · ${versionInfo.arch}` : '正在读取版本信息…'}
      >
        <button type="button" className="btn btn-secondary" disabled={checkingUpdate} onClick={() => void checkUpdate()}>
          <RefreshCw size={14} className={checkingUpdate ? 'spin' : undefined} /> {checkingUpdate ? '检查中…' : '检查更新'}
        </button>
      </MobileSettingRow>
      {updateResult && <div className="android-setting-folder">
        <div className="setting-desc" style={{ marginBottom: '8px', color: updateResult.hasUpdate ? 'var(--accent)' : undefined }}>
          {updateResult.message}
        </div>
        {updateResult.releaseNotes && <div className="setting-desc" style={{ marginBottom: '8px', whiteSpace: 'pre-wrap' }}>
          {updateResult.releaseNotes}
        </div>}
        <div className="workbench-actions">
          <button
            type="button"
            className={updateResult.hasUpdate ? 'btn btn-primary' : 'btn btn-secondary'}
            onClick={() => void openReleaseLink(updateResult.downloadUrl || updateResult.releaseUrl)}
          >
            {updateResult.hasUpdate ? <><Download size={14} /> 前往下载</> : <><ExternalLink size={14} /> 打开发行页</>}
          </button>
        </div>
      </div>}
    </MobileSettingGroup>
    {dirSheet && <FileTransferDirectorySheet onClose={() => setDirSheet(false)} onSaved={(info) => {
      setTransferDir(info);
      notify(`文件快传目录已更新 · ${info.dir}`);
    }} />}
  </section>;

  return (
    <section className="view active" id="view-settings">
        <div>
          <h2 className="section-title">{isAndroid ? '我的' : '偏好设置'}</h2>
          {!isAndroid && <p className="section-sub">开机自启、文件快传目录、窗口外观、外部组网生态与版本更新</p>}
        </div>

        {!isAndroid && autostart?.supported && <div className="panel-card">
          <div className="setting-row" style={{"padding":0,"border":"none"}}>
            <div>
              <div className="setting-title">开机自启动</div>
              <div className="setting-desc">{autostart.detail}</div>
            </div>
            <Switch on={autostart.enabled} label="开机自启动" onClick={() => void toggleAutostart()} />
          </div>
        </div>}

        {!isAndroid && <div className="panel-card">
          <div className="setting-row" style={{"padding":0,"border":"none"}}>
            <div>
              <div className="setting-title">远程连接后自动锁屏（需本地解锁）</div>
              <div className="setting-desc">参考 ToDesk 安全机制：建立远程桌面连接后自动锁定本机屏幕，须在本机解锁后才开放画面与键鼠操作；若系统锁屏受限，则自动切换为应用内本地确认/PIN 解锁</div>
            </div>
            <Switch on={lockOnConnect} label="远程连接后自动锁屏" onClick={() => void toggleLockOnConnect()} />
          </div>
        </div>}

        <div className="panel-card">
          <div className="setting-row" style={{"padding":0,"border":"none"}}>
            <div>
              <div style={{"minWidth":0,"width":"100%"}}>
                <div className="setting-title">文件快传目录</div>
                <div className="setting-desc">本机接收远端上传的文件，以及从远端下载的文件，都会直接保存到此目录{isAndroid ? '（Miryn 应用文件夹）' : '（修改后立即生效）'}</div>
                <div className="mono" style={{"marginTop":"6px","fontSize":"12px","opacity":0.88,"wordBreak":"break-all"}} title={transferDir?.dir ?? ''}>
                  {transferDir?.dir ?? '正在读取…'}
                </div>
                <div style={{"display":"flex","gap":"6px","marginTop":"10px","flexWrap":"wrap"}}>
                  {!isAndroid && <><button type="button" className="btn btn-primary" disabled={dirBusy} onClick={() => void pickTransferDir()}>
                    选择目录
                  </button>
                  <button type="button" className="btn btn-secondary" disabled={dirBusy} onClick={() => void openTransferDir()}>
                    <FolderOpen size={13} /> 打开
                  </button></>}
                  {transferDir && !transferDir.isDefault && <button type="button" className="btn btn-ghost" disabled={dirBusy} title={`恢复默认：${transferDir.defaultDir}`} onClick={() => void resetTransferDir()}>
                    <RotateCcw size={13} /> 恢复默认
                  </button>}
                </div>
              </div>
            </div>
          </div>
        </div>

        {!isAndroid && <>
        <div className="panel-card">
          <div className="setting-row" style={{"padding":0,"border":"none"}}>
            <div>
              <div className="setting-title">窗口样式预览</div>
              <div className="setting-desc">切换右上角原生窗口控制按钮风格（Windows 11 / Linux GNOME）</div>
            </div>
            <div className="seg" role="group" aria-label="窗口控制风格">
              <button type="button" className={chrome === "windows" ? "seg-btn active" : "seg-btn"} data-set-chrome="windows" onClick={() => setChrome("windows")}>Windows 11</button>
              <button type="button" className={chrome === "linux" ? "seg-btn active" : "seg-btn"} data-set-chrome="linux" onClick={() => setChrome("linux")}>Linux GNOME</button>
            </div>
          </div>
        </div>

        <div className="panel-card">
          <div>
            <div className="setting-title">16px 系统托盘图标实景预览</div>
            <div className="setting-desc">检验切面棱柱图标在 Windows 11 任务栏与 Linux GNOME 顶栏下的极小尺寸锐度</div>
          </div>

          <div className="tray-preview-grid">
            <div className="tray-mock win">
              <span className="mono" style={{"opacity":0.75}}>Windows 11 任务栏</span>
              <div className="tray-cluster">
                <span className="tray-slot"><MirynLogo size={16} backed /></span>
                <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" style={{"opacity":0.75}}><path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><line x1="12" y1="20" x2="12.01" y2="20"/></svg>
                <span className="mono">19:03</span>
              </div>
            </div>

            <div className="tray-mock gnome">
              <span className="mono" style={{"color":"#A1A1AA"}}>Linux GNOME 顶栏</span>
              <div className="tray-cluster">
                <span className="tray-slot" style={{"background":"rgba(255,255,255,0.1)","borderColor":"rgba(255,255,255,0.16)"}}><MirynLogo size={16} backed /></span>
                <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" style={{"opacity":0.8}}><path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><line x1="12" y1="20" x2="12.01" y2="20"/></svg>
                <span className="mono">19:03</span>
              </div>
            </div>
          </div>
        </div>

        </>}
        <div className="panel-card">
          <div className="setting-title" style={{"marginBottom":"-4px"}}>外部组网生态联动开关</div>
            <button type="button" className="quick-text-button" onClick={() => useMirynStore.getState().openMeshWizard()}>添加向导 →</button>
          <div>
            <div className="setting-row">
              <div>
                <div className="setting-title">Tailscale LocalAPI</div>
                <div className="setting-desc">自动读取本机 Tailnet 在线节点并优先走虚拟 IP 直连</div>
              </div>
              <EcoSwitch kind="tailscale" />
            </div>
            <div className="setting-row">
              <div>
                <div className="setting-title">ZeroTier 9993 本地协同</div>
                <div className="setting-desc">通过本地接口发现已加入的二层虚拟局域网设备</div>
              </div>
              <EcoSwitch kind="zerotier" />
            </div>
            <div className="setting-row">
              <div>
                <div className="setting-title">NetBird</div>
                <div className="setting-desc">发现当前 NetBird 网络中的设备</div>
              </div>
              <EcoSwitch kind="netbird" />
            </div>
            <div className="setting-row">
              <div>
                <div className="setting-title">WireGuard 配置导入</div>
                <div className="setting-desc">通过内置纯用户态协议栈加载标准 .conf 隧道</div>
              </div>
              <EcoSwitch kind="wireguard" />
            </div>
            {isNative && <details className="wireguard-import">
              <summary>导入 .conf</summary>
              <form className="credential-form" onSubmit={(event) => { event.preventDefault(); void submitWireGuard(); }}>
                <textarea className="mono" aria-label="WireGuard .conf 内容" rows={6} spellCheck={false}
                  value={conf} placeholder="[Interface]" onChange={(event) => setConf(event.target.value)} />
                {importError && <span className="setting-desc" role="alert">{importError}</span>}
                <button type="submit" className="btn btn-primary self-start" disabled={importing || !conf.trim()}>
                  {importing ? '正在导入…' : '导入并启用'}
                </button>
              </form>
            </details>}
          </div>
        </div>

        <div className="panel-card">
          <div className="setting-title" style={{"marginBottom":"-4px"}}>硬件编解码与画质默认选项</div>
          <div>
            <div className="setting-row">
              <div>
                <div className="setting-title">{isAndroid ? '优先硬件编解码' : '优先硬件编解码（NVENC / VA-API / QSV）'}</div>
                <div className="setting-desc">显卡驱动异常时 100ms 内静默回落至软编，避免黑屏</div>
              </div>
              <Switch on={prefs.hwcodec} label="优先硬件编解码" onClick={() => void togglePref("hwcodec")} />
            </div>
            <div className="setting-row">
              <div>
                <div className="setting-title">默认开启 YUV 4:4:4 锐利文字</div>
                <div className="setting-desc">直连高带宽下保持代码与细小字体边缘清晰无色偏</div>
              </div>
              <Switch on={prefs.yuv444} label="YUV 4:4:4" onClick={() => void togglePref("yuv444")} />
            </div>
            <div className="setting-row">
              <div>
                <div className="setting-title">连接时自动挂载自适应虚拟屏 (VDD)</div>
                <div className="setting-desc">无显示器主机自动匹配控端分辨率，断开后自动销毁</div>
              </div>
              <Switch on={prefs.vdd} label="自适应虚拟屏" onClick={() => void togglePref("vdd")} />
            </div>
          </div>
        </div>
        {isNative && <InputDiagnostics windows={versionInfo?.platform === 'Windows'} />}
        <SettingsEnhancements />

        <div className="panel-card">
          <div className="setting-row" style={{"padding":0,"border":"none"}}>
            <div style={{"display":"flex","alignItems":"center","gap":"12px","minWidth":0}}>
              <MirynLogo size={32} backed />
              <div style={{"minWidth":0}}>
                <div className="setting-title" style={{"display":"flex","alignItems":"center","gap":"8px","flexWrap":"wrap"}}>
                  <span>Miryn</span>
                  <span className="mono" style={{"fontSize":"12px","padding":"2px 8px","borderRadius":"999px","background":"var(--surface-2)","border":"1px solid var(--border)"}}>
                    v{versionInfo?.version ?? '1.1.0'}
                  </span>
                  {versionInfo && <span className="setting-desc" style={{"fontSize":"12px"}}>
                    {versionInfo.platform} · {versionInfo.arch}
                  </span>}
                </div>
                <div className="setting-desc">
                  {updateResult ? updateResult.message : '查看当前版本号并检查 GitHub 最新发行版更新'}
                </div>
              </div>
            </div>
            <div style={{"display":"flex","gap":"8px","flexWrap":"wrap","flexShrink":0}}>
              <button type="button" className="btn btn-secondary" disabled={checkingUpdate} onClick={() => void checkUpdate()}>
                <RefreshCw size={13} className={checkingUpdate ? 'spin' : undefined} /> {checkingUpdate ? '检查中…' : '检查更新'}
              </button>
              {updateResult && (updateResult.hasUpdate || updateResult.status === 'unavailable') && (
                <button
                  type="button"
                  className={updateResult.hasUpdate ? 'btn btn-primary' : 'btn btn-ghost'}
                  onClick={() => void openReleaseLink(updateResult.downloadUrl || updateResult.releaseUrl)}
                >
                  {updateResult.hasUpdate ? <><Download size={13} /> 前往下载</> : <><ExternalLink size={13} /> 打开发行页</>}
                </button>
              )}
            </div>
          </div>
          {updateResult?.releaseNotes && (
            <div className="setting-desc" style={{"marginTop":"10px","paddingTop":"10px","borderTop":"1px solid var(--border)","whiteSpace":"pre-wrap"}}>
              {updateResult.releaseNotes}
            </div>
          )}
        </div>
      </section>
  );
}

const emptyHits = { down: 0, up: 0, click: 0 };

function InputDiagnostics({ windows }: { windows: boolean }) {
  const { hostRunning, hostEnabled, lockState, activeSession, notify } = useMirynStore();
  const [snapshot, setSnapshot] = useState<HostInputDiagnostics>();
  const [sessionLock, setSessionLock] = useState<RemoteSessionLockStatus>();
  const [hits, setHits] = useState(emptyHits);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [expanded, setExpanded] = useState(false);
  const [confirmRestart, setConfirmRestart] = useState(false);

  useEffect(() => {
    if (!expanded || lockState.locked || hostEnabled || hostRunning || activeSession) setConfirmRestart(false);
    if (!expanded || lockState.locked || busy) return;
    let active = true;
    let timer: number;
    async function refresh() {
      try {
        if (document.hidden) return;
        const [next, lock] = await Promise.all([
          bridge.hostInputDiagnostics(), bridge.getRemoteSessionLockStatus(),
        ]);
        if (active) {
          setSessionLock(lock);
          setSnapshot(next);
          setError('');
        }
      } catch (err) {
        if (active) { setError(errorText(err)); setSessionLock(undefined); setSnapshot(undefined); }
      } finally {
        if (active) timer = window.setTimeout(refresh, 1000);
      }
    }
    void refresh();
    return () => { active = false; window.clearTimeout(timer); };
  }, [expanded, lockState.locked, busy, hostRunning, hostEnabled, activeSession]);

  async function clear() {
    setBusy(true);
    try {
      setSnapshot(await bridge.resetHostInputDiagnostics());
      setHits(emptyHits);
      setError('');
    } catch (err) { notify(errorText(err)); }
    finally { setBusy(false); }
  }

  async function restart() {
    setConfirmRestart(false);
    setBusy(true);
    try { await bridge.restartAsAdministrator(); }
    catch (err) { notify(errorText(err)); }
    finally { setBusy(false); }
  }

  const idle = !hostEnabled && !hostRunning && !activeSession;
  return <details className="panel-card" onToggle={event => setExpanded(event.currentTarget.open)}>
    <summary className="setting-title" style={{ cursor: 'pointer' }}>远控输入诊断与本地点击靶标</summary>
    <p className="setting-desc" style={{ marginBlock: 10 }}>
      {hostRunning ? '本机被控服务运行中，每秒刷新。' : '本机被控服务已停止，仍可在本机测试点击。'}
      清零后，请让远端单击下方按钮一次。接收和系统调用按事件计数，按下与松开各计一次。靶标只统计此按钮收到的事件，包含本机操作。
    </p>
    {error && <p role="alert" className="bridge-error">{error}</p>}
    {sessionLock && <div className="setting-desc" role="status">
      被控会话 · {!sessionLock.activeSession ? '无活动会话' : !sessionLock.locked ? '会话锁已解除'
        : sessionLock.mode === 'localFallback' ? '等待被控端在应用内确认' : '等待被控端完成系统锁屏与解锁'}
      {sessionLock.reason && <div>{sessionLock.reason}</div>}
    </div>}
    {snapshot && <>
      {windows && <div className="setting-title">当前进程 · {snapshot.processElevated ? '管理员权限' : '普通用户权限'}</div>}
      <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit,minmax(152px,1fr))', gap: 12, marginBlock: 14 }}>
        {([
          ['主机接收', [['鼠标移动', snapshot.receivedMoves], ['鼠标按键', snapshot.receivedButtons],
            ['键盘', snapshot.receivedKeys], ['滚轮', snapshot.receivedWheels]]],
          ['策略拦截', [['只读', snapshot.blockedViewOnly], ['隐私模式', snapshot.blockedPrivacy],
            ['系统锁定', snapshot.blockedOsLock], ['会话锁定', snapshot.blockedSessionLock]]],
          ['系统调用', [['调用成功', snapshot.injectedOk], ['锁定跳过', snapshot.skippedLocked],
            ['调用失败', snapshot.injectedErr], ['光标回退', snapshot.sendInputFallbackMoves]]],
        ] as const).map(([title, rows]) => <div key={title}>
          <div className="setting-title">{title}</div>
          {rows.map(([label, count]) => <div key={label} className="setting-desc flex justify-between">
            <span>{label}</span><span className="mono">{count}</span>
          </div>)}
        </div>)}
      </div>
      {snapshot.lastError && <p className="bridge-error" style={{ overflowWrap: 'anywhere' }}>最近错误 · {snapshot.lastError}</p>}
    </>}
    <button type="button" className="btn btn-primary" style={{ width: '100%', minHeight: 64, touchAction: 'manipulation' }}
      disabled={busy} onPointerDown={() => setHits(h => ({ ...h, down: h.down + 1 }))}
      onPointerUp={() => setHits(h => ({ ...h, up: h.up + 1 }))}
      onClick={() => setHits(h => ({ ...h, click: h.click + 1 }))}>点击这里测试</button>
    <div className="flex items-center justify-between gap-2" style={{ marginTop: 10 }}>
      <output className="mono" aria-live="polite">按下 {hits.down} · 松开 {hits.up} · 点击 {hits.click}</output>
      <button className="btn btn-secondary" disabled={busy} onClick={() => void clear()}>全部清零</button>
    </div>
      {windows && snapshot && snapshot.sendInputFallbackMoves > 0 && <p role="status" className="setting-desc" style={{ marginBlock: 10 }}>
        有 {snapshot.sendInputFallbackMoves} 次 SendInput 后未检测到光标到达目标，已回退到 SetCursorPos。
        若光标能动但点击或键盘无效，可能与系统策略或本机安全软件（如火绒）的模拟输入防护有关。仅凭回退次数无法确定原因。
      </p>}
    {windows && snapshot && !snapshot.processElevated && <>
      <p className="setting-desc" style={{ marginBlock: 10 }}>
        Windows 用户界面特权隔离（UIPI）或安全防护可能影响输入。系统调用成功也不代表目标窗口已收到点击。
        如需更高权限，请先断开会话并关闭本机被控服务，然后在本机操作。重启将关闭其他活动任务。
      </p>
      {confirmRestart && idle ? <div>
        <p className="setting-desc">重启后被控服务仍关闭。管理员权限不保证点击生效。</p>
        <div className="flex gap-2">
          <button type="button" className="btn btn-secondary" onClick={() => setConfirmRestart(false)}>取消</button>
          <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void restart()}>继续并请求系统确认</button>
        </div>
      </div> : <button type="button" className="btn btn-secondary" disabled={busy || !idle} onClick={() => setConfirmRestart(true)}>
        以管理员身份重启本机端（需系统 UAC 确认）
      </button>}
    </>}
  </details>;
}
