import { useEffect, useRef, useState } from 'react';
import { BookmarkCheck, Copy, LayoutGrid, List, MoreHorizontal, Pencil, Power, Radar, RefreshCw, Smartphone, Terminal, Trash2 } from 'lucide-react';
import { loadDeviceAliases, saveDeviceAlias, type DeviceAliasMap } from '../lib/deviceAliases';
import { errorText, isAndroid, isNative, type Device, type SavedDeviceRecord } from '../lib/tauriBridge';
import { copyText, useMirynStore } from '../stores/useMirynStore';
import { MobileSheetHandle } from './MobileSheetHandle';
import { QuickConnectPanel } from './QuickConnectPanel';
import { MobileSheet } from './MobileSheet';
import { WolPanel, WolSettingsDialog, type WolSettingsTarget } from './WolPanel';

export const dotClass = (device: Device) => device.routeKind === 'p2p' ? 'online' : device.routeKind;

type UnifiedEntry =
  | {
      kind: 'discovered';
      id: string;
      device: Device;
      saved?: SavedDeviceRecord;
    }
  | {
      kind: 'saved';
      id: string;
      saved: SavedDeviceRecord;
    };

function wakeMac(entry: UnifiedEntry) {
  if (entry.saved?.wolOverride) return entry.saved.macAddress;
  return entry.saved?.macAddress ?? (entry.kind === 'discovered' ? entry.device.macAddress : undefined);
}

function OsIcon({ osType, os }: { osType: 'windows' | 'linux'; os: string }) {
  return <div className="os-icon-box">
    {isAndroid && /^android/i.test(os) ? <Smartphone size={23} /> : osType === 'windows' ? <svg width="15" height="15" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <path d="M2 3.5L11 2.2v9.3H2V3.5zm10 0L22 2v9.5H12V3.5zM2 12.5h9v9.3L2 20.5v-8zm10 0h10V22l-10-1.5v-8z" />
    </svg> : <Terminal size={15} />}
  </div>;
}

function RoleBadges({ entry }: { entry: UnifiedEntry }) {
  if (entry.kind === 'saved') {
    return <span className="dev-role-tag saved"><BookmarkCheck size={10} />已保存</span>;
  }
  const isLocal = entry.device.source === 'local';
  return <>
    {entry.saved && <span className="dev-role-tag saved"><BookmarkCheck size={10} />已保存</span>}
    {isLocal
      ? <span className="dev-role-tag local">本机</span>
      : <span className="dev-role-tag discovered"><Radar size={10} />自动发现</span>}
  </>;
}

function Route({ device, compact = false }: { device: Device; compact?: boolean }) {
  const waking = useMirynStore((state) => state.waking[device.id]);
  return <span className={`route-badge mono ${!waking && device.routeKind === 'p2p' ? 'p2p' : ''}`}
    style={compact ? { padding: '1px 7px', fontSize: 11 } : undefined}>
    {!compact && <span className={waking ? 'spinner' : `dot ${dotClass(device)}`} />}
    {waking || [device.route, device.latency].filter(Boolean).join(' · ')}
  </span>;
}

interface MenuProps {
  entry: UnifiedEntry;
  code: string;
  displayName: string;
  open: boolean;
  onToggle: () => void;
  onRename: () => void;
  onEditWol: (target: WolSettingsTarget) => void;
  onClose: () => void;
}

