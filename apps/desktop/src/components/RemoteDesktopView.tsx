import { ChevronDown, ChevronUp, CircleDot, Lock } from 'lucide-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { bridge, errorText, isAndroid, isNative, type DesktopInputDiagnostics, type Device, type RemoteDisplay, type Telemetry } from '../lib/tauriBridge';
import { useMobileDesktopInput, type TouchMode } from '../lib/useMobileDesktopInput';
import { CompactDesktopControls, MobileDesktopControls } from './MobileDesktopControls';
import { useRemoteInput } from '../lib/useRemoteInput';
import { formatRemoteCursorCss } from '../lib/remoteCursor';
import { CanvasVideoRenderer, shouldRecoverVideo, supportsWebCodecsH264 } from '../lib/videoRenderer';
import { useMirynStore } from '../stores/useMirynStore';
import { FileTransferPopover } from './FileTransferPopover';
import { FloatingControlOrb, loadToolbarMode, saveToolbarMode, type ToolbarMode } from './FloatingControlOrb';
import { MacroKeyboardSidebar } from './MacroKeyboardSidebar';

const ms = (value: number) => `${value.toFixed(1)} ms`;

type Zoom = 'fit' | 'actual' | 'fullscreen';

function EditorCode({ windows }: { windows: boolean }) {
  const keyword = { color: '#38BDF8' };
  const call = { color: '#A78BFA' };
  return <div className="mock-editor-code mono" id="rd-editor-code">
    <span style={{ color: '#6B7280' }}>{windows ? '// Windows DXGI Desktop Duplication -> Zero-Copy NVENC' : '// Linux PipeWire / XShm -> VA-API Hardware Pipeline'}</span>{'\n'}
    <span style={keyword}>pub async fn</span> <span style={call}>{windows ? 'stream_dxgi_frame' : 'stream_linux_frame'}</span>{'(peer: &MeshPeer) -> Result<()> {\n'}
    {'    '}<span style={keyword}>let</span>{windows ? ' surface = dxgi.' : ' dmabuf = portal.'}<span style={call}>{windows ? 'acquire_gpu_texture' : 'next_pipewire_frame'}</span>{windows ? '(vdd_sync: ' : '().'}{windows ? <span style={{ color: '#34D399' }}>true</span> : <span style={keyword}>await</span>}{windows ? ')?;\n' : '?;\n'}
    {'    '}<span style={keyword}>let</span>{windows ? ' frame = nvenc.' : ' frame = vaapi.'}<span style={call}>{windows ? 'encode_zero_copy' : 'encode_hevc'}</span>{windows ? '(surface, Chroma::Yuv444)?;\n' : '(dmabuf, Chroma::Yuv444)?;\n'}
    {'    peer.'}<span style={call}>send_quic_datagram</span>{'(frame, Mtu::Fixed('}<span style={{ color: '#F59E0B' }}>1200</span>{')).'}<span style={keyword}>await</span>{'?;\n    Ok(())\n}'}
  </div>;
}

