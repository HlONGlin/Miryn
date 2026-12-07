import { useEffect, useRef, useState, type CSSProperties, type PointerEvent, type ReactNode } from 'react';
import {
  Activity, ArrowLeft, Clipboard, FileUp, Fullscreen, Keyboard, LockKeyhole, Maximize, Mic,
  Monitor, Mouse, PanelsTopLeft, Power, RotateCcw, Shield, SlidersHorizontal, Smartphone,
  Square, Volume2, X,
} from 'lucide-react';
import { bridge, errorText, isAndroid, isNative, type DesktopInput, type RemoteDisplay } from '../lib/tauriBridge';
import { touchFeedback, type TouchMode } from '../lib/useMobileDesktopInput';
import { useMirynStore } from '../stores/useMirynStore';

interface Props {
  deviceId: string;
  mode: TouchMode;
  setMode: (mode: TouchMode) => void;
  enabled: boolean;
  readOnly: boolean;
  canToggleReadOnly: boolean;
  toggleReadOnly: () => void;
  audio: boolean;
  toggleAudio: () => void;
  displays: RemoteDisplay[];
  selectedDisplay?: number;
  selectDisplay: (index: number) => void;
  resetZoom: () => void;
  toggleMacros: () => void;
  send: (event: DesktopInput) => Promise<void>;
}
const shortcuts: [string, ...string[]][] = [
  ['Esc', 'Escape'], ['Tab', 'Tab'], ['Ctrl', 'ControlLeft'], ['Alt', 'AltLeft'], ['Win', 'MetaLeft'],
  ['复制', 'ControlLeft', 'KeyC'], ['粘贴', 'ControlLeft', 'KeyV'], ['Ctrl+Z', 'ControlLeft', 'KeyZ'],
  ['←', 'ArrowLeft'], ['↑', 'ArrowUp'], ['↓', 'ArrowDown'], ['→', 'ArrowRight'],
  ['Ctrl+Alt+Del', 'ControlLeft', 'AltLeft', 'Delete'],
];