function DeviceMoreMenu({ entry, code, displayName, open, onToggle, onRename, onEditWol, onClose }: MenuProps) {
  const { removeSavedDevice, notify, wake, waking } = useMirynStore();
  const savedTarget = entry.saved;
  const mac = wakeMac(entry);
  const canSetWol = isNative && (entry.kind === 'saved' || entry.device.source !== 'local');
  const role = isAndroid ? undefined : 'menuitem';
  const sheet = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    if (isAndroid && open && !sheet.current?.open) sheet.current?.showModal();
  }, [open]);

  const actions = <>
    {canSetWol && mac && <button type="button" role={role} className="dev-more-item wol-menu-wake"
      disabled={!!waking[entry.id]} onClick={() => { onClose(); void wake({ id: entry.id, name: displayName }); }}>
      <Power size={16} /> <span>局域网唤醒（WoL）</span>
      {isAndroid && <code className="wol-menu-mac mono">{mac}</code>}
    </button>}
    {canSetWol && <button type="button" role={role} className="dev-more-item" onClick={() => {
      onClose();
      onEditWol({ id: entry.id, name: displayName, mac, broadcast: savedTarget?.wolBroadcast });
    }}><Pencil size={16} /> 编辑唤醒 MAC</button>}
    <button type="button" role={role} className="dev-more-item" onClick={() => { onClose(); onRename(); }}>
      <Pencil size={16} /> 修改设备备注名
    </button>
    <button type="button" role={role} className="dev-more-item" onClick={() => { onClose(); void copyText(code, '已复制设备码'); }}>
      <Copy size={16} /> 复制设备码
    </button>
    {savedTarget && <button type="button" role={role} className="dev-more-item danger" onClick={() => {
      onClose();
      void removeSavedDevice(savedTarget.id).then(() => notify(`已移除保存的设备 ${displayName}`))
        .catch((error) => notify(errorText(error)));
    }}><Trash2 size={16} /> 移除保存记录</button>}
  </>;

  return <div className="dev-more-wrap" onClick={(event) => event.stopPropagation()}>
    <button
      type="button"
      className={open ? 'dev-more-btn active' : 'dev-more-btn'}
      title="更多操作"
      aria-label={`更多操作：${displayName}`}
      aria-expanded={open}
      onClick={onToggle}
    >
      <MoreHorizontal size={15} />
    </button>
    {open && isAndroid && <dialog ref={sheet} className="cmd-modal bridge-dialog android-device-sheet"
      aria-label={`${displayName}的操作`} onCancel={onClose}
      onClick={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <MobileSheetHandle onDismiss={onClose} />
      <div className="android-device-sheet-body">
        <h2>{displayName}</h2>
        {actions}
        <button type="button" className="btn btn-secondary" onClick={onClose}>取消</button>
      </div>
    </dialog>}
    {open && !isAndroid && <div className="dev-more-menu" role="menu">{actions}</div>}
  </div>;
}

function EntryActions({
  entry, stretch = false, menu,
}: { entry: UnifiedEntry; stretch?: boolean; menu: React.ReactNode }) {
  const { wake, waking, connect, openBridge, sessionPending } = useMirynStore();
  const flex = stretch ? { flex: 1 } : undefined;

  if (entry.kind === 'saved') {
    const { saved } = entry;
    return <>
      {saved.hasDesktop && <button type="button" className="btn btn-primary" style={flex} disabled={sessionPending}
        onClick={() => openBridge({ input: saved.targetInput, savedDeviceId: saved.id, type: 'desktop', autoConnect: true, useSavedKey: true })}>远程桌面</button>}
      {saved.hasSsh && <button type="button" className={`btn ${saved.hasDesktop ? 'btn-secondary' : 'btn-primary'}`}
        style={saved.hasDesktop ? undefined : flex} disabled={sessionPending}
        onClick={() => openBridge({ input: saved.targetInput, savedDeviceId: saved.id, type: 'ssh', autoConnect: true, useSavedKey: true })}>{saved.hasDesktop ? 'SSH' : 'SSH 终端'}</button>}
      {menu}
    </>;
  }

  const { device } = entry;
  if (device.status === 'offline' && wakeMac(entry)) {
    return <>
      <button type="button" className="btn btn-wol" style={flex} disabled={!!waking[device.id]}
        onClick={() => void wake(device)} data-wol={device.id}>
        {waking[device.id] ? <><span className="spinner" />发送中…</> : 'WoL 唤醒'}
      </button>
      {menu}
    </>;
  }

  return <>
    {device.hasDesktop && <button type="button" className="btn btn-primary" style={flex} disabled={sessionPending}
      data-open-rd={device.id} onClick={() => void connect(device, 'desktop')}>远程桌面</button>}
    {device.hasSsh && <button type="button" className={`btn ${device.hasDesktop ? 'btn-secondary' : 'btn-primary'}`}
      style={device.hasDesktop ? undefined : flex} disabled={sessionPending}
      data-open-ssh={device.id} onClick={() => void connect(device, 'ssh')}>{device.hasDesktop ? 'SSH' : 'SSH 终端'}</button>}
    {menu}
  </>;
}