export function RemoteDesktopView({ device, telemetry: initialTelemetry, viewOnly = false }: { device: Device; telemetry: Telemetry; viewOnly?: boolean }) {
  const { rdOpts: opts, toggleDesktopOption, disconnect, notify, keyboardLocked, optionsPending } = useMirynStore();
  const [frameStats, setFrameStats] = useState<{ telemetry: Telemetry; decodeMs: number; drawMs: number; drawnFps: number }>();
  const [foreground, setForeground] = useState(!document.hidden);
  const [touchMode, setTouchMode] = useState<TouchMode>('trackpad');
  const [localReadOnly, setLocalReadOnly] = useState(false);
  const [remoteBlackout, setRemoteBlackout] = useState(initialTelemetry.codec === '—');
  const prevBlackout = useRef(remoteBlackout);
  const relay = initialTelemetry.route === '公网中继' || initialTelemetry.route === 'TCP 中继';
  const [waitingForVideo, setWaitingForVideo] = useState(relay);
  const [compatibility, setCompatibility] = useState(false);
  const [retry, setRetry] = useState(0);
  const sessionId = useMirynStore(state => state.activeSession?.sessionId);
  const [switching, setSwitching] = useState(false);
  const inputBlocked = switching || viewOnly || localReadOnly || opts.privacy || remoteBlackout || waitingForVideo;
  const [zoom, setZoom] = useState<Zoom>('fit');
  const [clipboard, setClipboard] = useState(false);
  const [remoteCursor, setRemoteCursor] = useState('default');
  const syncClipboardNowRef = useRef<(() => Promise<void>) | undefined>(undefined);
  const [displays, setDisplays] = useState<RemoteDisplay[]>([]);
  const [selectedDisplay, setSelectedDisplay] = useState<number>();
  const [macroOpen, setMacroOpen] = useState(false);
  const [audioOn, setAudioOn] = useState(!relay);
  const [micOn, setMicOn] = useState(false);
  const [superRes, setSuperRes] = useState('native');
  const [targetFps, setTargetFps] = useState(120);
  const [preferH264, setPreferH264] = useState(() => useMirynStore.getState().prefs.hwcodec && supportsWebCodecsH264());
  const [viewport, setViewport] = useState<[number, number]>();
  const lastPreference = useRef('');
  const [wirelessDisplay, setWirelessDisplay] = useState<RemoteDisplay | null>(null);
  const [toolbarMode, setToolbarMode] = useState<ToolbarMode>(() => loadToolbarMode());
  const setToolbarModePersisted = useCallback((mode: ToolbarMode) => {
    setToolbarMode(mode);
    saveToolbarMode(mode);
  }, []);
  const [toolbarCollapsed, setToolbarCollapsed] = useState<boolean>(() => {
    try {
      return window.localStorage.getItem('miryn.rd.toolbarCollapsed') === '1';
    } catch {
      return false;
    }
  });
  const setToolbarCollapsedPersisted = useCallback((collapsed: boolean) => {
    setToolbarCollapsed(collapsed);
    try {
      window.localStorage.setItem('miryn.rd.toolbarCollapsed', collapsed ? '1' : '0');
    } catch {
      // Ignore storage quota or privacy-mode errors.
    }
  }, []);
  const remote = isNative && device.source !== 'local' && device.source !== 'sample';
  useEffect(() => {
    if (!remote || !relay || !sessionId) return;
    let active = true;
    const listener = bridge.desktopSwitching(event => {
      if (!active || event.sessionId !== sessionId || event.deviceId !== device.id) return;
      setSwitching(event.value);
      setWaitingForVideo(true);
      if (!event.value) {
        setMicOn(false);
        setSelectedDisplay(undefined);
        setSuperRes('native');
        setWirelessDisplay(null);
        setRemoteCursor('default');
        setRetry(n => n + 1);
      }
    });
    return () => { active = false; void listener.then(stop => stop()); };
  }, [device.id, remote, relay, sessionId]);

  const stats = useInputStats(device.id, remote && (relay || opts.hud));
  const host = stats?.host;
  const protectedDesktop = !!(host?.osLocked || host?.sessionLocked || host?.privacy);
  const protectedRef = useRef(false);
  protectedRef.current = protectedDesktop;
  const recoverVideo = useCallback(() => {
    if (protectedRef.current || opts.privacy) return;
    setWaitingForVideo(true);
    setPreferH264(false);
    setTargetFps(15);
    setCompatibility(true);
    setRetry(n => n + 1);
  }, [opts.privacy]);
  const inputHealth = useRef({ sessionId, failed: 0, injected: 0, warned: false });
  useEffect(() => {
    if (!host) return;
    const prev = inputHealth.current;
    if (prev.sessionId !== sessionId || host.failed < prev.failed) {
      inputHealth.current = { sessionId, failed: host.failed, injected: host.injected, warned: false };
      return;
    }
    if (host.failed > prev.failed) {
      if (!prev.warned) notify('被控端输入失败，请查看被控端设置中的远控输入诊断');
      prev.warned = true;
    } else if (host.injected > prev.injected) {
      prev.warned = false;
    }
    prev.failed = host.failed;
    prev.injected = host.injected;
  }, [host, sessionId, notify]);
  const unlock = useCallback(() => useMirynStore.setState({ keyboardLocked: false }), []);
  const handleInputError = useCallback((error: unknown) => {
    notify(`输入事件处理失败：${errorText(error)}`);
  }, [notify]);
  const handleBeforePaste = useCallback(async () => {
    await syncClipboardNowRef.current?.();
  }, []);
  const input = useRemoteInput(device.id, remote && !inputBlocked, keyboardLocked && !inputBlocked, unlock, handleInputError, handleBeforePaste);
  const touch = useMobileDesktopInput(device.id, remote && !inputBlocked && (!isAndroid || foreground), touchMode, handleInputError);
  const canvas = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    if (prevBlackout.current && !remoteBlackout && !opts.privacy && remote) {
      notify('远端画面已恢复');
    }
    prevBlackout.current = remoteBlackout;
    if (remote && !inputBlocked && !remoteBlackout && !isAndroid) {
      canvas.current?.focus({ preventScroll: true });
    }
  }, [remote, inputBlocked, remoteBlackout, opts.privacy, notify]);
  const telemetry = frameStats?.telemetry ?? initialTelemetry;
  const decodeMs = frameStats?.decodeMs ?? 0;
  const drawMs = frameStats?.drawMs ?? 0;
  const fileName = device.osType === 'windows' ? 'capture_dxgi.rs' : 'capture_pipewire.rs';

  useEffect(() => {
    if (!isAndroid) return;
    const update = () => setForeground(!document.hidden);
    document.addEventListener('visibilitychange', update);
    return () => document.removeEventListener('visibilitychange', update);
  }, []);

  useEffect(() => {
    if (!remote || switching) return;
    const preference = JSON.stringify([device.id, sessionId, preferH264, targetFps, retry, viewport]);
    if (lastPreference.current === preference) return;
    lastPreference.current = preference;
    void bridge.setDesktopCodec(device.id, preferH264, targetFps, viewport).catch((error) => {
      if (lastPreference.current === preference) {
        lastPreference.current = '';
        notify(errorText(error));
      }
    });
  }, [device.id, sessionId, remote, preferH264, targetFps, notify, retry, viewport, switching]);

  useEffect(() => {
    const target = canvas.current;
    if (!target) return;
    const context = target.getContext('2d', { alpha: false });
    if (!context) return;
    if (opts.privacy) {
      context.clearRect(0, 0, target.width, target.height);
      return;
    }
    if (switching || (isAndroid && !foreground)) return;
    let active = true;
    let disposeChannel: (() => void) | undefined;
    let disposeTelemetry: (() => void) | undefined;
    let latest: Telemetry | undefined;
    let lastStats = -Infinity;
    let lastError: string | undefined;
    let lastPacket = performance.now();
    let lastDraw = lastPacket;
    let hasDrawn = false;
    let lastSilentKeyReq = -Infinity;
    let subscribing = false;
    let lastAttempt = -Infinity;
    const draws: number[] = [];
    const drawnFps = (now: number) => {
      while (draws.length && draws[0] <= now - 1000) draws.shift();
      return draws.length;
    };

    const renderer = new CanvasVideoRenderer(target, context, {
      onFallback: () => {
        if (active && remote) {
          setPreferH264(false);
          notify('视频解码未恢复，已切换到 JPEG');
        }
      },
      onDecoded: (decodeMs, _width, _height, drawMs) => {
        const now = performance.now();
        hasDrawn = true;
        lastDraw = now;
        setWaitingForVideo(false);
        draws.push(now);
        drawnFps(now);
        if (latest && now - lastStats >= 200) {
          lastStats = now;
          setFrameStats({ telemetry: latest, decodeMs, drawMs, drawnFps: draws.length });
        }
      },
      onNeedKeyframe: () => {
        if (active && remote) void bridge.requestDesktopKeyframe(device.id).catch(() => {});
      },
      onError: (message) => {
        if (active && lastError !== message && !useMirynStore.getState().sessionPending) notify(message);
        lastError = message;
      },
      onBlackoutChange: (blackout) => {
        if (active) {
          setRemoteBlackout(blackout);
          if (blackout) setWaitingForVideo(false);
        }
      },
    });

    async function subscribe() {
      if (!active || subscribing) return;
      subscribing = true;
      lastAttempt = performance.now();
      try {
        const stop = await bridge.subscribeDesktopFrames(device.id, (buffer) => {
          if (!active) return;
          lastPacket = performance.now();
          renderer.pushFrame(buffer);
        }, device.osType === 'windows');
        if (!active) { stop(); return; }
        disposeChannel?.();
        disposeChannel = stop;
        if (remote) void bridge.requestDesktopKeyframe(device.id).catch(() => {});
      } catch (error) {
        if (active && lastError !== errorText(error)) notify(errorText(error));
        lastError = errorText(error);
      } finally {
        subscribing = false;
      }
    }
    let poll: number | undefined;
    async function pull() {
      if (!active || !sessionId) return;
      try {
        if (!document.hidden) {
          const buffer = await bridge.desktopFrame(device.id, sessionId);
          if (active) {
            lastPacket = performance.now();
            renderer.pushFrame(buffer);
          }
        }
      } catch (error) {
        if (active && lastError !== errorText(error)) notify(errorText(error));
        lastError = errorText(error);
      } finally {
        if (active) poll = window.setTimeout(() => void pull(), document.hidden ? 500 : 100);
      }
    }
    if (compatibility) {
      void bridge.requestDesktopKeyframe(device.id).catch(() => {});
      void pull();
    } else {
      void subscribe();
    }
    const resumeTiming = () => {
      if (document.hidden) return;
      const now = performance.now();
      lastDraw = now;
      lastPacket = now;
      renderer.resetProgress(now);
      if (hasDrawn && remote) void bridge.requestDesktopKeyframe(device.id).catch(() => {});
    };
    document.addEventListener('visibilitychange', resumeTiming);
    window.addEventListener('focus', resumeTiming);
    const watchdog = remote ? window.setInterval(() => {
      if (document.hidden) return;
      const now = performance.now();
      renderer.checkProgress(now);
      if (device.osType !== 'windows') return;
      if (hasDrawn && now - lastDraw >= 1800 && now - lastSilentKeyReq >= 1800) {
        lastSilentKeyReq = now;
        void bridge.requestDesktopKeyframe(device.id).catch(() => {});
      }
      if (shouldRecoverVideo(now - lastDraw, protectedRef.current, compatibility, hasDrawn)) {
        recoverVideo();
        return;
      }
      if (now - lastDraw > (hasDrawn ? 6500 : 3000)) setWaitingForVideo(true);
      if (!compatibility && now - lastPacket > 4500 && now - lastAttempt > 4500) void subscribe();
    }, 500) : undefined;

    void bridge.frameReady(({ sessionId, deviceId, value }) => {
      if (sessionId !== useMirynStore.getState().activeSession?.sessionId) return;
      if (active && deviceId === device.id) {
        latest = value;
        const now = performance.now();
        if (now - lastStats >= 250) {
          lastStats = now;
          const fps = drawnFps(now);
          setFrameStats((prev) => ({ telemetry: value, decodeMs: prev?.decodeMs ?? 0, drawMs: prev?.drawMs ?? 0, drawnFps: fps }));
        }
      }
    }).then((stop) => {
      if (!active) { stop(); return; }
      disposeTelemetry = stop;
    }).catch((error) => { if (active) notify(errorText(error)); });

    return () => {
      active = false;
      document.removeEventListener('visibilitychange', resumeTiming);
      window.removeEventListener('focus', resumeTiming);
      window.clearTimeout(poll);
      window.clearInterval(watchdog);
      disposeChannel?.();
      disposeTelemetry?.();
      renderer.dispose();
    };
  }, [device.id, device.osType, opts.privacy, notify, remote, foreground, sessionId, compatibility, recoverVideo, retry, switching]);

  useEffect(() => {
    const target = canvas.current;
    if (!target) return;
    const area = target.parentElement;
    if (!area) return;
    let timer = 0;
    const update = () => {
      const ratio = window.devicePixelRatio || 1;
      target.style.setProperty('--pixel-ratio', String(ratio));
      window.clearTimeout(timer);
      if (!remote || device.osType !== 'windows') return;
      timer = window.setTimeout(() => {
        if (!area.clientWidth || !area.clientHeight) return;
        const pixels = (size: number) => Math.min(8192, Math.max(320, Math.round(size * ratio)));
        const w = zoom === 'actual' ? 8192 : pixels(area.clientWidth);
        const h = zoom === 'actual' ? 8192 : pixels(area.clientHeight);
        setViewport(old => old?.[0] === w && old[1] === h ? old : [w, h]);
      }, 350);
    };
    const observer = new ResizeObserver(update);
    observer.observe(area);
    update();
    window.addEventListener('resize', update);
    return () => {
      window.clearTimeout(timer);
      observer.disconnect();
      window.removeEventListener('resize', update);
    };
  }, [device.osType, remote, zoom]);

  useEffect(() => {
    if (!remote) return;
    let active = true;
    let dispose: (() => void) | undefined;
    let sawEvent = false;
    void bridge.remoteDisplays(({ sessionId, deviceId, value }) => {
      if (sessionId !== useMirynStore.getState().activeSession?.sessionId) return;
      if (!active || deviceId !== device.id) return;
      sawEvent = true;
      setDisplays(value);
    }).then(async (stop) => {
      if (!active) { stop(); return; }
      dispose = stop;
      const items = await bridge.getDisplays(device.id);
      if (active && !sawEvent) setDisplays(items);
    }).catch((error) => { if (active) notify(errorText(error)); });
    return () => { active = false; dispose?.(); };
  }, [device.id, notify, remote]);

  useEffect(() => {
    if (!remote || !clipboard || (isAndroid && !foreground)) {
      syncClipboardNowRef.current = undefined;
      return;
    }
    let active = true;
    let timer: number | undefined;
    let dispose: (() => void) | undefined;
    let lastLocal: string | null = null;
    let revision = 0;
    let received = Promise.resolve();
    let inFlight: Promise<void> | null = null;
    const isTransientClipboardError = (error: unknown) =>
      /busy|unavailable|锁定/i.test(errorText(error));

    async function pushLocalOnce() {
      if (!active) return;
      if (inFlight) return inFlight;
      const run = (async () => {
        const readRevision = revision;
        try {
          await received;
          if (!active || readRevision !== revision) return;
          const text = await bridge.readClipboard();
          if (active && readRevision === revision && text !== null && text !== lastLocal) {
            await bridge.sendClipboard(device.id, text);
            if (readRevision === revision) lastLocal = text;
          }
        } catch (error) {
          if (active && !isTransientClipboardError(error)) {
            notify(errorText(error));
            setClipboard(false);
          }
        }
      })();
      inFlight = run.finally(() => {
        if (inFlight === run) inFlight = null;
      });
      return inFlight;
    }

    async function sendLocal() {
      await pushLocalOnce();
      if (active) timer = window.setTimeout(() => void sendLocal(), 1200);
    }

    syncClipboardNowRef.current = pushLocalOnce;
    const onFocus = () => { void pushLocalOnce(); };
    window.addEventListener('focus', onFocus);

    void bridge.remoteClipboard(({ sessionId, deviceId, value }) => {
      if (sessionId !== useMirynStore.getState().activeSession?.sessionId) return;
      if (!active || deviceId !== device.id) return;
      const incoming = ++revision;
      received = received.then(async () => {
        if (!active || incoming !== revision || value === lastLocal) return;
        await bridge.writeClipboard(value);
        lastLocal = value;
        if (active) notify('已同步远端剪贴板');
      }).catch((error) => {
        if (active && !isTransientClipboardError(error)) {
          notify(errorText(error));
          setClipboard(false);
        }
      });
    }).then((stop) => {
      if (!active) { stop(); return; }
      dispose = stop;
      void sendLocal();
    }).catch((error) => {
      if (active) { notify(errorText(error)); setClipboard(false); }
    });
    return () => {
      active = false;
      syncClipboardNowRef.current = undefined;
      window.removeEventListener('focus', onFocus);
      window.clearTimeout(timer);
      dispose?.();
    };
  }, [clipboard, device.id, notify, remote, foreground]);

  useEffect(() => {
    if (!remote || inputBlocked || opts.privacy) {
      setRemoteCursor('default');
      return;
    }
    let active = true;
    let dispose: (() => void) | undefined;
    void bridge.remoteCursor(({ sessionId: eventSessionId, deviceId, value }) => {
      if (eventSessionId !== useMirynStore.getState().activeSession?.sessionId) return;
      if (!active || deviceId !== device.id) return;
      setRemoteCursor(formatRemoteCursorCss(value));
    }).then((stop) => {
      if (!active) { stop(); return; }
      dispose = stop;
    }).catch(() => {});
    return () => { active = false; dispose?.(); };
  }, [device.id, remote, inputBlocked, opts.privacy]);

  useEffect(() => {
    if (zoom !== 'fullscreen') return;
    return () => { void bridge.fullscreen(false).catch((error) => notify(errorText(error))); };
  }, [zoom, notify]);

  async function changeZoom(next: Zoom) {
    try {
      if (next === 'fullscreen' && zoom !== next) {
        await bridge.fullscreen(true);
        if (!canvas.current) { await bridge.fullscreen(false); return; }
      }
      setZoom(next);
    } catch (error) { notify(errorText(error)); }
  }

  async function switchDisplay(index: number) {
    try {
      await bridge.selectDisplay(device.id, index);
      setSelectedDisplay(index);
    } catch (error) { notify(errorText(error)); }
  }

  async function changeSuperResolution(preset: string) {
    try {
      if (preset === 'native') {
        await bridge.clearVirtualResolution(device.id);
        setSuperRes('native');
        notify('已按窗口大小自适应物理屏画质');
      } else {
        const [w, h] = preset.split('x').map(Number);
        await bridge.setVirtualResolution(device.id, w, h, 60);
        setSuperRes(preset);
        notify(`超级屏已切换至 ${w}×${h} @ 60Hz`);
      }
    } catch (error) { notify(errorText(error)); }
  }

  async function toggleWirelessDisplay() {
    try {
      if (wirelessDisplay) {
        await bridge.disableWirelessDisplay(device.id);
        setWirelessDisplay(null);
        notify('已关闭无线副屏并释放虚拟显示器');
      } else {
        const width = Math.max(1280, Math.min(3840, Math.round(window.screen.width * (window.devicePixelRatio || 1)) & ~1));
        const height = Math.max(720, Math.min(2160, Math.round(window.screen.height * (window.devicePixelRatio || 1)) & ~1));
        const info = await bridge.enableWirelessDisplay(device.id, width, height, 60);
        setWirelessDisplay(info);
        notify(`无线副屏已就绪：${info.name}`);
      }
    } catch (error) { notify(errorText(error)); }
  }

  function toggleAudio() {
    void bridge.setAudioEnabled(device.id, !audioOn)
      .then((next) => { setAudioOn(next); notify(next ? '已开启远端声音' : '已静音远端声音'); })
      .catch((error) => notify(errorText(error)));
  }

  function toggleMic() {
    void bridge.setMicEnabled(device.id, !micOn)
      .then((next) => { setMicOn(next); notify(next ? '已开启麦克风远传' : '已关闭麦克风远传'); })
      .catch((error) => notify(errorText(error)));
  }

  function changeFps(fps: number) {
    if (compatibility && fps > 15) {
      setCompatibility(false);
      setPreferH264(useMirynStore.getState().prefs.hwcodec && supportsWebCodecsH264());
    }
    setTargetFps(fps);
  }

  const controls = {
    deviceId: device.id, mode: touchMode, setMode: setTouchMode, enabled: remote && !inputBlocked && foreground,
    readOnly: viewOnly || localReadOnly, canToggleReadOnly: !viewOnly, toggleReadOnly: () => setLocalReadOnly(!localReadOnly),
    audio: audioOn, toggleAudio, displays, selectedDisplay, selectDisplay: (index: number) => void switchDisplay(index),
    resetZoom: touch.resetZoom, send: touch.send, toggleMacros: () => setMacroOpen(!macroOpen),
  };

  const liveStatText = `${Math.round(telemetry.fps)} FPS · ${(telemetry.latency.total_ms + (remote ? decodeMs + drawMs : 0)).toFixed(1)}ms`;
  const toolbarControls = <>
    <button type="button" className={opts.sharp444 ? "rd-pill-btn active" : "rd-pill-btn"} id="rd-toggle-444" disabled={optionsPending} aria-pressed={opts.sharp444} onClick={() => void toggleDesktopOption("sharp444")}>4:4:4 锐利</button>
    <button type="button" className={opts.vdd ? "rd-pill-btn active" : "rd-pill-btn"} id="rd-toggle-vdd" disabled={optionsPending} aria-pressed={opts.vdd} onClick={() => void toggleDesktopOption("vdd")}>自适应虚拟屏 VDD</button>
    <button type="button" className={opts.privacy ? "rd-pill-btn active" : "rd-pill-btn"} id="rd-toggle-privacy" disabled={optionsPending} aria-pressed={opts.privacy} onClick={() => void toggleDesktopOption("privacy")}>隐私黑屏</button>
    <button type="button" className={opts.hud ? "rd-pill-btn active" : "rd-pill-btn"} id="rd-toggle-hud" aria-pressed={opts.hud} onClick={() => void toggleDesktopOption("hud")}>性能 HUD</button>
    {isNative && <select className="rd-pill-btn rd-select" aria-label="缩放模式" value={zoom} onChange={(event) => void changeZoom(event.target.value as Zoom)}>
      <option value="fit">适应</option>
      <option value="actual">1:1</option>
      <option value="fullscreen">全屏</option>
    </select>}
    {remote && <>
      {device.osType === 'windows' && <button type="button"
        className={compatibility ? 'rd-pill-btn active' : 'rd-pill-btn'}
        disabled={opts.privacy || protectedDesktop}
        onClick={() => compatibility ? changeFps(120) : recoverVideo()}>
        {compatibility ? '恢复默认画质' : '兼容画面'}
      </button>}
      {device.osType === 'windows' && <button type="button"
        className="rd-pill-btn"
        disabled={opts.privacy || viewOnly || inputBlocked}
        title="向远端 Windows 发送安全注意序列（用于唤醒登录/锁屏密码框）"
        onClick={() => {
          const chord = { code: 'Delete', ctrl: true, alt: true, shift: false, meta: false };
          void bridge.desktopInput({ Key: { ...chord, pressed: true } }, device.id)
            .then(() => bridge.desktopInput({ Key: { ...chord, pressed: false } }, device.id))
            .then(() => notify('已向远端发送 Ctrl+Alt+Del'))
            .catch((err) => notify(errorText(err)));
        }}>
        Ctrl+Alt+Del
      </button>}
      <select className="rd-pill-btn rd-select" aria-label="目标帧率" value={targetFps}
        onChange={(event) => changeFps(Number(event.target.value))}>
        <option value={15}>15 FPS</option>
        <option value={30}>30 FPS</option>
        <option value={60}>60 FPS</option>
        <option value={90}>90 FPS</option>
        <option value={120}>120 FPS</option>
      </select>
      <select className="rd-pill-btn rd-select" aria-label="超级屏分辨率" value={superRes}
        onChange={(event) => void changeSuperResolution(event.target.value)}>
        <option value="native">物理屏 · 自适应</option>
        <option value="1920x1080">超级屏 1080P</option>
        <option value="2560x1440">超级屏 2K</option>
        <option value="3840x2160">超级屏 4K</option>
        <option value="5120x2160">超级屏 5K 超宽</option>
      </select>
      <button type="button" className={wirelessDisplay ? 'rd-pill-btn active' : 'rd-pill-btn'} aria-pressed={!!wirelessDisplay}
        onClick={() => void toggleWirelessDisplay()}>
        {wirelessDisplay ? '无线副屏开' : '无线副屏'}
      </button>
      <button type="button" className={audioOn ? 'rd-pill-btn active' : 'rd-pill-btn'} aria-pressed={audioOn}
        onClick={toggleAudio}>
        {audioOn ? '声音开' : '已静音'}
      </button>
      <button type="button" className={micOn ? 'rd-pill-btn active' : 'rd-pill-btn'} aria-pressed={micOn} disabled={opts.privacy || viewOnly}
        onClick={toggleMic}>
        {micOn ? '麦克风开' : '麦克风'}
      </button>
      <button type="button" className={keyboardLocked ? 'rd-pill-btn active' : 'rd-pill-btn'} aria-pressed={keyboardLocked} disabled={opts.privacy || viewOnly}
        title={keyboardLocked ? '按 Ctrl+Alt+Shift 解锁' : '将键盘快捷键发送到远端'}
        onClick={() => useMirynStore.setState({ keyboardLocked: !keyboardLocked })}>{keyboardLocked ? '键盘已锁 · 解锁' : '键盘锁定'}</button>
      <button type="button" className={clipboard ? 'rd-pill-btn active' : 'rd-pill-btn'} aria-pressed={clipboard} onClick={() => setClipboard(!clipboard)}>剪贴板同步</button>
      {displays.length > 1 && <select className="rd-pill-btn rd-select" aria-label="切换显示器"
        value={displays.find((item) => item.index === selectedDisplay)?.index ?? displays.find((item) => item.primary)?.index ?? displays[0].index}
        onChange={(event) => void switchDisplay(Number(event.target.value))}>
        {displays.map((display) => <option key={display.index} value={display.index}>{display.name} · {display.width} × {display.height}</option>)}
      </select>}
    </>}
    <button type="button" className={macroOpen ? "rd-pill-btn active" : "rd-pill-btn"} aria-pressed={macroOpen} onClick={() => setMacroOpen(!macroOpen)}>宏键盘</button>
    {isNative && !isAndroid && <button type="button" className="rd-pill-btn" onClick={() => void bridge.openPipWindow(device.id).catch((err) => notify(errorText(err)))}>小窗</button>}
    <button type="button" className={opts.file ? "rd-pill-btn active" : "rd-pill-btn"} id="rd-toggle-file" aria-pressed={opts.file} onClick={() => void toggleDesktopOption("file")}>文件快传</button>
  </>;

  return (
    <section className="view flush active" id="view-desktop">
        <div className="rd-stage" data-zoom={zoom} data-live={isNative}>
          {!isAndroid && toolbarMode === 'orb' && (
            <FloatingControlOrb
              deviceName={device.name}
              route={telemetry.route ?? undefined}
              readOnly={viewOnly || localReadOnly}
              statText={liveStatText}
              onSwitchToBar={() => {
                setToolbarModePersisted('bar');
                setToolbarCollapsedPersisted(false);
              }}
              onDisconnect={() => void disconnect()}
            >
              {toolbarControls}
            </FloatingControlOrb>
          )}
          <div className="rd-controls" data-collapsed={toolbarCollapsed}>
            {!isAndroid && toolbarMode === 'bar' && <>
              <div
                className={toolbarCollapsed ? "rd-capsule-wrap collapsed" : "rd-capsule-wrap"}
                aria-hidden={toolbarCollapsed}
                ref={(el) => { if (el) el.inert = toolbarCollapsed; }}
              >
                <div className="rd-capsule-inner">
            <div className="rd-capsule">
              <div className="rd-meta">
                <span className="dot online"></span>
                <span id="rd-device-name">{device.name}</span>
                {(viewOnly || localReadOnly) && <span className="rd-viewonly-badge">只读</span>}
                {telemetry.route && <span className="mono">{telemetry.route}</span>}
                {remote && stats && stats.sentButtons > 0 && <span className="mono" role="status"
                  title="按钮事件数 · 被控端所有输入累计数，详见性能 HUD">
                  按钮 {stats.sentButtons}{host && ` · 拦截 ${host.blocked} · 失败 ${host.failed}`}
                </span>}
                <span className="mono" style={{"color":"#10B981","fontSize":"11px"}} id="rd-live-stat">{liveStatText}</span>
              </div>
              {toolbarControls}
              <button
                type="button"
                className="rd-pill-btn rd-orb-mode-btn"
                id="rd-switch-to-orb"
                title="切换为 ToDesk 风格可拖动悬浮小圆球"
                onClick={() => setToolbarModePersisted('orb')}
              >
                <CircleDot size={13} />
                <span>悬浮球</span>
              </button>
              <button type="button" className="rd-disconnect" id="rd-disconnect-btn" onClick={() => void disconnect()}>断开</button>
              <button
                type="button"
                className="rd-pill-btn rd-collapse-btn"
                id="rd-collapse-toolbar"
                aria-expanded={!toolbarCollapsed}
                aria-label="收起顶部面板"
                title="收起顶部面板"
                onClick={() => setToolbarCollapsedPersisted(true)}
              >
                <ChevronUp size={13} />
                <span>收起</span>
              </button>
            </div>
                </div>
          </div>
              <button
                type="button"
                className={toolbarCollapsed ? "rd-capsule-handle show" : "rd-capsule-handle"}
                id="rd-expand-toolbar"
                aria-expanded={!toolbarCollapsed}
                aria-label="展开顶部面板"
                title="展开顶部面板"
                tabIndex={toolbarCollapsed ? 0 : -1}
                onClick={() => setToolbarCollapsedPersisted(false)}
              >
                <span className="dot online"></span>
                <span className="rd-handle-name">{device.name}</span>
                <span className="mono rd-handle-stat">{Math.round(telemetry.fps)} FPS</span>
                <ChevronDown size={13} />
              </button>
            </>}

          <div className={opts.privacy ? "privacy-alert show" : "privacy-alert"} id="rd-privacy-alert">
            隐私黑屏已生效 · 视频输出已遮蔽
          </div>

            <FileTransferPopover open={opts.file} remote={remote} deviceId={device.id} onClose={() => void toggleDesktopOption('file')} />
            <MacroKeyboardSidebar deviceId={device.id} open={macroOpen} disabled={inputBlocked || (isAndroid && !controls.enabled)} onClose={() => setMacroOpen(false)} />
          </div>

          <div className="rd-desktop-canvas" id="rd-desktop-canvas" data-target-os={device.osType} data-private={opts.privacy}>
            <div className="rd-linux-topbar mono">
              <span>Activities</span>
              <span id="rd-linux-clock">Sun 19:03</span>
              <span>Wayland · PipeWire</span>
            </div>

            <div className="rd-workspace-center">
              {isNative ? <canvas ref={canvas} className="live-canvas" aria-label="桌面采集画面" width={0} height={0}
                tabIndex={remote && !inputBlocked ? 0 : undefined} {...input}
                style={{
                  cursor: remote && !inputBlocked ? remoteCursor : 'default',
                  ...(touch.viewport.scale === 1 ? {} : { transform: 'translate(' + touch.viewport.x + 'px, ' + touch.viewport.y + 'px) scale(' + touch.viewport.scale + ')' }),
                }}
                onPointerDown={(event) => event.pointerType === 'touch' ? touch.events.onPointerDown(event) : input.onPointerDown?.(event)}
                onPointerMove={(event) => event.pointerType === 'touch' ? touch.events.onPointerMove(event) : input.onPointerMove?.(event)}
                onPointerUp={(event) => event.pointerType === 'touch' ? touch.events.onPointerUp(event) : input.onPointerUp?.(event)}
                onPointerCancel={(event) => event.pointerType === 'touch' ? touch.events.onPointerCancel() : input.onPointerCancel?.()}
                onLostPointerCapture={(event) => event.pointerType === 'touch' ? touch.events.onLostPointerCapture(event) : input.onLostPointerCapture?.()} /> : (
              <div className="mock-editor" aria-hidden={opts.privacy} hidden={opts.privacy}>
                <div className="mock-editor-bar mono">
                  <span id="rd-editor-title">miryn / src / {fileName} — {device.name}</span>
                  <span id="rd-editor-badge">{telemetry.chroma} · {telemetry.vddActive ? "VDD Active" : "Physical Display"}</span>
                </div>
                <div className="mock-editor-body">
                  <div className="mock-editor-tree mono">
                    <div style={{"color":"#F4F4F5","fontWeight":600}}>WORKSPACE</div>
                    <div>▸ mesh_easytier/</div>
                    <div style={{"color":"#38BDF8"}}>▾ capture/</div>
                    <div style={{"paddingLeft":"10px","color":"#E4E4E7"}} id="rd-editor-file">{fileName}</div>
                    <div style={{"paddingLeft":"10px"}}>vdd_sync.rs</div>
                    <div>▸ quic_mux/</div>
                    <div>Cargo.toml</div>
                  </div>
                  <EditorCode windows={device.osType === "windows"} />
                </div>
              </div>
            )}
              {touch.cursor && touchMode === 'trackpad' && !inputBlocked && <span className="remote-touch-cursor" aria-hidden
                style={{ left: touch.cursor.x, top: touch.cursor.y }} />}
              {switching && <div className="rd-remote-lock-banner" role="status">
                <div>正在切换中继线路，画面恢复后可继续操作</div>
              </div>}
              {remote && !switching && (remoteBlackout || waitingForVideo) && !opts.privacy && (
                <div className="rd-remote-lock-banner" role="status" aria-live="polite">
                  <Lock size={18} />
                  <div>
                    <div className="rd-remote-lock-title">{host?.osLocked ? '被控端桌面已锁定或不可访问'
                      : host?.sessionLocked ? '被控端会话已锁定' : remoteBlackout ? '被控端暂时没有可用画面' : '正在等待画面'}</div>
                    <div className="rd-remote-lock-desc">{host?.osLocked
                      ? 'Windows 当前不允许访问桌面。请在被控电脑解锁或处理安全提示，保持连接即可自动恢复。'
                      : host?.sessionLocked ? '请在被控端确认解锁，保持连接即可自动恢复。'
                      : compatibility ? '正在使用 JPEG 兼容模式。画面恢复后将自动开放输入。'
                      : '正在自动恢复画面，期间暂停输入以避免误操作。'}</div>
                    {!protectedDesktop && device.osType === 'windows' &&
                      <button type="button" className="rd-pill-btn" style={{ pointerEvents: 'auto', marginTop: 10 }}
                        onClick={recoverVideo}>{compatibility ? '重新获取画面' : '切换兼容画面'}</button>}
                  </div>
                </div>
              )}
            </div>

            <div className="rd-win-taskbar mono">
              <span>Windows 11 · Zero-Copy Surface</span>
              <span id="rd-taskbar-spec">{isNative ? `${telemetry.width} × ${telemetry.height} · ${telemetry.codec}` : device.spec}</span>
            </div>

            <div className={opts.hud ? "rd-hud show mono" : "rd-hud mono"} id="rd-hud" style={{ pointerEvents: 'auto', maxHeight: '75%', overflowY: 'auto' }}>
              <div className="hud-line" style={{ marginBottom: '4px', paddingBottom: '4px', borderBottom: '1px solid rgba(255,255,255,0.08)', alignItems: 'center' }}>
                <span className="hud-k" style={{ fontWeight: 600 }}>性能 HUD</span>
                <button
                  type="button"
                  aria-label="隐藏性能 HUD"
                  title="隐藏性能 HUD"
                  onClick={() => void toggleDesktopOption("hud")}
                  style={{ background: 'rgba(255,255,255,0.08)', border: 'none', color: '#E4E4E7', borderRadius: '4px', padding: '1px 6px', fontSize: '11px', cursor: 'pointer', lineHeight: '16px' }}
                >
                  隐藏 ×
                </button>
              </div>
              <div className="hud-line"><span className="hud-k">到达 / 绘制</span><span>{Math.round(telemetry.fps)} / {frameStats?.drawnFps ?? 0} FPS</span></div>
              <div className="hud-line"><span className="hud-k">绘制提交</span><span>{ms(drawMs)}</span></div>
              <div className="hud-line"><span className="hud-k">采集</span><span>{ms(telemetry.latency.capture_ms)}</span></div>
              <div className="hud-line"><span className="hud-k">编码</span><span>{ms(telemetry.latency.encode_ms)}</span></div>
              <div className="hud-line"><span className="hud-k">网络</span><span style={{"color":"#10B981"}} id="hud-net">{ms(telemetry.latency.network_ms)}</span></div>
              <div className="hud-line"><span className="hud-k">排队与解码</span><span>{ms(remote ? decodeMs : telemetry.latency.decode_ms)}</span></div>
              <div style={{"height":"1px","background":"rgba(255,255,255,0.08)","margin":"2px 0"}}></div>
              {remote && opts.hud && <InputHud stats={stats} blocked={inputBlocked} />}
              <div className="hud-line"><span className="hud-k">编码器</span><span>{telemetry.codec}</span></div>
              <div className="hud-line"><span className="hud-k">色彩采样</span><span id="hud-chroma">{telemetry.chroma}</span></div>
              <div className="hud-line"><span className="hud-k">虚拟屏</span><span id="hud-vdd">{telemetry.vddActive ? (isNative && telemetry.vddSimulated ? "模拟虚拟屏" : "自适应已同步") : "远端物理屏"}</span></div>
            </div>
          </div>
          {isAndroid ? <MobileDesktopControls {...controls} name={device.name} fps={telemetry.fps}
            latency={telemetry.latency.total_ms + (remote ? decodeMs + drawMs : 0)} scale={touch.viewport.scale}
            remote={remote} androidPeer={/^android\b/i.test(device.os)} actualSize={zoom === 'actual'}
            toggleActualSize={() => { touch.resetZoom(); void changeZoom(zoom === 'actual' ? 'fit' : 'actual'); }}
            targetFps={targetFps} setTargetFps={changeFps} resolution={superRes} setResolution={(preset) => void changeSuperResolution(preset)}
            wireless={!!wirelessDisplay} toggleWireless={() => void toggleWirelessDisplay()}
            mic={micOn} toggleMic={toggleMic} clipboard={clipboard} toggleClipboard={() => setClipboard(!clipboard)}
            keyboardLocked={keyboardLocked} toggleKeyboardLock={() => useMirynStore.setState({ keyboardLocked: !keyboardLocked })} />
            : remote && <CompactDesktopControls {...controls} />}
        </div>
      </section>
  );
}

