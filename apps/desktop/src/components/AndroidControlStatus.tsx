import { useEffect, useState } from 'react';
import { bridge, errorText } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';

export function AndroidControlStatus() {
  const [status, setStatus] = useState({ capture: false, accessibility: false });
  const { hostRunning, notify } = useMirynStore();
  useEffect(() => {
    let mounted = true;
    let dispose: (() => void) | undefined;
    const refresh = () => void bridge.androidControlStatus().then((value) => {
      if (mounted) setStatus(value);
    }).catch(() => {});
    refresh();
    void bridge.androidControlChanged(refresh).then((stop) => {
      if (mounted) { dispose = stop; refresh(); } else stop();
    }).catch(() => {});
    return () => { mounted = false; dispose?.(); };
  }, []);
  return <div className="android-control-status">
    <div className="local-host-toggle">
      <span>录屏权限</span>
      <button className="copy-mini-btn" disabled={!hostRunning && !status.capture} aria-pressed={status.capture}
        onClick={() => void bridge.androidCapture(!status.capture).catch((error) => notify(errorText(error)))}>
        {status.capture ? '已开启 · 停止' : '申请录屏'}
      </button>
    </div>
    <div className="local-host-toggle">
      <span>无障碍控制</span>
      <button className="copy-mini-btn" onClick={() => void bridge.androidAccessibility().catch((error) => notify(errorText(error)))}>
        {status.accessibility ? '已开启 · 管理' : '前往设置'}
      </button>
    </div>
  </div>;
}