export function DevicesView() {
  const { filter, devices, viewMode, savedDevices, lanPeerCount, notify, refresh } = useMirynStore();
  const [aliases, setAliases] = useState<DeviceAliasMap>(() => loadDeviceAliases());
  const [menuId, setMenuId] = useState<string | null>(null);
  const [wolTarget, setWolTarget] = useState<WolSettingsTarget | null>(null);
  const [manualWol, setManualWol] = useState(false);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [draftAlias, setDraftAlias] = useState('');
  const [refreshing, setRefreshing] = useState(false);
  const [pull, setPull] = useState(0);
  const pullStart = useRef<number>();
  const pullOffset = useRef(0);
  const swipeStart = useRef<{ x: number; y: number }>();
  const online = devices.filter((device) => device.status === 'online').length;

  async function reload() {
    if (refreshing) return;
    setRefreshing(true);
    try { await refresh(); }
    finally { setRefreshing(false); }
  }

  function finishPull(cancelled: boolean) {
    if (pullStart.current !== undefined && pullOffset.current >= 52 && !cancelled) void reload();
    pullStart.current = undefined;
    pullOffset.current = 0;
    setPull(0);
  }

  useEffect(() => {
    if (!menuId || isAndroid) return;
    const close = () => setMenuId(null);
    window.addEventListener('click', close);
    return () => window.removeEventListener('click', close);
  }, [menuId]);

  const savedMap = new Map(savedDevices.map((item) => [item.id, item]));
  const discoveredIds = new Set<string>();

  const unified: UnifiedEntry[] = [];
  for (const device of devices) {
    discoveredIds.add(device.id);
    if (filter !== 'all' && device.status !== filter) continue;
    unified.push({ kind: 'discovered', id: device.id, device, saved: savedMap.get(device.id) });
  }
  for (const saved of savedDevices) {
    if (discoveredIds.has(saved.id)) continue;
    if (filter === 'online') continue;
    unified.push({ kind: 'saved', id: saved.id, saved });
  }

  function startRename(id: string, currentAlias: string, rawName: string) {
    setEditingId(id);
    setDraftAlias(currentAlias || rawName);
  }

  function commitRename(id: string, rawName: string) {
    const trimmed = draftAlias.trim();
    const value = trimmed === rawName ? '' : trimmed;
    setAliases(saveDeviceAlias(id, value));
    setEditingId(null);
    notify(value ? `设备备注已更新为「${value}」` : '已恢复原始设备名称');
  }

  function renderNameBlock(entry: UnifiedEntry, rawName: string, os: string) {
    const alias = aliases[entry.id] ?? '';
    const displayName = alias || rawName;
    if (editingId === entry.id) {
      return <form className="dev-rename-form" onSubmit={(event) => { event.preventDefault(); commitRename(entry.id, rawName); }}>
        <input
          autoFocus
          value={draftAlias}
          placeholder={`备注名（留空恢复 ${rawName}）`}
          onChange={(event) => setDraftAlias(event.target.value)}
          onKeyDown={(event) => { if (event.key === 'Escape') setEditingId(null); }}
        />
        <button type="submit" className="copy-mini-btn">保存</button>
        <button type="button" className="copy-mini-btn" onClick={() => setEditingId(null)}>取消</button>
      </form>;
    }
    return <div className="min-w-0">
      <div className="dev-name-line">
        <span className="dev-name" title={alias ? `${alias}（原名：${rawName}）` : rawName}>{displayName}</span>
        <RoleBadges entry={entry} />
      </div>
      <div className="dev-meta">{alias ? `${rawName} · ${os}` : os}</div>
    </div>;
  }

  return <section className={isAndroid ? 'view active android-page android-devices' : 'view active'} id="view-devices"
    onTouchStart={isAndroid ? (event) => {
      pullStart.current = event.touches.length === 1 && event.currentTarget.scrollTop <= 0
        ? event.touches[0].clientY : undefined;
    } : undefined}
    onTouchMove={isAndroid ? (event) => {
      if (pullStart.current === undefined) return;
      if (event.touches.length !== 1 || event.currentTarget.scrollTop > 0) { finishPull(true); return; }
      pullOffset.current = Math.max(0, Math.min(62, (event.touches[0].clientY - pullStart.current) * 0.48));
      setPull(pullOffset.current);
    } : undefined}
    onTouchCancel={isAndroid ? () => finishPull(true) : undefined}
    onTouchEnd={isAndroid ? () => finishPull(false) : undefined}>
    {isAndroid && <>
      <div className="android-device-status">
        <span className="quick-capsule"><span className="dot online" />局域网 · {lanPeerCount} 台</span>
        <span className="quick-capsule">在线 · {online} 台</span>
        <button type="button" className="android-icon-btn" aria-label="刷新设备" disabled={refreshing}
          onClick={() => void reload()}><RefreshCw size={18} /></button>
      </div>
      {(pull > 10 || refreshing) && <div className="android-refresh-note" role="status">
        {refreshing ? '正在刷新设备…' : pull >= 52 ? '松手刷新' : '下拉刷新'}
      </div>}
    </>}
    <div className="page-toolbar">
      <div className="filter-group" id="device-filters">
        {([['all', '全部'], ['online', '在线'], ['offline', '离线']] as const).map(([key, label]) =>
          <button key={key} type="button" className={filter === key ? 'filter-pill active' : 'filter-pill'}
            aria-pressed={filter === key} onClick={() => useMirynStore.setState({ filter: key })}>{label}</button>)}
      </div>
      {isAndroid && isNative && <button type="button" className="btn btn-secondary" onClick={() => setManualWol(true)}>
        <Power size={15} /> 手动唤醒
      </button>}
      {!isAndroid && <div className="seg" role="group" aria-label="视图切换">
        {([['list', '精密列表', List], ['card', '卡片视图', LayoutGrid]] as const).map(([key, label, Icon]) =>
          <button key={key} type="button" className={viewMode === key ? 'seg-btn active' : 'seg-btn'}
            aria-pressed={viewMode === key} onClick={() => useMirynStore.setState({ viewMode: key })}><Icon size={13} />{label}</button>)}
      </div>}
    </div>

    {!isAndroid && <QuickConnectPanel />}
    {isAndroid && unified.length === 0 && <p className="android-empty">当前没有设备</p>}

    {!isAndroid && viewMode === 'list' ? <div className="table-card table-card-overflow">
      <div className="table-head">
        <div>设备名称</div><div className="col-id">设备码</div><div>链路与方案</div>
        <div className="col-spec">来源 / 规格</div><div className="text-right">操作</div>
      </div>
      {unified.map((entry) => {
        const rawName = entry.kind === 'saved' ? entry.saved.name : entry.device.name;
        const displayName = aliases[entry.id] || rawName;
        const os = entry.kind === 'saved' ? entry.saved.os : entry.device.os;
        const osType = entry.kind === 'saved' ? entry.saved.osType : entry.device.osType;
        const code = entry.kind === 'saved'
          ? entry.saved.id.replace(/(\d{3})(?=\d)/g, '$1 ')
          : entry.device.code;
        const menu = <DeviceMoreMenu
          entry={entry}
          code={code}
          displayName={displayName}
          open={menuId === entry.id}
          onToggle={() => setMenuId(menuId === entry.id ? null : entry.id)}
          onRename={() => startRename(entry.id, aliases[entry.id] ?? '', rawName)}
          onEditWol={setWolTarget}
          onClose={() => setMenuId(null)}
        />;
        return <div className="table-row" key={entry.id}>
          <div className="dev-cell">
            <OsIcon osType={osType} os={os} />
            {renderNameBlock(entry, rawName, os)}
          </div>
          <div className="mono col-id" style={{ fontSize: 12, color: 'var(--text-secondary)' }}>{code}</div>
          <div>
            {entry.kind === 'saved'
              ? <span className="route-badge mono saved-scheme-pill">{entry.saved.lastRouteLabel}</span>
              : <Route device={entry.device} />}
          </div>
          <div className="spec-pill col-spec">
            {entry.kind === 'saved' ? '已保存方案' : entry.device.spec}
          </div>
          <div className="actions-cell"><EntryActions entry={entry} menu={menu} /></div>
        </div>;
      })}
    </div> : <div className="cards-grid">
      {unified.map((entry) => {
        const rawName = entry.kind === 'saved' ? entry.saved.name : entry.device.name;
        const displayName = aliases[entry.id] || rawName;
        const os = entry.kind === 'saved' ? entry.saved.os : entry.device.os;
        const osType = entry.kind === 'saved' ? entry.saved.osType : entry.device.osType;
        const code = entry.kind === 'saved'
          ? entry.saved.id.replace(/(\d{3})(?=\d)/g, '$1 ')
          : entry.device.code;
        const menu = <DeviceMoreMenu
          entry={entry}
          code={code}
          displayName={displayName}
          open={menuId === entry.id}
          onToggle={() => setMenuId(menuId === entry.id ? null : entry.id)}
          onRename={() => startRename(entry.id, aliases[entry.id] ?? '', rawName)}
          onEditWol={setWolTarget}
          onClose={() => setMenuId(null)}
        />;
        return <div className="dev-card" key={entry.id}
          onTouchStart={isAndroid ? (event) => {
            const finger = event.touches[0];
            swipeStart.current = event.touches.length === 1 ? { x: finger.clientX, y: finger.clientY } : undefined;
          } : undefined}
          onTouchCancel={isAndroid ? () => { swipeStart.current = undefined; } : undefined}
          onTouchEnd={isAndroid ? (event) => {
            const start = swipeStart.current;
            swipeStart.current = undefined;
            const finger = event.changedTouches[0];
            if (start && event.touches.length === 0 && start.x - finger.clientX > 55 &&
                Math.abs(finger.clientY - start.y) < 32) setMenuId(entry.id);
          } : undefined}>
          <div className="card-top">
            <div className="dev-cell">
              <OsIcon osType={osType} os={os} />
              {renderNameBlock(entry, rawName, os)}
            </div>
            <span className={`dot ${entry.kind === 'saved' ? 'offline' : dotClass(entry.device)}`} style={{ marginTop: 6 }} />
          </div>
          <div className="card-mid">
            <div className="card-mid-row"><span>设备码</span><span className="mono" style={{ color: 'var(--text-primary)', fontWeight: 600 }}>{code}</span></div>
            <div className="card-mid-row">
              <span>{entry.kind === 'saved' ? '上次方案' : '链路'}</span>
              {entry.kind === 'saved'
                ? <span className="route-badge mono saved-scheme-pill">{entry.saved.lastRouteLabel}</span>
                : <Route device={entry.device} compact />}
            </div>
            {!isAndroid && <div className="card-mid-row"><span>规格</span><span>{entry.kind === 'saved' ? '常驻保存' : entry.device.spec}</span></div>}
          </div>
          <div className="card-foot"><EntryActions entry={entry} stretch={!isAndroid} menu={menu} /></div>
        </div>;
      })}
    </div>}
    {wolTarget && <WolSettingsDialog target={wolTarget} onClose={() => setWolTarget(null)} />}
    {manualWol && <MobileSheet title="局域网唤醒（WoL）" onClose={() => setManualWol(false)}>
      <WolPanel />
    </MobileSheet>}
  </section>;
}