export function CompactDesktopControls(props: Props) {
  const [expanded, setExpanded] = useState(false);
  const [keys, setKeys] = useState(false);
  const [keyboard, setKeyboard] = useState(false);
  const [text, setText] = useState('');
  const { notify, rdOpts, toggleDesktopOption, disconnect } = useMirynStore();
  useEffect(() => {
    if (isAndroid && isNative) return () => { void bridge.androidOrientation(0).catch(() => {}); };
  }, []);
  useEffect(() => {
    if (!props.enabled) { setKeyboard(false); setText(''); }
  }, [props.enabled]);

  async function chord(codes: string[]) {
    if (!props.enabled) return;
    touchFeedback();
    const modifiers = {
      ctrl: codes.includes('ControlLeft'), alt: codes.includes('AltLeft'),
      shift: codes.includes('ShiftLeft'), meta: codes.includes('MetaLeft'),
    };
    // Queue the entire chord synchronously so changing views cannot leave a key pressed.
    for (const code of codes) void props.send({ Key: { code, pressed: true, ...modifiers } });
    for (const code of [...codes].reverse()) void props.send({ Key: { code, pressed: false, ...modifiers } });
  }

  return <div className="mobile-desktop-controls">
    {expanded && <div className="mobile-desktop-menu">
      <button onClick={() => props.setMode(props.mode === 'trackpad' ? 'direct' : 'trackpad')}>{props.mode === 'trackpad' ? '触控板模式' : '直接触控'}</button>
      {isAndroid && isNative && <select aria-label="屏幕方向" defaultValue="0"
        onChange={(event) => void bridge.androidOrientation(Number(event.target.value)).catch((error) => notify(errorText(error)))}>
        <option value="0">自动方向</option><option value="1">横屏</option><option value="2">竖屏</option>
      </select>}
      {props.displays.length > 1 && <select aria-label="切换显示器" value={props.selectedDisplay ?? props.displays[0].index}
        onChange={(event) => props.selectDisplay(Number(event.target.value))}>
        {props.displays.map((display) => <option key={display.index} value={display.index}>{display.name}</option>)}
      </select>}
      <button onClick={props.resetZoom}>复位缩放</button>
      <button onClick={props.toggleAudio}>{props.audio ? '静音' : '开启声音'}</button>
      <button onClick={() => void toggleDesktopOption('file')}>文件快传</button>
      <button aria-pressed={props.readOnly} disabled={!props.canToggleReadOnly} onClick={props.toggleReadOnly}>{props.readOnly ? '只读中' : '只读'}</button>
      <button aria-pressed={rdOpts.hud} onClick={() => void toggleDesktopOption('hud')}>性能 HUD</button>
      {isAndroid && <button disabled={!props.enabled} onClick={props.toggleMacros}>宏键盘</button>}
      <button aria-expanded={keys} disabled={!props.enabled} onClick={() => setKeys(!keys)}>PC 快捷键</button>
      <button aria-expanded={keyboard} disabled={!props.enabled} onClick={() => setKeyboard(!keyboard)}>软键盘</button>
      <button onClick={() => void disconnect()}>断开</button>
    </div>}
    {(isAndroid || expanded) && keys && props.enabled && <div className="mobile-key-row">
      {shortcuts.map(([label, ...codes]) => <button key={label} onClick={() => void chord(codes)}>{label}</button>)}
      {isAndroid && props.displays.length > 1 && <button onClick={() => {
        const current = props.displays.findIndex(({ index }) => index === props.selectedDisplay);
        const next = current < 0 ? 1 : (current + 1) % props.displays.length;
        props.selectDisplay(props.displays[next].index);
      }}>多屏</button>}
      {isAndroid && <button aria-expanded={keyboard} onClick={() => { touchFeedback(); setKeyboard(!keyboard); }}>键盘</button>}
    </div>}
    {(isAndroid || expanded) && keyboard && props.enabled && <form className="mobile-keyboard" onSubmit={(event) => {
      event.preventDefault();
      if (!text) return;
      void bridge.sendClipboard(props.deviceId, text).then(() => chord(['ControlLeft', 'KeyV']))
        .then(() => setText('')).catch((error) => notify(errorText(error)));
    }}>
      <input autoFocus autoComplete="off" aria-label="远端文字输入" placeholder="输入文字后发送" value={text}
        onChange={(event) => setText(event.target.value)} />
      <button type="submit">发送</button>
    </form>}
    <div className="mobile-remote-actions">
    {isAndroid && <button type="button" className="mobile-shortcut-btn" aria-expanded={keys} disabled={!props.enabled}
      onClick={() => { touchFeedback(); setKeys(!keys); }}>快捷键</button>}
    <button className="mobile-float-button" aria-label={expanded ? '收起远控工具' : '展开远控工具'} aria-expanded={expanded}
      onClick={() => setExpanded(!expanded)}>{expanded ? <X size={21} /> : <SlidersHorizontal size={21} />}</button>
    </div>
  </div>;
}

interface AndroidProps extends Props {
  name: string;
  fps: number;
  latency: number;
  scale: number;
  remote: boolean;
  androidPeer: boolean;
  actualSize: boolean;
  toggleActualSize: () => void;
  targetFps: number;
  setTargetFps: (fps: number) => void;
  resolution: string;
  setResolution: (preset: string) => void;
  wireless: boolean;
  toggleWireless: () => void;
  mic: boolean;
  toggleMic: () => void;
  clipboard: boolean;
  toggleClipboard: () => void;
  keyboardLocked: boolean;
  toggleKeyboardLock: () => void;
}

