import { Channel, invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import samples from './previewDevices.json';
import type { RemoteCursor } from './remoteCursor';
export type { RemoteCursor };

export type Chrome = 'windows' | 'linux';
export type Platform = 'windows' | 'linux_x11' | 'linux_wayland' | 'linux_headless';
export type MeshKind = 'tailscale' | 'zerotier' | 'netbird' | 'wireguard';
export type Eco = Record<MeshKind, boolean>;
export interface Prefs { hwcodec: boolean; yuv444: boolean; vdd: boolean }
export interface Device {
  id: string; name: string; os: string; osType: Chrome; code: string;
  status: 'online' | 'offline'; route: string; routeKind: 'p2p' | 'relay' | 'offline';
  latency: string; fps: string; spec: string; hasDesktop: boolean; hasSsh: boolean;
  source: 'local' | 'sample' | 'mesh' | 'server' | 'lan'; macAddress?: string;
  lanIps?: string[]; quicPort?: number;
}
export interface MeshStatus {
  easytierAvailable: boolean; easytierBinaryFound: boolean; peerCount: number; externalPeerCount: number;
  rttMs: number | null; mtu: number; natType: string; wireguardConfigured: boolean;
}
export interface NodeInfo {
  rttMs: number;
  info: { node_name: string; online_devices: number; active_relays: number; quic_relay_addr: string };
}
export interface Bootstrap {
  localDeviceCode: string; platform: Platform; devices: Device[];
  meshStatus: MeshStatus; ecoSwitches: Eco; prefs: Prefs; nodeInfo: NodeInfo | null;
  serverUrl: string | null; serverConfigured: boolean; accessKey?: string; apiToken?: string;
  hostEnabled: boolean; lockOnConnect: boolean; hostRunning: boolean; hostQuicPort: number | null;
  hostCertificateSha256: string | null;
  tempPassword?: string; hasFixedPassword: boolean; easytierReady: boolean; shareCode: string;
  lanPeerCount: number; publicRoom: PublicRoomState | null; defaultPublicRoomPeer: string;
  easytierNodePool: string[]; easytierPoolUrl: string | null; savedDevices?: SavedDeviceRecord[]; lastRoomEngine?: RoomMode | null;
}
export type RoomMode = 'auto' | 'easytier' | 'iroh' | 'iroh_ephemeral';
export interface PublicRoomState {
  shareCode: string; roomId: string; port: number; bootstrapPeer: string;
  engine: 'easytier' | 'iroh'; engineLabel: string; instantLink: string;
  peerLabel: string; rttMs: number | null; fallbackUsed: boolean;
}
export interface PoolPeerProbe { peer: string; available: boolean; rttMs: number | null }
export interface SavedDeviceRecord {
  id: string; name: string; os: string; osType: Chrome; targetInput: string;
  fallbackTargets?: string[];
  lastRouteLabel: string; lastBridgeMode: string; fingerprint?: string | null;
  hasDesktop: boolean; hasSsh: boolean; lastConnectedAt: number;
  macAddress?: string; wolBroadcast?: string; wolOverride?: boolean;
}
export interface WolStatus { sent: boolean; message: string }
export interface DiscoveredEasyTierNode {
  uri: string; label: string; protocol: string; relayCapable: boolean; source: string; rttMs: number;
}
export interface DiscoveryReport {
  nodes: DiscoveredEasyTierNode[]; scannedCount: number; sourcesQueried: number; sourcesSucceeded: number;
}
export interface FileTransferDirInfo {
  dir: string; isDefault: boolean; defaultDir: string;
  presets?: { label: string; dir: string; isDefault: boolean }[];
}
export interface LockState {
  locked: boolean; hasPin: boolean; autoLockMinutes: number;
}
export interface RemoteSessionLockStatus {
  activeSession: boolean;
  locked: boolean;
  mode: 'unlocked' | 'systemLock' | 'localFallback';
  reason: string | null;
}
export interface TunnelRuleInfo {
  id: string; localPort: number; targetHost: string; targetPort: number; active: boolean;
}
export interface Socks5Status {
  running: boolean; port: number; listenAddr: string;
}
export interface MeshEcosystemDiag {
  kind: MeshKind; installed: boolean; running: boolean; connected: boolean; enabled: boolean;
  selfIp: string | null; directAddress: string | null; broadcast: string | null;
  peerCount: number; mirynPeerCount: number; statusText: string; hint: string;
}
export const defaultEasyTierPeer = '';
export type BridgeMode = 'auto' | 'lan_direct' | 'ip_direct' | 'easytier_ephemeral' | 'easytier_public_room' | 'iroh_p2p' | MeshKind | 'server_relay' | 'tcp_relay_only';
type DirectTarget =
  | { kind: 'socket'; address: string; link: 'lan' | 'ip' | 'ipv6' | 'virtual_ip' | { mesh: string }; fingerprint: string }
  | { kind: 'wire_guard'; address: string; fingerprint: string }
  | { kind: 'iroh_room'; shareCode: string; fingerprint: string }
  | { kind: 'public_room'; shareCode: string; bootstrapPeer: string; fingerprint: string };
export interface BridgeOption {
  mode: BridgeMode; label: string; available: boolean; reason: string | null;
  recommended: boolean; targetAddrs: string[]; encryptedTunnel: boolean;
}
export interface BridgePreflight {
  targetDeviceId: string; targetName: string | null; targetDevice: Device | null;
  resolvedServerUrl: string; targetOnline: boolean; acceptsInteractiveApproval: boolean;
  hasTempPassword: boolean; options: BridgeOption[];
  directTarget: DirectTarget | null; fingerprint: string | null;
}
export type BridgeAuth = { authMode: 'password'; password: string } | { authMode: 'approval' };
export type BridgeConnectOptions = BridgeAuth & {
  bridgeMode: BridgeMode; targetServerUrl: string; targetAddrs: string[]; apiToken?: string; directTarget?: DirectTarget | null;
};
export interface IncomingConnection {
  requestId: string; callerDeviceId: string; callerName: string; routeLabel: string;
}

export function parseDeviceInput(input: string) {
  const [rawCode, ...nodes] = input.trim().split('@');
  const code = rawCode.trim().replace(/^MRN-/i, '');
  const id = code.replace(/[\s-]/g, '');
  const node = nodes[0]?.trim();
  if (!/^\d{9}$/.test(id) || nodes.length > 1 || (nodes.length && (!node || /\s/.test(node)))) return null;
  return { id, code: id.replace(/(\d{3})(?=\d)/g, '$1 '), node };
}

export function parseSmartTarget(text: string) {
  const input = text.trim();
  if (!/^miryn:\/\//i.test(input)) return parseBareTarget(input);
  try {
    const link = new URL(input);
    if (link.host.toLowerCase() !== 'connect' || !['', '/'].includes(link.pathname) || link.username ||
        link.password || link.hash || [...link.searchParams.keys()].some((key) => !['target', 'fp'].includes(key))) return null;
    const targets = link.searchParams.getAll('target');
    const fingerprints = link.searchParams.getAll('fp');
    if (targets.length !== 1 || fingerprints.length > 1 || (fingerprints.length && !/^[a-f\d]{12}$/i.test(fingerprints[0]))) return null;
    const parsed = parseBareTarget(targets[0].trim());
    return parsed ? { ...parsed, input, label: '即时链接', fingerprintHint: fingerprints[0]?.toUpperCase() } : null;
  } catch { return null; }
}

function parseBareTarget(text: string) {
  const input = text.trim();
  if (/^MRN-P2P-(?:[A-Z0-9_-]{8,16384}|[A-F0-9]{64}@(?:https?:\/\/)?[A-Z0-9._:-]{3,255}(?:\/[^\s]*)?)$/i.test(input)) {
    return { kind: 'iroh' as const, label: '免服 P2P', code: input, input };
  }
  const portValid = (port?: string) => !port || (Number(port) > 0 && Number(port) <= 65535);
  const room = /^MRN-ROOM-[A-Z\d]{6}-[A-Z\d]{8}(?::(\d+))?(?:@\S+)?$/i.exec(input);
  if (room && portValid(room[1])) return { kind: 'room' as const, label: '免服房间', code: input, input };
  const ipv4 = /^((?:\d{1,3}\.){3}\d{1,3})(?::(\d+))?$/.exec(input);
  if (ipv4 && portValid(ipv4[2])) {
    const parts = ipv4[1].split('.');
    if (parts.every((part) => (part === '0' || !part.startsWith('0')) && Number(part) <= 255)) {
      const [a, b] = parts.map(Number);
      const virtual = a === 100 && b >= 64 && b <= 127;
      const local = a === 10 || a === 127 || (a === 172 && b >= 16 && b <= 31) ||
        (a === 192 && b === 168) || (a === 169 && b === 254);
      const label = virtual ? '虚拟网 IP' : local ? '局域网直连' : 'IP 直连';
      return { kind: 'ip' as const, label, code: input, input };
    }
  }
  const bracketed = /^\[([0-9a-f:.]+)\]:(\d+)$/i.exec(input);
  const ipv6 = bracketed ? bracketed[1] : input;
  if (ipv6.includes(':') && /^[0-9a-f:.]+$/i.test(ipv6) && portValid(bracketed?.[2])) {
    try {
      new URL(`http://[${ipv6}]`);
      return { kind: 'ip' as const, label: 'IPv6 直连', code: input, input };
    } catch { /* Invalid IPv6 literal. */ }
  }
  const device = parseDeviceInput(input);
  if (!device) return null;
  return device.node
    ? { ...device, kind: 'cross' as const, label: '跨服桥接', code: `${device.code} @ ${device.node}`, input }
    : { ...device, kind: 'device' as const, label: '设备码', input };
}
export interface DesktopOptions { sharp444: boolean; vdd: boolean; privacy: boolean; hud: boolean; file: boolean }
export interface Telemetry {
  latency: { capture_ms: number; encode_ms: number; network_ms: number; decode_ms: number; total_ms: number };
  fps: number; chroma: string; vddActive: boolean; vddSimulated: boolean;
  codec: string; width: number; height: number; frameBytes: number; mock: boolean;
  route?: string | null;
}
export interface SshOutput { sessionId: string; data: number[] }
export interface SshExit { sessionId: string; exitCode: number | null }
export interface SshOpened { sessionId: string; route: string }
export interface FileProgress { transferId: string; sent: number; total: number }
export interface FileReceipt { ok: boolean; remotePath: string; sha256: string; bytes: number }
export interface DesktopEvent<T> { sessionId: string; deviceId: string; value: T }
export interface RemoteDisplay { index: number; name: string; width: number; height: number; primary: boolean }
export interface RemoteFileEntry { name: string; path: string; is_dir: boolean; size: number }
export interface AutostartStatus { supported: boolean; enabled: boolean; detail: string }
export interface AppVersionInfo {
  version: string;
  platform: string;
  arch: string;
  repoUrl: string;
  releasesUrl: string;
}
export interface UpdateCheckResult {
  currentVersion: string;
  latestVersion: string | null;
  hasUpdate: boolean;
  status: 'up_to_date' | 'update_available' | 'unavailable';
  message: string;
  releaseName: string | null;
  releaseNotes: string | null;
  releaseUrl: string;
  downloadUrl: string | null;
  publishedAt: string | null;
}
export type MouseButton = 'Left' | 'Right' | 'Middle' | 'Back' | 'Forward';
export type DesktopInput =
  | { MouseMove: { x: number; y: number; normalized: boolean } }
  | { MouseButton: { button: MouseButton; pressed: boolean } }
  | { MouseWheel: { dx: number; dy: number } }
  | { Key: { code: string; pressed: boolean; ctrl: boolean; alt: boolean; shift: boolean; meta: boolean } };

export const isAndroid = navigator.userAgent.includes("Android");
export const isNative = '__TAURI_INTERNALS__' in window;
export const defaultPrefs: Prefs = { hwcodec: true, yuv444: true, vdd: true };
export const previewMesh: MeshStatus = {
  easytierAvailable: true, easytierBinaryFound: true, peerCount: 4, rttMs: 12,
  externalPeerCount: 1, mtu: 1192, natType: 'Full Cone', wireguardConfigured: false,
};
const previewEco: Eco = { tailscale: true, zerotier: false, netbird: false, wireguard: false };
export const initialPreviewDevices = samples as Device[];
let previewDevices = initialPreviewDevices;
let previewPrefs = defaultPrefs;
let previewDesktop: { device: Device; options: DesktopOptions } | undefined;
let previewTempPassword = 'A7K9P2';
let previewRoom: PublicRoomState | null = null;
let previewNodePool: string[] = [];
let previewLock: { locked: boolean; pin: string | null; autoLockMinutes: number } = { locked: false, pin: null, autoLockMinutes: 5 };
let previewTunnels: TunnelRuleInfo[] = [];
let previewSocks5: Socks5Status = { running: false, port: 10808, listenAddr: '127.0.0.1:10808' };
let previewFixedPassword = '';
let previewSavedDevices: SavedDeviceRecord[] = [];
let previewLastRoomEngine: RoomMode | null = null;
const previewTerminal = new EventTarget();
const previewShells = new Map<string, { device: Device; line: string }>();

function previewOutput(sessionId: string, text: string) {
  const data = Array.from(new TextEncoder().encode(text));
  previewTerminal.dispatchEvent(new CustomEvent<SshOutput>('ssh-output', { detail: { sessionId, data } }));
}

function previewClose(sessionId: string) {
  if (previewShells.delete(sessionId)) {
    previewTerminal.dispatchEvent(new CustomEvent<SshExit>('ssh-exit', { detail: { sessionId, exitCode: 0 } }));
  }
}

function previewInput(sessionId: string, input: string) {
  const shell = previewShells.get(sessionId);
  if (!shell) return;
  const prompt = `root@${shell.device.name}:~# `;
  for (const char of input) {
    if (char === '\r') {
      const command = shell.line.trim();
      shell.line = '';
      if (command === 'exit') { previewClose(sessionId); break; }
      if (command === 'clear') { previewOutput(sessionId, '\x1b[2J\x1b[H' + prompt); continue; }
      const output: Record<string, string> = {
        help: 'Supported commands: help, ls, neofetch, ip a, top, clear, exit',
        ls: 'docker-compose.yml   miryn-agent/   scripts/   logs/   backups/   README.md',
        neofetch: `OS: ${shell.device.os}\r\nHost: ${shell.device.name}\r\nTunnel: EasyTier Userspace (--no-tun)`,
        'ip a': '1: lo: <LOOPBACK,UP> inet 127.0.0.1/8\r\n2: eth0: <BROADCAST,UP> inet 192.168.10.24/24',
        top: 'Tasks: 112 total, 1 running, 111 sleeping',
      };
      previewOutput(sessionId, '\r\n' + (command ? (output[command] ?? `sh: ${command}: command not found`) + '\r\n' : '') + prompt);
    } else if (char === '\x7f') {
      if (shell.line) {
        shell.line = shell.line.slice(0, -1);
        previewOutput(sessionId, '\b \b');
      }
    } else if (char >= ' ') {
      shell.line += char;
      previewOutput(sessionId, char);
    }
  }
}

function telemetry(device: Device, options: DesktopOptions): Telemetry {
  const network = device.latency === '9ms' ? 4.2 : parseFloat(device.latency) || 12;
  return {
    latency: { capture_ms: 1.4, encode_ms: 2.1, network_ms: network, decode_ms: 1.3, total_ms: 4.8 + network },
    fps: parseFloat(device.fps) || 60, chroma: options.sharp444 ? 'YUV 4:4:4' : 'YUV 4:2:0',
    vddActive: options.vdd, vddSimulated: true, codec: 'H.264', width: 1280, height: 720, frameBytes: 0, mock: true,
  };
}

function subscribe<T>(name: string, callback: (event: T) => void): Promise<() => void> {
  if (isNative) return listen<T>(name, (event) => callback(event.payload));
  const listener = (event: Event) => callback((event as CustomEvent<T>).detail);
  previewTerminal.addEventListener(name, listener);
  return Promise.resolve(() => previewTerminal.removeEventListener(name, listener));
}

export interface DesktopWindowSession {
  sessionId: string;
  device: Device;
  telemetry: Telemetry;
  options: DesktopOptions;
  viewOnly: boolean;
}
export interface DesktopInputDiagnostics {
  host?: {
    osLocked: boolean;
    sessionLocked: boolean;
    privacy: boolean;
    viewOnly: boolean;
    received: number;
    injected: number;
    blocked: number;
    failed: number;
  } | null;
  sentMoves: number;
  sentButtons: number;
  sentKeys: number;
  sentWheels: number;
  sendErrors: number;
  lastSendError: string | null;
  viewOnly: boolean;
}

export interface HostInputDiagnostics {
  sendInputFallbackMoves: number;
  receivedMoves: number;
  receivedButtons: number;
  receivedKeys: number;
  receivedWheels: number;
  blockedViewOnly: number;
  blockedPrivacy: number;
  blockedOsLock: number;
  blockedSessionLock: number;
  injectedOk: number;
  skippedLocked: number;
  injectedErr: number;
  lastError: string | null;
  processElevated: boolean;
}

export const bridge = {
  desktopInputDiagnostics: (deviceId: string, sessionId: string) =>
    invoke<DesktopInputDiagnostics>('get_desktop_input_diagnostics', { deviceId, sessionId }),
  desktopInputError: (callback: (event: DesktopEvent<string>) => void) => subscribe('desktop-input-error', callback),
  hostInputDiagnostics: () => invoke<HostInputDiagnostics>('get_host_input_diagnostics'),
  resetHostInputDiagnostics: () => invoke<HostInputDiagnostics>('reset_host_input_diagnostics'),
  restartAsAdministrator: () => invoke<void>('restart_as_administrator'),
  androidControlStatus: () => invoke<{ capture: boolean; accessibility: boolean }>('android_control_status'),
  androidControlChanged: (callback: () => void) => subscribe('android-control-changed', callback),
  androidCapture: (enabled: boolean) => invoke<void>('android_capture_permission', { enabled }),
  androidAccessibility: () => invoke<void>('android_accessibility_settings'),
  androidSystemBars: (dark: boolean) => invoke<void>('android_system_bars', { dark }),
  androidFullscreen: (enabled: boolean) => invoke<void>('android_fullscreen', { enabled }),
  androidOrientation: (mode: number) => invoke<void>('android_orientation', { mode }),

  async bootstrap(): Promise<Bootstrap> {
    if (isNative) return invoke('get_bootstrap_state');
    return { devices: previewDevices, localDeviceCode: 'MRN-842-910', platform: 'windows', meshStatus: previewMesh,
      ecoSwitches: { ...previewEco }, prefs: previewPrefs, nodeInfo: null, serverUrl: null,
      serverConfigured: false, accessKey: '', apiToken: '', hostEnabled: true, lockOnConnect: !isAndroid, hostRunning: true, hostQuicPort: 14435,
      tempPassword: previewTempPassword, hasFixedPassword: false, easytierReady: true, shareCode: '842 910 335',
      hostCertificateSha256: null, lanPeerCount: 0, publicRoom: previewRoom, defaultPublicRoomPeer: previewNodePool[0] ?? '', easytierNodePool: [...previewNodePool], easytierPoolUrl: null, savedDevices: [...previewSavedDevices], lastRoomEngine: previewLastRoomEngine };
  },
  setConnectionConfig(serverUrl: string, accessKey: string, apiToken: string): Promise<Bootstrap> {
    return invoke('set_connection_config', { serverUrl, accessKey, apiToken });
  },
  setHostEnabled(enabled: boolean): Promise<Bootstrap> { return invoke('set_host_enabled', { enabled }); },
  async setLockOnConnect(enabled: boolean): Promise<Bootstrap> {
    if (isNative) return invoke('set_lock_on_connect', { enabled });
    return { ...(await bridge.bootstrap()), lockOnConnect: enabled };
  },
  async getRemoteSessionLockStatus(): Promise<RemoteSessionLockStatus> {
    if (isNative) return invoke('get_remote_session_lock_status');
    return { activeSession: false, locked: false, mode: 'unlocked', reason: null };
  },
  async unlockRemoteSession(pin?: string): Promise<void> {
    if (isNative) return invoke('unlock_remote_session', { pin: pin ?? null });
  },
  async rejectRemoteSession(): Promise<void> {
    if (isNative) return invoke('reject_remote_session');
  },
  remoteSessionLockChanged: (callback: (status: RemoteSessionLockStatus) => void) => subscribe('remote-session-lock-changed', callback),
  async setFixedPassword(password: string): Promise<Bootstrap> {
    if (isNative) return invoke('set_fixed_password', { password });
    previewFixedPassword = password.trim();
    return bridge.bootstrap();
  },
  async removeSavedDevice(id: string): Promise<SavedDeviceRecord[]> {
    if (isNative) return invoke('remove_saved_device', { id });
    previewSavedDevices = previewSavedDevices.filter((item) => item.id !== id);
    return [...previewSavedDevices];
  },
  async setSavedDeviceMac(id: string, macAddress?: string, wolBroadcast?: string): Promise<SavedDeviceRecord[]> {
    return invoke('set_saved_device_mac', { id, macAddress: macAddress || null, wolBroadcast: wolBroadcast || null });
  },
  async sendWolManual(macAddress: string, broadcastAddr?: string): Promise<WolStatus> {
    return invoke('send_wol_manual', { macAddress, broadcastAddr: broadcastAddr || null });
  },
  async refreshTempPassword(): Promise<string> {
    if (isNative) return invoke('refresh_temp_password');
    const alphabet = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789';
    previewTempPassword = Array.from(crypto.getRandomValues(new Uint8Array(6)), (byte) => alphabet[byte & 31]).join('');
    return previewTempPassword;
  },
  async startPublicRoom(bootstrapPeer?: string, mode: RoomMode = 'auto', overridePool?: string[]): Promise<PublicRoomState> {
    if (isNative) return invoke('start_public_room', { bootstrapPeer, mode, overridePool });
    const pickedPeer = bootstrapPeer || overridePool?.[0] || previewNodePool[0] || '';
    const iroh = mode === 'iroh' || (mode === 'auto' && !pickedPeer);
    if (!iroh && !pickedPeer) throw Error('默认节点池为空，请先执行「自动优选」更新可用节点');
    const id = crypto.randomUUID().slice(0, 6).toUpperCase();
    const shareCode = iroh ? 'MRN-P2P-' + crypto.randomUUID() : 'MRN-ROOM-' + id + '-C4H8N6Q3@' + pickedPeer;
    previewRoom = {
      shareCode, roomId: id, port: 14435, bootstrapPeer: iroh ? '' : pickedPeer,
      engine: iroh ? 'iroh' : 'easytier', engineLabel: iroh ? 'iroh P2P 直连' : 'EasyTier 节点池',
      instantLink: 'miryn://connect?target=' + encodeURIComponent(shareCode),
      peerLabel: iroh ? '节点发现与全球中继' : pickedPeer,
      rttMs: iroh ? null : 18, fallbackUsed: mode === 'auto' && iroh,
    };
    previewLastRoomEngine = mode;
    return previewRoom;
  },
  rotatePublicRoom(): Promise<PublicRoomState> {
    return isNative ? invoke('rotate_public_room') : bridge.startPublicRoom(undefined, previewRoom?.engine ?? 'auto');
  },
  publicRoomChanged: (callback: (room: PublicRoomState | null) => void) => subscribe('public-room-changed', callback),
  async saveEasyTierPool(peers: string[], poolUrl?: string): Promise<void> {
    if (isNative) return invoke('save_easytier_pool', { peers, poolUrl });
    previewNodePool = [...peers];
  },
  testEasyTierPool(peers: string[], poolUrl?: string): Promise<PoolPeerProbe[]> {
    return invoke('test_easytier_pool', { peers, poolUrl });
  },
  async discoverEasyTierNodes(): Promise<DiscoveryReport> {
    if (isNative) return invoke('discover_easytier_nodes');
    await new Promise((resolve) => window.setTimeout(resolve, 650));
    return {
      scannedCount: 14,
      sourcesQueried: 2,
      sourcesSucceeded: 2,
      nodes: [
        { uri: 'tcp://et.sumnight.top:11010', label: '夏夜：上海BGP / 中转限速500kb', protocol: 'TCP', relayCapable: true, source: '社区监控', rttMs: 18 },
        { uri: 'tcp://et-cn-02.kivotos.online:11010', label: '电獭：杭州阿里云 / 限速中转', protocol: 'TCP', relayCapable: true, source: '社区监控', rttMs: 22 },
        { uri: 'tcp://183.230.36.171:11010', label: '重庆移动跨网专线 / 可中转', protocol: 'TCP', relayCapable: true, source: '社区监控', rttMs: 77 },
        { uri: 'txt://et.lctn.cc.cd', label: '社区动态 TXT 节点（可中转）', protocol: 'TXT', relayCapable: true, source: '社区动态源', rttMs: 85 },
        { uri: 'wss://et.chinokou.cn:443', label: 'ChinoKou：EdgeOne / 可中转', protocol: 'WSS', relayCapable: true, source: '社区监控', rttMs: 147 },
      ],
    };
  },
  probeMeshEcosystem(kind?: MeshKind): Promise<MeshEcosystemDiag[]> {
    return invoke('probe_mesh_ecosystem', { kind });
  },
  androidLaunchMeshApp(kind: MeshKind): Promise<void> {
    return invoke('android_launch_mesh_app', { kind });
  },
  pickWireGuardConf(): Promise<string | null> { return invoke('pick_wireguard_conf'); },
  validateWireGuard(confText: string): Promise<number> { return invoke('validate_wireguard_conf', { confText }); },
  instantLink: (callback: () => void) => subscribe('instant-link', callback),
  takeInstantLink: (): Promise<string | null> => invoke('take_instant_link'),
  async stopPublicRoom(): Promise<void> {
    if (isNative) return invoke('stop_public_room');
    previewRoom = null;
  },
  async bridgePreflight(targetInput: string, apiToken?: string, bootstrapPeer?: string, savedDeviceId?: string): Promise<BridgePreflight> {
    if (isNative) return invoke('bridge_preflight', { targetInput, apiToken, bootstrapPeer, savedDeviceId });
    const parsed = parseSmartTarget(targetInput);
    const targetDevice = previewDevices.find((device) => device.id === targetInput) ?? (parsed && {
      id: 'id' in parsed ? parsed.id : parsed.input, code: parsed.code, name: parsed.code, os: 'Windows', osType: 'windows' as const,
      status: 'online' as const, hasDesktop: true, hasSsh: true, source: 'sample' as const,
      latency: '12ms', route: 'LAN 直连', routeKind: 'p2p' as const, fps: '60 FPS', spec: '1080P',
    });
    if (!targetDevice) throw Error('未找到设备');
    const option = (mode: BridgeMode, label: string, reason: string | null = null): BridgeOption => ({
      mode, label, reason, available: reason === null, recommended: mode === 'auto', targetAddrs: [], encryptedTunnel: false,
    });
    const direct = parsed?.kind === 'room' || parsed?.kind === 'ip' || parsed?.kind === 'iroh';
    return {
      targetDeviceId: targetDevice.id, targetName: targetDevice.name, targetDevice,
      resolvedServerUrl: parsed && 'node' in parsed ? parsed.node ?? '' : '', targetOnline: targetDevice.status === 'online',
      acceptsInteractiveApproval: targetDevice.hasDesktop, hasTempPassword: true,
      directTarget: null, fingerprint: direct ? '80dc85aaf31c' : null,
      options: direct ? [option(parsed.kind === 'room' ? 'easytier_public_room' : parsed.kind === 'iroh' ? 'iroh_p2p' : 'ip_direct', parsed.label)] : [
        option('auto', '智能自动优选'), option('lan_direct', '局域网直连'),
        option('easytier_ephemeral', 'EasyTier 免驱临时桥接'),
        option('tailscale', 'Tailscale 虚拟网直连'), option('zerotier', 'ZeroTier 虚拟网直连', '双方未加入同一 ZeroTier 网络'),
        option('netbird', 'NetBird 虚拟网直连', '双方未加入同一 NetBird 网络'),
        option('wireguard', 'WireGuard 虚拟网直连', '双方未配置可匹配的 WireGuard 端点'),
        option('server_relay', '公网中继 · UDP / TCP 自动选择'),
        option('tcp_relay_only', '仅 TCP 中继'),
      ],
    };
  },
  pendingIncoming(): Promise<IncomingConnection[]> { return invoke('pending_incoming_connections'); },
  incomingRequest: (callback: (request: IncomingConnection) => void) => subscribe('incoming-connection-request', callback),
  incomingResolved: (callback: (requestId: string) => void) => subscribe('incoming-connection-resolved', callback),
  respondIncoming(requestId: string, accept: boolean): Promise<void> {
    return invoke('respond_incoming_connection', { requestId, accept });
  },
  importWireGuard(confText: string): Promise<number> { return invoke('import_wireguard_conf', { confText }); },
  async listDevices(): Promise<Device[]> {
    return isNative ? invoke('list_devices') : previewDevices;
  },
  async mesh(kind: MeshKind, enabled: boolean): Promise<Device[]> {
    if (isNative) return invoke('set_mesh_provider_enabled', { kind, enabled });
    previewEco[kind] = enabled;
    return previewDevices;
  },
  async preferences(prefs: Prefs): Promise<void> {
    if (isNative) return invoke('set_preferences', { prefs });
    previewPrefs = prefs;
  },
  async wake(device: Pick<Device, 'id' | 'name'>): Promise<WolStatus> {
    if (isNative) return invoke('send_wol', { deviceId: device.id });
    await new Promise((resolve) => window.setTimeout(resolve, 1650));
    previewDevices = previewDevices.map((item) => item.id === device.id
      ? { ...item, status: 'online', routeKind: 'p2p', route: 'P2P 直连', latency: '11ms', spec: '2K 60Hz · QSV' }
      : item);
    return { sent: true, message: `${device.name} 已唤醒上线 · P2P 直连 11ms` };
  },
  async startDesktop(sessionId: string, device: Device, options: DesktopOptions, bridgeOptions?: BridgeConnectOptions, viewOnly = false): Promise<Telemetry> {
    if (isNative) return invoke('start_desktop_session', { sessionId, deviceId: device.id, sharp444: options.sharp444, vdd: options.vdd, bridgeOptions, viewOnly });
    previewDesktop = { device, options };
    return telemetry(device, options);
  },
  async desktopOptions(options: DesktopOptions): Promise<Telemetry> {
    if (isNative) return invoke('update_desktop_options', { sharp444: options.sharp444, vdd: options.vdd, privacyCurtain: options.privacy });
    if (!previewDesktop) throw Error('桌面会话未启动');
    previewDesktop.options = options;
    return telemetry(previewDesktop.device, options);
  },
  async desktopTelemetry(): Promise<Telemetry> {
    if (isNative) return invoke('get_desktop_telemetry');
    if (!previewDesktop) throw Error('桌面会话未启动');
    return telemetry(previewDesktop.device, previewDesktop.options);
  },
  desktopFrame(deviceId: string, sessionId?: string): Promise<ArrayBuffer> {
    return invoke('get_desktop_frame', { deviceId, sessionId });
  },
  async subscribeDesktopFrames(deviceId: string, onFrame: (buffer: ArrayBuffer) => void, freshOnly = false): Promise<() => void> {
    if (!isNative) return () => {};
    let active = true;
    const channel = new Channel<ArrayBuffer>();
    channel.onmessage = (payload) => {
      if (!active) return;
      if (payload instanceof ArrayBuffer) {
        onFrame(payload);
      } else if (ArrayBuffer.isView(payload)) {
        const view = payload as Uint8Array;
        onFrame(view.buffer.slice(view.byteOffset, view.byteOffset + view.byteLength) as ArrayBuffer);
      }
    };
    await invoke('subscribe_desktop_frames', { deviceId, onFrame: channel, freshOnly });
    return () => {
      active = false;
      void invoke('unsubscribe_desktop_frames', { channelId: channel.id }).catch(() => {});
    };
  },
  async setDesktopCodec(deviceId: string, preferH264: boolean, targetFps: number, viewport?: [number, number]): Promise<void> {
    if (isNative) return invoke('set_desktop_codec', { deviceId, preferH264, targetFps, viewport });
  },
  async requestDesktopKeyframe(deviceId: string): Promise<void> {
    if (isNative) return invoke('request_desktop_keyframe', { deviceId });
  },
  frameReady: (callback: (event: DesktopEvent<Telemetry>) => void) => subscribe('desktop-frame-ready', callback),
  desktopSwitching: (callback: (event: DesktopEvent<boolean>) => void) => subscribe('desktop-switching', callback),
  desktopEnded: (callback: (event: DesktopEvent<string>) => void) => subscribe('desktop-session-ended', callback),
  remoteClipboard: (callback: (event: DesktopEvent<string>) => void) => subscribe('remote-clipboard', callback),
  remoteCursor: (callback: (event: DesktopEvent<RemoteCursor>) => void) => subscribe('remote-cursor', callback),
  remoteDisplays: (callback: (event: DesktopEvent<RemoteDisplay[]>) => void) => subscribe('remote-displays', callback),
  getDisplays(deviceId: string): Promise<RemoteDisplay[]> { return invoke('get_remote_displays', { deviceId }); },
  selectDisplay(deviceId: string, index: number): Promise<void> { return invoke('select_remote_display', { deviceId, index }); },
  sendClipboard(deviceId: string, text: string): Promise<void> { return invoke('send_remote_clipboard', { deviceId, text }); },
  readClipboard(): Promise<string | null> { return invoke('read_local_clipboard'); },
  writeClipboard(text: string): Promise<void> { return invoke('write_local_clipboard', { text }); },
  async fullscreen(enabled: boolean): Promise<void> {
    if (isNative) return invoke('window_fullscreen', { enabled });
  },
  async desktopInput(event: DesktopInput, deviceId: string): Promise<void> {
    if (isNative) return invoke('send_desktop_input', { event, deviceId });
  },
  lockChanged: (callback: (state: LockState) => void) => subscribe('app-lock-changed', callback),
  async getLockState(): Promise<LockState> {
    if (isNative) return invoke('get_lock_state');
    return { locked: previewLock.locked, hasPin: previewLock.pin !== null, autoLockMinutes: previewLock.autoLockMinutes };
  },
  async lockApp(): Promise<LockState> {
    if (isNative) return invoke('lock_app');
    if (!previewLock.pin) throw Error('请先设置安全锁 PIN');
    previewLock.locked = true;
    return { locked: true, hasPin: true, autoLockMinutes: previewLock.autoLockMinutes };
  },
  async unlockApp(pin: string): Promise<boolean> {
    if (isNative) return invoke('unlock_app', { pin });
    if (previewLock.pin === pin) { previewLock.locked = false; return true; }
    return false;
  },
  async setLockPin(pin: string, currentPin?: string, autoLockMinutes?: number): Promise<LockState> {
    if (isNative) return invoke('set_lock_pin', { pin, currentPin, autoLockMinutes });
    if (pin.length < 4 || pin.length > 16) throw Error('PIN 长度需为 4~16 位');
    if (previewLock.pin && previewLock.pin !== currentPin) throw Error('当前 PIN 不正确');
    previewLock.pin = pin;
    if (typeof autoLockMinutes === 'number') previewLock.autoLockMinutes = autoLockMinutes;
    return { locked: previewLock.locked, hasPin: true, autoLockMinutes: previewLock.autoLockMinutes };
  },
  async clearLockPin(pin: string): Promise<LockState> {
    if (isNative) return invoke('clear_lock_pin', { pin });
    if (previewLock.pin !== pin) throw Error('当前 PIN 不正确');
    previewLock.pin = null;
    previewLock.locked = false;
    return { locked: false, hasPin: false, autoLockMinutes: previewLock.autoLockMinutes };
  },
  async setAutoLockMinutes(minutes: number): Promise<LockState> {
    if (isNative) return invoke('set_auto_lock_minutes', { minutes });
    previewLock.autoLockMinutes = minutes;
    return { locked: previewLock.locked, hasPin: previewLock.pin !== null, autoLockMinutes: previewLock.autoLockMinutes };
  },
  async listTunnelRules(): Promise<TunnelRuleInfo[]> {
    return isNative ? invoke('list_tunnel_rules') : [...previewTunnels];
  },
  async addTunnelRule(localPort: number, targetHost: string, targetPort: number): Promise<TunnelRuleInfo> {
    if (isNative) return invoke('add_tunnel_rule', { localPort, targetHost, targetPort });
    const rule: TunnelRuleInfo = { id: crypto.randomUUID().slice(0, 8), localPort, targetHost, targetPort, active: true };
    previewTunnels = [...previewTunnels, rule];
    return rule;
  },
  async removeTunnelRule(id: string): Promise<TunnelRuleInfo[]> {
    if (isNative) return invoke('remove_tunnel_rule', { id });
    previewTunnels = previewTunnels.filter((r) => r.id !== id);
    return [...previewTunnels];
  },
  async getSocks5Status(): Promise<Socks5Status> {
    return isNative ? invoke('get_socks5_status') : { ...previewSocks5 };
  },
  async startSocks5Proxy(port: number): Promise<Socks5Status> {
    if (isNative) return invoke('start_socks5_proxy', { port });
    previewSocks5 = { running: true, port, listenAddr: `127.0.0.1:${port}` };
    return { ...previewSocks5 };
  },
  async stopSocks5Proxy(): Promise<Socks5Status> {
    if (isNative) return invoke('stop_socks5_proxy');
    previewSocks5 = { ...previewSocks5, running: false };
    return { ...previewSocks5 };
  },
  async openPipWindow(deviceId: string): Promise<void> {
    if (isNative) return invoke('open_pip_window', { deviceId });
  },
  async closePipWindow(): Promise<void> {
    if (isNative) return invoke('close_pip_window');
  },
  async openDesktopWindow(session: DesktopWindowSession): Promise<void> {
    if (isNative) return invoke('open_desktop_window', { session });
  },
  async closeDesktopWindow(): Promise<void> {
    if (isNative) return invoke('close_desktop_window');
  },
  async focusDesktopWindow(): Promise<void> {
    if (isNative) return invoke('focus_desktop_window');
  },
  async focusMainWindow(): Promise<void> {
    if (isNative) return invoke('focus_main_window');
  },
  async getDesktopWindowSession(): Promise<DesktopWindowSession | null> {
    if (isNative) return invoke('get_desktop_window_session');
    return null;
  },
  desktopWindowSessionChanged: (callback: (session: DesktopWindowSession) => void) =>
    subscribe('desktop-window-session-changed', callback),
  desktopWindowClosed: (callback: (sessionId: string) => void) =>
    subscribe('desktop-window-closed', callback),
  async setAudioEnabled(deviceId: string, enabled: boolean): Promise<boolean> {
    if (isNative) return invoke('set_audio_enabled', { deviceId, enabled });
    return enabled;
  },
  async setMicEnabled(deviceId: string, enabled: boolean): Promise<boolean> {
    if (isNative) return invoke('set_mic_enabled', { deviceId, enabled });
    return enabled;
  },
  async setVirtualResolution(deviceId: string, width: number, height: number, refreshHz = 60): Promise<void> {
    if (isNative) return invoke('set_virtual_resolution', { deviceId, width, height, refreshHz });
  },
  async clearVirtualResolution(deviceId: string): Promise<void> {
    if (isNative) return invoke('clear_virtual_resolution', { deviceId });
  },
  async enableWirelessDisplay(deviceId: string, width: number, height: number, refreshHz = 60): Promise<RemoteDisplay> {
    if (isNative) return invoke('enable_wireless_display', { deviceId, width, height, refreshHz });
    return { index: 99, name: `Miryn 无线副屏 (${width}×${height})`, width, height, primary: false };
  },
  async disableWirelessDisplay(deviceId: string): Promise<void> {
    if (isNative) return invoke('disable_wireless_display', { deviceId });
  },
  fileTransfer(deviceId: string, fileName: string, bytesBase64: string, transferId: string): Promise<FileReceipt> {
    return invoke('send_file_transfer', { deviceId, fileName, bytesBase64, transferId });
  },
  pickUploads(): Promise<string[]> { return invoke('pick_upload_files'); },
  cancelFileTransfer(transferId: string): Promise<boolean> { return invoke('cancel_file_transfer', { transferId }); },
  pickUpload(): Promise<string | null> { return invoke('pick_upload_file'); },
  discardUpload(path: string): Promise<void> { return invoke('discard_upload_file', { path }); },
  async getFileTransferDir(): Promise<FileTransferDirInfo> {
    if (isNative) return invoke('get_file_transfer_dir');
    return { dir: 'Downloads/Miryn', isDefault: true, defaultDir: 'Downloads/Miryn' };
  },
  async setFileTransferDir(dir: string | null): Promise<FileTransferDirInfo> {
    if (isNative) return invoke('set_file_transfer_dir', { dir });
    return { dir: dir || 'Downloads/Miryn', isDefault: !dir, defaultDir: 'Downloads/Miryn' };
  },
  async pickFileTransferDir(): Promise<FileTransferDirInfo | null> {
    if (isNative) return invoke('pick_file_transfer_dir');
    return null;
  },
  async openFileTransferDir(): Promise<string> {
    if (isNative) return invoke('open_file_transfer_dir');
    return 'Downloads/Miryn';
  },
  async getAppVersionInfo(): Promise<AppVersionInfo> {
    if (isNative) return invoke('get_app_version_info');
    return {
      version: '1.1.0',
      platform: isAndroid ? 'Android' : 'Windows',
      arch: isAndroid ? 'aarch64' : 'x86_64',
      repoUrl: 'https://github.com/HlONGlin/Miryn',
      releasesUrl: 'https://github.com/HlONGlin/Miryn/releases',
    };
  },
  async getAutostartStatus(): Promise<AutostartStatus> {
    if (isNative) return invoke('get_autostart_status');
    return {
      supported: !isAndroid,
      enabled: false,
      detail: isAndroid
        ? '当前平台请在系统应用设置中管理自启动与后台保活'
        : '开启后开机自动静默启动到系统托盘，随时准备接收远程连接',
    };
  },
  async setAutostartEnabled(enabled: boolean): Promise<AutostartStatus> {
    if (isNative) return invoke('set_autostart_enabled', { enabled });
    return {
      supported: !isAndroid,
      enabled,
      detail: enabled
        ? '已写入当前用户开机启动项，开机后将静默驻留系统托盘'
        : '开启后开机自动静默启动到系统托盘，随时准备接收远程连接',
    };
  },
  async checkAppUpdate(): Promise<UpdateCheckResult> {
    if (isNative) return invoke('check_app_update');
    return {
      currentVersion: '1.1.0',
      latestVersion: '1.1.0',
      hasUpdate: false,
      status: 'up_to_date',
      message: '当前已是最新版本（v1.1.0）',
      releaseName: null,
      releaseNotes: null,
      releaseUrl: 'https://github.com/HlONGlin/Miryn/releases',
      downloadUrl: null,
      publishedAt: null,
    };
  },
  async openExternalUrl(url: string): Promise<void> {
    if (isNative) {
      if (isAndroid) {
        window.open(url, '_blank', 'noopener,noreferrer');
      }
      return invoke('open_external_url', { url });
    }
    window.open(url, '_blank', 'noopener,noreferrer');
  },
  fileFromDisk(deviceId: string, localPath: string, transferId: string): Promise<FileReceipt> {
    return invoke('send_file_from_disk', { deviceId, localPath, transferId });
  },
  listRemoteFiles(deviceId: string, dir: string | null): Promise<RemoteFileEntry[]> {
    return invoke('list_remote_files', { deviceId, dir });
  },
  downloadFile(deviceId: string, remotePath: string, fileName: string, transferId: string): Promise<FileReceipt> {
    return invoke('download_remote_file', { deviceId, remotePath, fileName, transferId });
  },
  fileProgress: (callback: (event: FileProgress) => void, disk: boolean) => subscribe(disk ? 'file-transfer-progress' : 'file-progress', callback),
  droppedFiles(callback: (paths: string[], position: { x: number; y: number }) => void): Promise<() => void> {
    return getCurrentWebview().onDragDropEvent(({ payload }) => {
      if (payload.type === 'drop') callback(payload.paths, payload.position);
    });
  },
  async stopDesktop(): Promise<void> {
    if (isNative) return invoke('stop_desktop_session');
    previewDesktop = undefined;
  },
  async sshOpen(device: Device, cols: number, rows: number, bridgeOptions?: BridgeConnectOptions): Promise<SshOpened> {
    if (isNative) return invoke('ssh_open', { deviceId: device.id, cols, rows, bridgeOptions });
    const id = crypto.randomUUID();
    previewShells.set(id, { device, line: '' });
    previewOutput(id, `Connected to ${device.name} [${device.os}]\r\nTunnel: EasyTier Userspace --no-tun (${device.route} · ${device.latency})\r\nType 'help' to list available commands.\r\n\r\nroot@${device.name}:~# `);
    return { sessionId: id, route: 'EasyTier Userspace --no-tun' };
  },
  async sshWrite(sessionId: string, data: string): Promise<void> {
    if (isNative) return invoke('ssh_write', { sessionId, data });
    previewInput(sessionId, data);
  },
  async sshResize(sessionId: string, cols: number, rows: number): Promise<void> {
    if (isNative) return invoke('ssh_resize', { sessionId, cols, rows });
  },
  async sshClose(sessionId: string): Promise<void> {
    if (isNative) return invoke('ssh_close', { sessionId });
    previewClose(sessionId);
  },
  sshOutput: (callback: (event: SshOutput) => void) => subscribe('ssh-output', callback),
  sshExit: (callback: (event: SshExit) => void) => subscribe('ssh-exit', callback),
  async window(action: 'minimize' | 'toggle_maximize' | 'close'): Promise<void> {
    if (isNative) return invoke(`window_${action}`);
  },
};

export const errorText = (error: unknown) => error instanceof Error ? error.message : String(error);
