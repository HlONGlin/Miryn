import { create } from 'zustand';
import {
  bridge, defaultEasyTierPeer, defaultPrefs, errorText, initialPreviewDevices, isAndroid, isNative, previewMesh,
  type Bootstrap, type Chrome, type DesktopOptions, type Device, type Eco, type MeshKind,
  type MeshStatus, type NodeInfo, type Prefs, type Telemetry,
  type BridgeConnectOptions, type LockState, type PublicRoomState, type RoomMode, type SavedDeviceRecord,
} from '../lib/tauriBridge';
import { touchFeedback } from '../lib/useMobileDesktopInput';

export type View = 'devices' | 'desktop' | 'ssh' | 'nodes' | 'settings' | 'quick' | 'host';
export type NodeTab = "connection" | "deploy" | "ecosystem";
type SessionType = 'desktop' | 'ssh';
export type Session = { sessionId?: string; type: SessionType; device: Device; bridgeOptions?: BridgeConnectOptions; viewOnly?: boolean };
export type BridgePrompt = { useSavedKey?: boolean; autoConnect?: boolean; initialPassword?: string; viewOnly?: boolean; route?: BridgeConnectOptions['bridgeMode']; auth?: BridgeConnectOptions['authMode']; input: string; device?: Device; type?: SessionType; savedDeviceId?: string };
interface Store {
  theme: 'light' | 'dark'; chrome: Chrome; activeView: View; sidebarOpen: boolean;
  toggleTheme: () => void;
  filter: 'all' | 'online' | 'offline'; viewMode: 'list' | 'card';
  devices: Device[]; localDeviceCode: string; meshStatus: MeshStatus; nodeInfo: NodeInfo | null;
  serverUrl: string | null; serverConfigured: boolean; accessKey: string; apiToken: string;
  hostEnabled: boolean; lockOnConnect: boolean; hostRunning: boolean; hostQuicPort: number | null; hostPending: boolean;
  hostCertificateSha256: string | null;
  tempPassword: string; hasFixedPassword: boolean; easytierReady: boolean; shareCode: string;
  publicRoom: PublicRoomState | null; lanPeerCount: number; defaultPublicRoomPeer: string;
  easytierNodePool: string[]; easytierPoolUrl: string | null; nodeTab: NodeTab;
  savedDevices: SavedDeviceRecord[]; lastRoomEngine: RoomMode | null;
  bridgePrompt: BridgePrompt | null; connectionError: string; keyboardLocked: boolean;
  activeSession: Session | null; sessionPending: boolean; optionsPending: boolean;
  eco: Eco; prefs: Prefs; rdOpts: DesktopOptions; telemetry: Telemetry | null;
  cmdOpen: boolean; drawerOpen: boolean; toast: string; waking: Record<string, string>;
  pendingDesktop: { id: string; ended?: string } | null;
  desktopPoppedOut: boolean;
  desktopWindowClosed: (sessionId: string) => void;
  retryDesktop: BridgePrompt | null;
  desktopEnded: (id: string, reason: string) => void;
  applyLock: (state: LockState) => void;
  lockState: LockState;
  refreshLockState: () => Promise<void>;
  lockApp: () => Promise<void>;
  unlockApp: (pin: string) => Promise<boolean>;
  bootstrap: () => Promise<void>;
  refresh: () => Promise<void>;
  setConnectionConfig: (url: string, key: string, token: string) => Promise<void>;
  setFixedPassword: (password: string) => Promise<void>;
  removeSavedDevice: (id: string) => Promise<void>;
  setSavedDeviceMac: (id: string, macAddress?: string, wolBroadcast?: string) => Promise<void>;
  toggleHost: () => Promise<void>;
  toggleLockOnConnect: () => Promise<void>;
  refreshTempPassword: () => Promise<void>;
  startPublicRoom: (bootstrapPeer?: string, mode?: RoomMode, overridePool?: string[]) => Promise<PublicRoomState>;
  saveEasyTierPool: (peers: string[], poolUrl?: string) => Promise<void>;
  rotatePublicRoom: () => Promise<PublicRoomState>;
  openMeshWizard: () => void;
  stopPublicRoom: () => Promise<void>;
  importWireGuard: (text: string) => Promise<number>;
  navigate: (view: View) => void;
  notify: (message: string) => void;
  toggleMesh: (kind: MeshKind) => Promise<void>;
  togglePref: (key: keyof Prefs) => Promise<void>;
  wake: (device: Pick<Device, 'id' | 'name'>) => Promise<void>;
  connect: (device: Device, type: SessionType) => void;
  openBridge: (prompt: BridgePrompt) => void;
  startSession: (session: Session) => Promise<void>;
  finishSsh: (session: Session, error?: string) => void;
  disconnect: (reason?: string) => Promise<void>;
  toggleDesktopOption: (key: keyof DesktopOptions) => Promise<void>;

}