const modifiers = [
  ['Ctrl', 'ControlLeft'], ['Alt', 'AltLeft'], ['Shift', 'ShiftLeft'], ['Win', 'MetaLeft'],
] as const;
const pcKeys: [string, ...string[]][] = [
  ['Esc', 'Escape'], ['Tab', 'Tab'], ['退格', 'Backspace'], ['Enter', 'Enter'], ['Del', 'Delete'],
  ['↑', 'ArrowUp'], ['↓', 'ArrowDown'], ['←', 'ArrowLeft'], ['→', 'ArrowRight'],
  ['复制', 'ControlLeft', 'KeyC'], ['粘贴', 'ControlLeft', 'KeyV'], ['撤销', 'ControlLeft', 'KeyZ'],
  ['Win+D', 'MetaLeft', 'KeyD'], ['Alt+Tab', 'AltLeft', 'Tab'],
  ['Ctrl+Shift+Esc', 'ControlLeft', 'ShiftLeft', 'Escape'], ['Ctrl+Alt+Del', 'ControlLeft', 'AltLeft', 'Delete'],
];
const resolutions = [
  ['native', '物理分辨率'], ['1920x1080', '1080P'], ['2560x1440', '2K'],
  ['3840x2160', '4K'], ['5120x2160', '5K 超宽'],
] as const;
const clamp = (value: number) => Math.max(0, Math.min(1, value));

function ControlButton({ children, onClick, active, disabled }: {
  children: ReactNode; onClick: () => void; active?: boolean; disabled?: boolean;
}) {
  return <button type="button" className="android-remote-button" aria-pressed={active} disabled={disabled} onClick={() => {
    touchFeedback();
    onClick();
  }}>{children}</button>;
}

