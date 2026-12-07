import { useEffect, useRef, useState } from 'react';
import { Terminal } from '@xterm/xterm';
import { FitAddon } from '@xterm/addon-fit';
import '@xterm/xterm/css/xterm.css';
import { bridge, errorText, isNative, type SshExit, type SshOutput } from '../lib/tauriBridge';
import { useMirynStore, type Session } from '../stores/useMirynStore';

const quickCommands = ['neofetch', 'ip a', 'top', 'ls'];

export function SshTerminalView({ session, visible }: { session: Session; visible: boolean }) {
  const { device, bridgeOptions } = session;
  const target = useRef<HTMLDivElement>(null);
  const terminalRef = useRef<Terminal>();
  const sendRef = useRef<(data: string) => void>();
  const closeRef = useRef<() => Promise<void>>();
  const [command, setCommand] = useState('');
  const [ready, setReady] = useState(false);
  const [route, setRoute] = useState('');

  useEffect(() => {
    const mount = target.current;
    if (!mount) return;
    const terminal = new Terminal({
      cursorBlink: true, fontSize: 12.5, lineHeight: 1.45, scrollback: 4000,
      fontFamily: 'ui-monospace, "Cascadia Code", Consolas, monospace',
      theme: { background: '#0B0D12', foreground: '#E4E4E7', cursor: '#10B981', green: '#10B981' },
    });
    const fit = new FitAddon();
    terminal.loadAddon(fit);
    terminal.open(mount);
    terminalRef.current = terminal;
    terminal.attachCustomKeyEventHandler((event) => !(event.ctrlKey && event.key.toLowerCase() === 'k'));
    let alive = true;
    let sessionId: string | undefined;
    const early: (SshOutput | SshExit)[] = [];
    const unlisten: (() => void)[] = [];
    let writes = Promise.resolve();
    let size = { cols: 0, rows: 0 };

    function report(error: unknown) {
      if (alive) useMirynStore.getState().notify(errorText(error));
    }

    function receive(event: SshOutput | SshExit) {
      if (!alive) return;
      if (!sessionId) {
        if (early.length < 128) early.push(event);
        return;
      }
      if (event.sessionId !== sessionId) return;
      if ('data' in event) terminal.write(Uint8Array.from(event.data));
      else {
        sessionId = undefined;
        setReady(false);
        void useMirynStore.getState().disconnect();
      }
    }

    const adjust = () => {
      if (!alive || !mount.clientWidth || !mount.clientHeight) return;
      fit.fit();
      const { cols, rows } = terminal;
      if (sessionId && (size.cols !== cols || size.rows !== rows)) {
        size = { cols, rows };
        void bridge.sshResize(sessionId, cols, rows).catch(report);
      }
    };

    sendRef.current = (data) => {
      if (!sessionId) return;
      const id = sessionId;
      writes = writes.then(() => alive && id === sessionId ? bridge.sshWrite(id, data) : undefined).catch(report);
    };
    closeRef.current = async () => {
      const id = sessionId;
      sessionId = undefined;
      if (id) await bridge.sshClose(id);
    };
    const input = terminal.onData((data) => sendRef.current?.(data));
    const observer = new ResizeObserver(adjust);
    observer.observe(mount);
    void (async () => {
      for (const subscribe of [bridge.sshOutput, bridge.sshExit]) {
        const dispose = await subscribe(receive);
        if (!alive) { dispose(); return; }
        unlisten.push(dispose);
      }
      adjust();
      size = { cols: terminal.cols, rows: terminal.rows };
      const { sessionId: id, route } = await bridge.sshOpen(device, size.cols, size.rows, bridgeOptions);
      if (!alive) { await bridge.sshClose(id); return; }
      sessionId = id;
      setReady(true);
      setRoute(route);
      useMirynStore.getState().finishSsh(session);
      for (const event of early.splice(0)) receive(event);
      adjust();
      if (mount.clientWidth) terminal.focus();
    })().catch((error) => {
      if (!alive) return;
      useMirynStore.getState().finishSsh(session, errorText(error));
    });

    return () => {
      alive = false;
      observer.disconnect();
      input.dispose();
      for (const dispose of unlisten) dispose();
      if (sessionId) void bridge.sshClose(sessionId).catch(() => {});
      sendRef.current = undefined;
      closeRef.current = undefined;
      terminalRef.current = undefined;
      terminal.dispose();
    };
  }, [session, device, bridgeOptions]);

  useEffect(() => {
    if (visible && ready) terminalRef.current?.focus();
  }, [visible, ready]);

  async function exit() {
    try {
      await closeRef.current?.();
      await useMirynStore.getState().disconnect();
    } catch (error) { useMirynStore.getState().notify(errorText(error)); }
  }

  function run(value: string) {
    if (ready && value.trim()) {
      sendRef.current?.(value + '\r');
      terminalRef.current?.focus();
    }
  }

  return <section className={visible ? 'view flush active' : 'view flush'} id="view-ssh">
    <div className="ssh-container">
      <div className="ssh-bar">
        <div className="ssh-meta mono">
          <span className={ready ? 'dot online' : 'dot offline'} />
          <strong style={{ color: '#F4F4F5' }}>{device.name} ({device.code})</strong>
          <span style={{ color: '#71717A' }}>|</span>
          <span style={{ color: '#10B981' }}>{route === '本机 PTY' ? route : route ? `Tunnel: ${route}` : '正在连接…'}</span>
        </div>
        <div className="ssh-chip-bar">
          {quickCommands.map((name) => <button type="button" className="ssh-chip mono" key={name} disabled={!ready} onClick={() => run(name)}>{name}</button>)}
          <button type="button" className="rd-disconnect" style={{ height: 25, padding: '0 10px' }} onClick={() => void exit()}>退出</button>
        </div>
      </div>
      <div className="ssh-output mono ssh-xterm">
        <div ref={target} className="ssh-xterm-host" />
      </div>
      <form className="ssh-input-row" onSubmit={(event) => { event.preventDefault(); run(command); setCommand(''); }}>
        <span className="ssh-prompt mono">{isNative ? 'PTY ›' : `root@${device.name}:~#`}</span>
        <input className="ssh-input mono" aria-label="终端命令" placeholder="输入命令 (help, ls, neofetch, ip a, top, clear, exit)..."
          autoComplete="off" value={command} onChange={(event) => setCommand(event.target.value)} disabled={!ready} />
      </form>
    </div>
  </section>;
}