let toastTimer: number | undefined;
const initialOptions: DesktopOptions = { sharp444: true, vdd: true, privacy: false, hud: false, file: false };

const themeStorageKey = 'miryn-theme';

function initialTheme(): Store['theme'] {
  try { return localStorage.getItem(themeStorageKey) === 'dark' ? 'dark' : 'light'; }
  catch { return 'light'; }
}

function connectionState(boot: Bootstrap) {
  return {
    devices: boot.devices, meshStatus: boot.meshStatus, nodeInfo: boot.nodeInfo, eco: boot.ecoSwitches,
    serverUrl: boot.serverUrl, serverConfigured: boot.serverConfigured, accessKey: boot.accessKey ?? '',
    apiToken: boot.apiToken ?? '', hostEnabled: boot.hostEnabled, lockOnConnect: boot.lockOnConnect ?? false, hostRunning: boot.hostRunning, hostQuicPort: boot.hostQuicPort,
    hostCertificateSha256: boot.hostCertificateSha256,
    tempPassword: boot.tempPassword ?? '', hasFixedPassword: boot.hasFixedPassword, easytierReady: boot.easytierReady,
    shareCode: boot.shareCode,
    easytierNodePool: boot.easytierNodePool, easytierPoolUrl: boot.easytierPoolUrl,
    publicRoom: boot.publicRoom, lanPeerCount: boot.lanPeerCount, defaultPublicRoomPeer: boot.defaultPublicRoomPeer,
    savedDevices: boot.savedDevices ?? [], lastRoomEngine: boot.lastRoomEngine ?? null,
  };
}