export function MobileDesktopControls(props: AndroidProps) {
  const [expanded, setExpanded] = useState(false);
  const [status, setStatus] = useState(true);
  const [keys, setKeys] = useState(false);
  const [keyboard, setKeyboard] = useState(false);
  const [sticky, setSticky] = useState<string[]>([]);
  const [text, setText] = useState('');
  const [sending, setSending] = useState(false);
  const [orientation, setOrientation] = useState(0);
  const [fullscreen, setFullscreen] = useState(true);
  const [dock, setDock] = useState({ x: 1, y: 0.76 });
  const [dragging, setDragging] = useState(false);
  const [idle, setIdle] = useState(false);
  const track = useRef<HTMLDivElement>(null);
  const drag = useRef<{ id: number; x: number; y: number; moved: boolean }>();
  const skipClick = useRef(false);
  const idleTimer = useRef<number>();
  const { notify, rdOpts, optionsPending, toggleDesktopOption, disconnect, sessionPending } = useMirynStore();

  function wakeBall() {
    clearTimeout(idleTimer.current);
    setIdle(false);
    idleTimer.current = window.setTimeout(() => setIdle(true), 3200);
  }

  useEffect(() => {
    wakeBall();
    if (isNative) void bridge.androidFullscreen(true).catch(() => {});
    return () => {
      clearTimeout(idleTimer.current);
      if (isNative) {
        void bridge.androidFullscreen(false).catch(() => {});
        void bridge.androidOrientation(0).catch(() => {});
      }
    };
  }, []);

  useEffect(() => {
    if (props.enabled) return;
    setSticky([]);
    setKeyboard(false);
    setText('');
  }, [props.enabled]);

  function moveBall(event: PointerEvent<HTMLButtonElement>, snap: boolean) {
    const bounds = track.current?.getBoundingClientRect();
    if (!bounds) return;
    const radius = event.currentTarget.offsetWidth / 2;
    const x = clamp((event.clientX - bounds.left - radius) / Math.max(1, bounds.width - 2 * radius));
    const y = clamp((event.clientY - bounds.top - radius) / Math.max(1, bounds.height - 2 * radius));
    setDock({ x: snap ? Number(x >= 0.5) : x, y });
  }

  function sendChord(codes: string[], useSticky = true) {
    if (!props.enabled) return;
    touchFeedback();
    const combined = [...new Set([...(useSticky ? sticky : []), ...codes])];
    if (useSticky) setSticky([]);
    const flags = {
      ctrl: combined.includes('ControlLeft'), alt: combined.includes('AltLeft'),
      shift: combined.includes('ShiftLeft'), meta: combined.includes('MetaLeft'),
    };
    // Enqueue both halves together so changing tools cannot strand a pressed modifier.
    for (const code of combined) void props.send({ Key: { code, pressed: true, ...flags } });
    for (const code of [...combined].reverse()) void props.send({ Key: { code, pressed: false, ...flags } });
  }

  function showKeyboard(next: boolean) {
    setKeyboard(next);
    if (next) setExpanded(false);
  }

  function toggleKeys() {
    setKeys(!keys);
    if (keys) setSticky([]);
    setExpanded(false);
  }

  async function submitText() {
    if (!props.enabled || !text || sending) return;
    setSending(true);
    try {
      await bridge.sendClipboard(props.deviceId, text);
      sendChord(['ControlLeft', 'KeyV'], false);
      setText('');
    } catch (error) { notify(errorText(error)); }
    finally { setSending(false); }
  }

  async function changeOrientation() {
    const landscape = matchMedia('(orientation: landscape)').matches;
    const next = landscape ? 2 : 1;
    try {
      if (isNative) await bridge.androidOrientation(next);
      setOrientation(next);
    } catch (error) { notify(errorText(error)); }
  }

  async function toggleFullscreen() {
    const next = !fullscreen;
    try {
      if (isNative) await bridge.androidFullscreen(next);
      setFullscreen(next);
    } catch (error) { notify(errorText(error)); }
  }

  const showKeys = keys && props.enabled;
  const showInput = keyboard && props.enabled;
  const displayIndex = props.displays.some((display) => display.index === props.selectedDisplay)
    ? props.selectedDisplay : (props.displays.find((display) => display.primary) ?? props.displays[0])?.index;

  return <div className="android-remote-controls" data-keys={showKeys} data-keyboard={showInput} data-expanded={expanded}>
    <div className="android-session-stat" data-collapsed={!status}>
      <button type="button" className="android-session-status-toggle" aria-expanded={status}
        aria-label={status ? '折叠连接状态' : '展开连接状态'} onClick={() => { touchFeedback(); setStatus(!status); }}>
        <span className="android-session-led" />
        {status && <>
          <strong title={props.name}>{props.name}</strong>
          <span className="mono">{Math.round(props.fps)} FPS</span>
          <span className="mono">{Math.round(props.latency)} ms</span>
          <span>{props.mode === 'trackpad' ? '触控板' : '直触'}</span>
          {props.readOnly && <span>只读</span>}
        </>}
      </button>
      {status && props.scale > 1 && <button type="button" className="android-session-scale mono" aria-label="复位缩放至 1 倍"
        onClick={() => { touchFeedback(); props.resetZoom(); }}>{Number(props.scale.toFixed(1))}×</button>}
    </div>

    {expanded && <section className="android-remote-panel" aria-label="全局控制面板" id="android-remote-panel">
      <header><h2>全局控制</h2><button type="button" aria-label="收起全局控制" onClick={() => setExpanded(false)}><X size={20} /></button></header>
      <div className="android-remote-panel-body">
        <fieldset>
          <legend>触控与视角</legend>
          <div className="android-control-grid">
            <ControlButton active={props.mode === 'trackpad'} onClick={() => props.setMode('trackpad')}><Mouse size={17} />触控板</ControlButton>
            <ControlButton active={props.mode === 'direct'} onClick={() => props.setMode('direct')}><Smartphone size={17} />直接触控</ControlButton>
            <ControlButton disabled={!props.enabled} onClick={() => {
              void props.send({ MouseButton: { button: 'Right', pressed: true } });
              void props.send({ MouseButton: { button: 'Right', pressed: false } });
              setExpanded(false);
            }}><Mouse size={17} />右键单击</ControlButton>
            <ControlButton active={props.actualSize} onClick={props.toggleActualSize}><Maximize size={17} />{props.actualSize ? '适应画面' : '画面 1:1'}</ControlButton>
            <ControlButton disabled={props.scale === 1} onClick={props.resetZoom}><RotateCcw size={17} />复位缩放</ControlButton>
            <ControlButton active={fullscreen} onClick={() => void toggleFullscreen()}><Fullscreen size={17} />{fullscreen ? '退出全屏' : '沉浸全屏'}</ControlButton>
            <ControlButton onClick={() => void changeOrientation()}><Smartphone size={17} />{orientation === 1 ? '切换竖屏' : orientation === 2 ? '切换横屏' : '横竖屏切换'}</ControlButton>
            <ControlButton disabled={!props.enabled} active={showInput} onClick={() => showKeyboard(!showInput)}><Keyboard size={17} />系统键盘</ControlButton>
            <ControlButton disabled={!props.enabled} active={showKeys} onClick={toggleKeys}><Keyboard size={17} />快捷键条</ControlButton>
          </div>
        </fieldset>
        <fieldset>
          <legend>画质与显示</legend>
          <div className="android-control-segment" role="group" aria-label="帧率">
            {[30, 60, 120].map((fps) => <ControlButton key={fps} active={props.targetFps === fps}
              disabled={!props.remote} onClick={() => props.setTargetFps(fps)}>{fps} FPS</ControlButton>)}
          </div>
          <div className="android-control-segment" role="group" aria-label="超级屏分辨率">
            {resolutions.map(([preset, label]) => <ControlButton key={preset} active={props.resolution === preset}
              disabled={!props.remote} onClick={() => props.setResolution(preset)}>{label}</ControlButton>)}
          </div>
          {props.displays.length > 1 && <div className="android-control-segment" role="group" aria-label="显示器">
            {props.displays.map((display, index) => <ControlButton key={display.index} active={displayIndex === display.index}
              onClick={() => props.selectDisplay(display.index)}><Monitor size={16} />显示器 {index + 1}</ControlButton>)}
          </div>}
          <div className="android-control-grid">
            <ControlButton active={rdOpts.sharp444} disabled={optionsPending} onClick={() => void toggleDesktopOption('sharp444')}>4:4:4 锐利色彩</ControlButton>
            <ControlButton active={rdOpts.vdd} disabled={optionsPending} onClick={() => void toggleDesktopOption('vdd')}>自适应虚拟屏</ControlButton>
            <ControlButton active={props.wireless} disabled={!props.remote} onClick={props.toggleWireless}><PanelsTopLeft size={17} />无线副屏</ControlButton>
            <ControlButton active={rdOpts.hud} onClick={() => { void toggleDesktopOption('hud'); setExpanded(false); }}><Activity size={17} />性能 HUD</ControlButton>
          </div>
        </fieldset>
        <fieldset>
          <legend>音频、隐私与协作</legend>
          <div className="android-control-grid">
            <ControlButton active={props.audio} disabled={!props.remote} onClick={props.toggleAudio}><Volume2 size={17} />远端声音</ControlButton>
            <ControlButton active={props.mic} disabled={!props.enabled} onClick={props.toggleMic}><Mic size={17} />麦克风透传</ControlButton>
            <ControlButton active={rdOpts.privacy} disabled={optionsPending} onClick={() => void toggleDesktopOption('privacy')}><Shield size={17} />隐私黑屏</ControlButton>
            <ControlButton active={props.clipboard} disabled={!props.remote} onClick={props.toggleClipboard}><Clipboard size={17} />剪贴板同步</ControlButton>
            <ControlButton active={props.keyboardLocked} disabled={!props.enabled} onClick={props.toggleKeyboardLock}><LockKeyhole size={17} />键盘锁定</ControlButton>
            <ControlButton active={props.readOnly} disabled={!props.canToggleReadOnly} onClick={props.toggleReadOnly}><Shield size={17} />只读</ControlButton>
            <ControlButton onClick={() => { setExpanded(false); void toggleDesktopOption('file'); }}><FileUp size={17} />文件快传</ControlButton>
            <ControlButton onClick={() => { setExpanded(false); props.toggleMacros(); }}><Keyboard size={17} />宏键盘</ControlButton>
          </div>
          {props.androidPeer && <div className="android-control-segment" role="group" aria-label="远端 Android 导航">
            <ControlButton disabled={!props.enabled} onClick={() => { sendChord(['BrowserBack'], false); setExpanded(false); }}><ArrowLeft size={16} />返回</ControlButton>
            <ControlButton disabled={!props.enabled} onClick={() => { sendChord(['Home'], false); setExpanded(false); }}><Smartphone size={16} />主页</ControlButton>
            <ControlButton disabled={!props.enabled} onClick={() => { sendChord(['End'], false); setExpanded(false); }}><Square size={16} />多任务</ControlButton>
          </div>}
        </fieldset>
        <footer><button type="button" disabled={sessionPending} onClick={() => { touchFeedback(); void disconnect(); }}>
          <Power size={18} />断开远程连接
        </button></footer>
      </div>
    </section>}

    {showInput && <form className="android-remote-keyboard" onSubmit={(event) => { event.preventDefault(); void submitText(); }}>
      <input autoFocus autoComplete="off" aria-label="远端文字输入" placeholder="输入文字后发送" value={text}
        onChange={(event) => setText(event.target.value)} />
      <button type="submit" disabled={!text || sending}>发送</button>
      <button type="button" aria-label="关闭系统键盘" onClick={() => showKeyboard(false)}><X size={18} /></button>
    </form>}
    {showKeys && <div className="android-pc-keybar" role="toolbar" aria-label="PC 快捷键">
      <div className="android-pc-key-scroll">
        <ControlButton active={showInput} onClick={() => showKeyboard(!showInput)}><Keyboard size={17} />系统键盘</ControlButton>
        {modifiers.map(([label, code]) => <ControlButton key={code} active={sticky.includes(code)}
          onClick={() => setSticky((current) => current.includes(code) ? current.filter((key) => key !== code) : [...current, code])}>{label}</ControlButton>)}
        {pcKeys.map(([label, ...codes]) => <button key={label} type="button" className="android-remote-button" onClick={() => sendChord(codes)}>{label}</button>)}
      </div>
      <button type="button" aria-label="收起快捷键条" onClick={toggleKeys}><X size={17} /></button>
    </div>}
    <div className="android-float-track" ref={track}>
      <button type="button" className="android-remote-ball" data-idle={idle && !expanded} data-dragging={dragging}
        style={{ '--dock-x': dock.x, '--dock-y': dock.y } as CSSProperties}
        aria-label={expanded ? '收起全局控制' : '展开全局控制'} aria-expanded={expanded} aria-controls={expanded ? 'android-remote-panel' : undefined}
        onPointerDown={(event) => {
          if (drag.current || event.button !== 0) return;
          skipClick.current = false;
          drag.current = { id: event.pointerId, x: event.clientX, y: event.clientY, moved: false };
          event.currentTarget.setPointerCapture(event.pointerId);
          wakeBall();
        }}
        onPointerMove={(event) => {
          const start = drag.current;
          if (!start || start.id !== event.pointerId) return;
          if (!start.moved && Math.hypot(event.clientX - start.x, event.clientY - start.y) < 7) return;
          start.moved = true;
          setDragging(true);
          moveBall(event, false);
        }}
        onPointerUp={(event) => {
          if (drag.current?.id !== event.pointerId) return;
          skipClick.current = drag.current.moved;
          drag.current = undefined;
          setDragging(false);
          if (skipClick.current) moveBall(event, true);
          wakeBall();
        }}
        onLostPointerCapture={() => {
          if (!drag.current) return;
          skipClick.current = drag.current.moved;
          drag.current = undefined;
          setDragging(false);
          setDock((current) => ({ ...current, x: Number(current.x >= 0.5) }));
        }}
        onClick={(event) => {
          if (event.detail && skipClick.current) return;
          wakeBall();
          touchFeedback();
          if (!expanded) setKeyboard(false);
          setExpanded(!expanded);
        }}>{expanded ? <X size={21} /> : <SlidersHorizontal size={21} />}</button>
    </div>
  </div>;
}