function useInputStats(deviceId: string, enabled: boolean) {
  const sessionId = useMirynStore(state => state.activeSession?.sessionId);
  const [stats, setStats] = useState<DesktopInputDiagnostics>();
  useEffect(() => {
    setStats(undefined);
    if (!sessionId || !enabled) return;
    let active = true;
    let timer: number;
    async function poll(id: string) {
      try {
        if (document.hidden) return;
        const next = await bridge.desktopInputDiagnostics(deviceId, id);
        if (active) setStats(next);
      } catch {
        if (active) setStats(undefined);
      } finally {
        if (active) timer = window.setTimeout(() => void poll(id), 1000);
      }
    }
    void poll(sessionId);
    return () => { active = false; window.clearTimeout(timer); };
  }, [deviceId, sessionId, enabled]);
  return stats;
}

function InputHud({ stats, blocked }: { stats?: DesktopInputDiagnostics; blocked: boolean }) {
  if (!stats) return <div className="hud-k">主控发送统计暂不可用</div>;
  return <>
    <div className="hud-line"><span className="hud-k">主控输入</span>
      <span>{stats.viewOnly ? '只读' : blocked ? '本地禁用' : '允许发送'}</span></div>
    <div className="hud-line"><span className="hud-k">已写流 · 移动 / 按钮</span>
      <span>{stats.sentMoves} / {stats.sentButtons}</span></div>
    <div className="hud-line"><span className="hud-k">已写流 · 键盘 / 滚轮</span>
      <span>{stats.sentKeys} / {stats.sentWheels}</span></div>
    <div className="hud-line"><span className="hud-k">发送错误</span><span>{stats.sendErrors}</span></div>
    {stats.host && <>
      <div className="hud-line"><span className="hud-k">被控端收到 / 提交系统</span>
        <span>{stats.host.received} / {stats.host.injected}</span></div>
      <div className="hud-line"><span className="hud-k">拦截 / 失败</span>
        <span>{stats.host.blocked} / {stats.host.failed}</span></div>
      {stats.host.viewOnly && <div>被控端当前只读</div>}
    </>}
    {stats.lastSendError && <div role="status" style={{ color: '#fca5a5' }}>{stats.lastSendError}</div>}
  </>;
}
