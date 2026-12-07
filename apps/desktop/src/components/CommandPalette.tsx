import { useEffect, useRef, useState } from 'react';
import { Search } from 'lucide-react';
import { parseSmartTarget, type Device } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';
import { dotClass } from './DevicesView';

type Entry = { kind: 'target'; parsed: NonNullable<ReturnType<typeof parseSmartTarget>> } | { kind: 'device'; device: Device };

export function CommandPalette() {
  const open = useMirynStore((state) => state.cmdOpen);
  return open ? <Palette /> : null;
}

function Palette() {
  const { devices, wake, connect, notify, openBridge } = useMirynStore();
  const [query, setQuery] = useState('');
  const [selected, setSelected] = useState(0);
  const list = useRef<HTMLDivElement>(null);
  const q = query.trim().toLowerCase();
  const parsed = parseSmartTarget(query);
  const entries: Entry[] = devices
    .filter((device) => !q || [device.name, device.os, device.code].some((part) => part.toLowerCase().includes(q)))
    .map((device) => ({ kind: 'device', device }));
  if (parsed) entries.unshift({ kind: 'target', parsed });
  const cursor = Math.min(selected, Math.max(0, entries.length - 1));
  useEffect(() => {
    list.current?.querySelector('.selected')?.scrollIntoView({ block: 'nearest' });
  }, [cursor]);
  const close = () => useMirynStore.setState({ cmdOpen: false });

  function execute(entry: Entry | undefined) {
    if (!entry) return;
    close();
    if (entry.kind === 'target') {
      const target = entry.parsed;
      const local = target.kind === 'device' ? devices.find((device) => device.source === 'local' && device.id === target.id) : undefined;
      if (local) connect(local, local.hasDesktop ? 'desktop' : 'ssh');
      else openBridge({ input: target.input });
      return;
    }
    const { device } = entry;
    if (device.status === 'offline') void wake(device);
    else if (device.hasDesktop || device.hasSsh) void connect(device, device.hasDesktop ? 'desktop' : 'ssh');
    else notify('该设备尚未提供连接通道');
  }

  return <div className="overlay-backdrop open-modal" id="cmd-overlay" onClick={(event) => { if (event.target === event.currentTarget) close(); }}>
    <div className="cmd-modal" role="dialog" aria-modal="true" aria-label="快速连接与设备搜索">
      <div className="cmd-head">
        <Search size={15} className="shrink-0" style={{ color: 'var(--text-muted)' }} />
        <input type="text" className="cmd-input" autoFocus autoComplete="off" aria-label="搜索设备"
          placeholder="设备名、IP、指令码、即时链接或设备码" value={query} onChange={(event) => { setQuery(event.target.value); setSelected(0); }}
          onKeyDown={(event) => {
            if (event.nativeEvent.isComposing || !entries.length) return;
            if (event.key === 'Enter') { event.preventDefault(); execute(entries[cursor]); }
            if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
              event.preventDefault();
              setSelected((cursor + entries.length + (event.key === 'ArrowDown' ? 1 : -1)) % entries.length);
            }
          }} />
        <span className="kbd mono">ESC</span>
      </div>
      <div className="cmd-list" ref={list}>
        {!entries.length && <div className="text-center" style={{ padding: 18, fontSize: 12, color: 'var(--text-muted)' }}>未找到匹配设备。可输入 IP、指令码、即时链接或设备码</div>}
        {entries.map((entry, index) => <button type="button" key={entry.kind === 'target' ? 'target' : entry.device.id}
          className={index === cursor ? 'cmd-item selected' : 'cmd-item'} onClick={() => execute(entry)}>
          {entry.kind === 'target' ? <>
            <span className="cmd-target">{entry.parsed.label} <strong className="mono">{entry.parsed.code}</strong></span>
            <span className="kbd mono">Enter</span>
          </> : <>
            <span className="flex items-center gap-2 min-w-0">
              <span className={`dot ${dotClass(entry.device)}`} />
              <strong style={{ fontWeight: 600 }}>{entry.device.name}</strong>
              <span className="mono" style={{ fontSize: 11, color: 'var(--text-muted)' }}>{entry.device.code}</span>
            </span>
            <span className="mono shrink-0" style={{ fontSize: 11, color: 'var(--text-secondary)' }}>
              {entry.device.status === 'offline' ? 'WOL 唤醒' : entry.device.hasDesktop ? '远程桌面' : entry.device.hasSsh ? 'SSH 终端' : '组网设备'}
            </span>
          </>}
        </button>)}
      </div>
    </div>
  </div>;
}