export const useMirynStore = create<Store>((set, get) => ({
  theme: initialTheme(), chrome: 'windows', activeView: 'devices', sidebarOpen: false,
  filter: 'all', viewMode: 'list', devices: isNative ? [] : initialPreviewDevices,
  localDeviceCode: isNative ? '—' : 'MRN-842-910',
  meshStatus: isNative ? { ...previewMesh, easytierAvailable: false, easytierBinaryFound: false, peerCount: 0, externalPeerCount: 0, rttMs: null, natType: 'Userspace' } : previewMesh,
  nodeInfo: null, serverUrl: null, serverConfigured: false, accessKey: '', apiToken: '',
  hostEnabled: true, lockOnConnect: false, hostRunning: false, hostQuicPort: null, hostCertificateSha256: null, hostPending: false,
  tempPassword: '', hasFixedPassword: false, easytierReady: false, shareCode: '',
  publicRoom: null, lanPeerCount: 0, defaultPublicRoomPeer: defaultEasyTierPeer,
  easytierNodePool: [], easytierPoolUrl: null, nodeTab: "connection",
  savedDevices: [], lastRoomEngine: null,
  bridgePrompt: null, connectionError: '', keyboardLocked: false, activeSession: null, sessionPending: false, optionsPending: false,
  eco: { tailscale: !isNative, zerotier: false, netbird: false, wireguard: false },
  prefs: defaultPrefs, rdOpts: initialOptions, telemetry: null,
  cmdOpen: false, drawerOpen: false, toast: '', waking: {},
  pendingDesktop: null, retryDesktop: null, desktopPoppedOut: false,
  applyLock(lockState) {
    if (lockState.locked) {
      set({ lockState, cmdOpen: false, drawerOpen: false, keyboardLocked: false,
        bridgePrompt: null, retryDesktop: null, accessKey: '', apiToken: '', tempPassword: '' });
    } else {
      set({ lockState });
    }
  },
  lockState: { locked: isNative, hasPin: false, autoLockMinutes: 5 },
  async refreshLockState() {
    const previous = get().lockState;
    try {
      const status = await bridge.getLockState();
      if (get().lockState === previous) get().applyLock(status);
    } catch (error) { get().notify(errorText(error)); }
  },
  async lockApp() {
    const lockState = await bridge.lockApp();
    get().applyLock(lockState);
  },
  async unlockApp(pin) {
    const ok = await bridge.unlockApp(pin);
    if (ok) {
      await get().refreshLockState();
      void get().refresh();
    }
    return ok;
  },
  toggleTheme() {
    const next = get().theme === 'light' ? 'dark' : 'light';
    set({ theme: next });
    try { localStorage.setItem(themeStorageKey, next); }
    catch { /* Storage may be unavailable in a restricted WebView. */ }
  },
  async bootstrap() {
    try {
      const [boot] = await Promise.all([bridge.bootstrap(), get().refreshLockState()]);
      const lockState = get().lockState;
      set({
        chrome: boot.platform === 'windows' ? 'windows' : 'linux',
        ...connectionState(boot), localDeviceCode: boot.localDeviceCode, prefs: boot.prefs,
        ...(lockState.locked ? { accessKey: '', apiToken: '', tempPassword: '' } : {}),
      });
    } catch (error) { get().notify(errorText(error)); }
  },
  async refresh() {
    try {
      const boot = await bridge.bootstrap();
      const next = connectionState(boot);
      if (get().lockState.locked) {
        next.accessKey = '';
        next.apiToken = '';
        next.tempPassword = '';
      }
      set(next);
    } catch (error) { get().notify(errorText(error)); }
  },
  async setConnectionConfig(url, key, token) {
    set(connectionState(await bridge.setConnectionConfig(url, key, token)));
  },
  async toggleHost() {
    const { hostEnabled, hostPending } = get();
    if (hostPending) return;
    set({ hostPending: true });
    try {
      set(connectionState(await bridge.setHostEnabled(!hostEnabled)));
    } catch (error) { get().notify(errorText(error)); }
    finally { set({ hostPending: false }); }
  },
  async toggleLockOnConnect() {
    const before = get().lockOnConnect;
    set({ lockOnConnect: !before });
    try {
      set(connectionState(await bridge.setLockOnConnect(!before)));
      get().notify(!before ? '已开启：远程连接后自动锁屏（需本地解锁后才可操作）' : '已关闭：远程连接后自动锁屏');
    } catch (error) {
      set({ lockOnConnect: before });
      get().notify(errorText(error));
    }
  },
  async setFixedPassword(password) {
    set(connectionState(await bridge.setFixedPassword(password)));
  },
  async removeSavedDevice(id) {
    const savedDevices = await bridge.removeSavedDevice(id);
    set({ savedDevices });
  },
  async setSavedDeviceMac(id, macAddress, wolBroadcast) {
    const savedDevices = await bridge.setSavedDeviceMac(id, macAddress, wolBroadcast);
    set({ savedDevices });
  },
  async refreshTempPassword() {
    if (get().hostPending) return;
    set({ hostPending: true });
    try { set({ tempPassword: await bridge.refreshTempPassword() }); }
    catch (error) { get().notify(errorText(error)); }
    finally { set({ hostPending: false }); }
  },
  async startPublicRoom(bootstrapPeer, mode, overridePool) {
    const publicRoom = await bridge.startPublicRoom(bootstrapPeer, mode, overridePool);
    set({ publicRoom, lastRoomEngine: mode ?? 'auto', defaultPublicRoomPeer: publicRoom.bootstrapPeer || get().defaultPublicRoomPeer });
    return publicRoom;
  },
  async saveEasyTierPool(peers, poolUrl) {
    await bridge.saveEasyTierPool(peers, poolUrl);
    await get().refresh();
  },
  async rotatePublicRoom() {
    const publicRoom = await bridge.rotatePublicRoom();
    set({ publicRoom, defaultPublicRoomPeer: publicRoom.bootstrapPeer || get().defaultPublicRoomPeer });
    return publicRoom;
  },
  openMeshWizard() {
    get().navigate('nodes');
    set({ nodeTab: 'ecosystem', drawerOpen: false });
  },
  async stopPublicRoom() {
    await bridge.stopPublicRoom();
    set({ publicRoom: null });
  },
  async importWireGuard(text) {
    const count = await bridge.importWireGuard(text);
    await get().refresh();
    return count;
  },
  navigate(activeView) {
    if (activeView === 'desktop' && get().desktopPoppedOut) {
      void bridge.focusDesktopWindow().catch(error => get().notify(errorText(error)));
      return;
    }
    set({ activeView, sidebarOpen: false, ...(activeView === "desktop" ? {} : { keyboardLocked: false }) });
  },
  notify(toast) {
    window.clearTimeout(toastTimer);
    set({ toast });
    toastTimer = window.setTimeout(() => set({ toast: '' }), 2200);
  },
  async toggleMesh(kind) {
    const old = get().eco[kind];
    set(({ eco }) => ({ eco: { ...eco, [kind]: !old } }));
    try {
      set({ devices: await bridge.mesh(kind, !old) });
      get().notify(`${meshLabels[kind]} 已${old ? '关闭' : '开启'}`);
    } catch (error) {
      set(({ eco }) => eco[kind] === !old ? ({ eco: { ...eco, [kind]: old } }) : {});
      get().notify(errorText(error));
    }
  },
  async togglePref(key) {
    const before = get().prefs;
    const prefs = { ...before, [key]: !before[key] };
    set({ prefs });
    try { await bridge.preferences(prefs); }
    catch (error) {
      if (get().prefs === prefs) set({ prefs: before });
      get().notify(errorText(error));
    }
  },
  async wake(device) {
    if (get().waking[device.id]) return;
    set(({ waking }) => ({ waking: { ...waking, [device.id]: '正在发送唤醒魔术包…' } }));
    try {
      const result = await bridge.wake(device);
      if (result.sent) touchFeedback();
      get().notify(result.message);
      if (result.sent) await get().refresh();
    } catch (error) { get().notify(errorText(error)); }
    finally {
      set(({ waking }) => {
        const remaining = { ...waking };
        delete remaining[device.id];
        return { waking: remaining };
      });
    }
  },
  connect(device, type) {
    if (device.source !== 'local') {
      get().openBridge({ input: device.id, device, type, autoConnect: true, useSavedKey: true });
    } else {
      void get().startSession({ device, type });
    }
  },
  openBridge(prompt) {
    if (!get().sessionPending) {
      set({ bridgePrompt: prompt, connectionError: '', cmdOpen: false, drawerOpen: false, keyboardLocked: false });
    }
  },
  desktopWindowClosed(id) {
    const { pendingDesktop, activeSession, activeView, desktopPoppedOut } = get();
    if (pendingDesktop?.id === id) {
      set({ pendingDesktop: { id, ended: pendingDesktop.ended ?? '远控窗口已关闭' } });
      return;
    }
    if (!desktopPoppedOut || activeSession?.sessionId !== id) return;
    set({ activeSession: null, desktopPoppedOut: false, telemetry: null, keyboardLocked: false,
      retryDesktop: null, activeView: activeView === 'desktop' ? 'devices' : activeView });
  },
  desktopEnded(id, reason) {
    const { pendingDesktop, activeSession, sessionPending, lockState } = get();
    if (pendingDesktop?.id === id) {
      set({ pendingDesktop: { id, ended: reason } });
      return;
    }
    if (activeSession?.sessionId !== id || activeSession.type !== 'desktop' || sessionPending) return;
    const retry = lockState.locked ? null : get().retryDesktop;
    void get().disconnect(reason).then(() => {
      if (retry && !get().activeSession && !get().lockState.locked && !get().bridgePrompt) {
        set({ retryDesktop: retry });
      }
    });
  },
  async startSession(session) {
    if (get().sessionPending || get().lockState.locked) return;
    const existing = get().activeSession;
    const { type, device, bridgeOptions } = session;
    if ((!bridgeOptions || get().desktopPoppedOut) && existing?.device.id === device.id && existing.type === type) {
      if (get().desktopPoppedOut) set({ bridgePrompt: null });
      get().navigate(type);
      return;
    }
    const prompt = get().bridgePrompt;
    set({ sessionPending: true, connectionError: '', keyboardLocked: false, retryDesktop: null });
    try {
      const { prefs } = get();
      const rdOpts = { ...initialOptions, sharp444: prefs.yuv444, vdd: prefs.vdd };
      if (existing) {
        if (existing.type === 'desktop') await bridge.stopDesktop();
        set(({ activeView }) => ({ activeSession: null, desktopPoppedOut: false, telemetry: null, activeView: activeView === existing.type ? 'devices' : activeView }));
      }
      if (type === 'ssh') {
        set({ activeSession: session });
        return;
      }
      const sessionId = crypto.randomUUID();
      set({ pendingDesktop: { id: sessionId } });
      const telemetry = await bridge.startDesktop(sessionId, device, rdOpts, bridgeOptions, !!session.viewOnly);
      let desktopPoppedOut = false;
      if (isNative && !isAndroid && !get().pendingDesktop?.ended && !get().lockState.locked) {
        try {
          await bridge.openDesktopWindow({ sessionId, device, telemetry, options: rdOpts, viewOnly: !!session.viewOnly });
          desktopPoppedOut = true;
        } catch {
          get().notify('无法打开独立窗口，已切换到内嵌桌面');
        }
      }
      const ended = get().pendingDesktop?.ended;
      if (ended || get().lockState.locked) {
        await bridge.stopDesktop();
        throw Error(ended ?? '桌面已锁定');
      }
      const retryDesktop: BridgePrompt | null = prompt && bridgeOptions
        ? {
          ...prompt, initialPassword: undefined, autoConnect: undefined, type, device, viewOnly: session.viewOnly, route: bridgeOptions.bridgeMode, auth: bridgeOptions.authMode,
          useSavedKey: bridgeOptions.authMode === 'password' && bridgeOptions.targetServerUrl === get().serverUrl &&
            !!get().accessKey && bridgeOptions.password === get().accessKey,
        }
        : null;
      const activeView = get().activeView;
      set({ pendingDesktop: null, retryDesktop, desktopPoppedOut,
        activeSession: { sessionId, type, device, viewOnly: !!session.viewOnly }, telemetry, rdOpts,
        activeView: desktopPoppedOut ? (activeView === 'desktop' ? 'devices' : activeView) : type,
        sidebarOpen: false, bridgePrompt: null, sessionPending: false });
    } catch (error) {
      const message = errorText(error);
      set({ pendingDesktop: null, connectionError: message, sessionPending: false });
      if (!get().bridgePrompt) get().notify(message);
    }
  },
  finishSsh(session, error) {
    if (get().activeSession !== session || !get().sessionPending) return;
    if (error !== undefined) {
      set({ activeSession: null, sessionPending: false, connectionError: error });
      if (!get().bridgePrompt) get().notify(error);
    } else {
      set({ activeView: 'ssh', sidebarOpen: false, bridgePrompt: null, sessionPending: false });
    }
  },
  async disconnect(reason) {
    const session = get().activeSession;
    if (!session || get().sessionPending) return;
    set({ sessionPending: true, retryDesktop: null });
    try {
      if (session.type === 'desktop') await bridge.stopDesktop();
      set(({ activeView }) => ({
        activeSession: null, activeView: activeView === session.type ? 'devices' : activeView,
        telemetry: null, keyboardLocked: false, desktopPoppedOut: false,
      }));
      get().notify(reason ?? (session.type === 'desktop' ? '已断开远程桌面连接' : `已退出 ${session.device.name} 的终端`));
    } catch (error) { get().notify(errorText(error)); }
    finally { set({ sessionPending: false }); }
  },
  async toggleDesktopOption(key) {
    const { rdOpts, optionsPending, activeSession } = get();
    const options = { ...rdOpts, [key]: !rdOpts[key] };
    if (key === 'hud' || key === 'file') { set({ rdOpts: options }); return; }
    if (optionsPending) return;
    set({ optionsPending: true });
    try {
      const telemetry = await bridge.desktopOptions(options);
      if (get().activeSession === activeSession) {
        set(({ rdOpts: latest }) => ({
          telemetry, rdOpts: { ...options, hud: latest.hud, file: latest.file },
          ...(options.privacy ? { keyboardLocked: false } : {}),
        }));
      }
    } catch (error) { get().notify(errorText(error)); }
    finally { set({ optionsPending: false }); }
  },
}));

export const meshLabels: Record<MeshKind, string> = {
  tailscale: 'Tailscale LocalAPI', zerotier: 'ZeroTier 9993', netbird: 'NetBird', wireguard: 'WireGuard .conf',
};

export async function copyText(value: string, success: string) {
  const notify = useMirynStore.getState().notify;
  try {
    if (isAndroid && isNative) await bridge.writeClipboard(value);
    else if (navigator.clipboard && window.isSecureContext) await navigator.clipboard.writeText(value);
    else {
      const field = document.createElement('textarea');
      field.value = value;
      field.style.cssText = 'position:fixed;opacity:0';
      document.body.append(field);
      field.select();
      try { if (!document.execCommand('copy')) throw Error('copy failed'); }
      finally { field.remove(); }
    }
    notify(success);
  } catch { notify('复制失败，请手动选中复制'); }
}
