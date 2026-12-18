import { useEffect, useRef, useState } from 'react';
import { Maximize2, X } from 'lucide-react';
import { bridge, errorText } from '../lib/tauriBridge';
import { useRemoteInput } from '../lib/useRemoteInput';
import { CanvasVideoRenderer } from '../lib/videoRenderer';

const ignoreKeyboardUnlock = () => {};

export function PipDesktopView({ deviceId }: { deviceId: string }) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const [status, setStatus] = useState('同步画面中…');
  const { onKeyDown: _keyDown, onKeyUp: _keyUp, ...input } =
    useRemoteInput(deviceId, !!deviceId, false, ignoreKeyboardUnlock);

  useEffect(() => {
    const target = canvasRef.current;
    if (!target || !deviceId) return;
    const ctx = target.getContext('2d', { alpha: false });
    if (!ctx) return;
    let active = true;
    let dispose: (() => void) | undefined;

    const renderer = new CanvasVideoRenderer(target, ctx, {
      onDecoded: () => { if (active) setStatus(''); },
      onFallback: () => {
        if (active) void bridge.setDesktopCodec(deviceId, false, 60).catch((error) => {
          if (active) setStatus(errorText(error));
        });
      },
      onNeedKeyframe: () => { if (active) void bridge.requestDesktopKeyframe(deviceId).catch(() => {}); },
      onError: (msg) => { if (active) setStatus(msg); },
    });

    const lockListener = bridge.lockChanged(({ locked }) => {
      if (active && locked) {
        renderer.dispose();
        setStatus('桌面已锁定');
      }
    });
    void bridge.subscribeDesktopFrames(deviceId, (buffer) => {
      if (active) renderer.pushFrame(buffer);
    }).then((stop) => {
      if (!active) { stop(); return; }
      dispose = stop;
    }).catch((error) => { if (active) setStatus(errorText(error)); });

    return () => {
      active = false;
      dispose?.();
      renderer.dispose();
      void lockListener.then((stop) => stop()).catch(() => {});
    };
  }, [deviceId]);

  return <div className="pip-shell">
    <div className="pip-bar" data-tauri-drag-region>
      <span className="pip-title mono" data-tauri-drag-region>Miryn 小窗 · {deviceId}</span>
      <div className="pip-actions">
        <button type="button" className="pip-btn" title="返回主窗口" aria-label="返回主窗口" onClick={() => void bridge.closePipWindow()}>
          <Maximize2 size={12} />
        </button>
        <button type="button" className="pip-btn" title="关闭小窗" aria-label="关闭小窗" onClick={() => void bridge.closePipWindow()}>
          <X size={12} />
        </button>
      </div>
    </div>
    <div className="pip-stage">
      <canvas
        ref={canvasRef}
        className="pip-canvas"
        {...input}
      />
      {status && <div className="pip-status">{status}</div>}
    </div>
  </div>;
}
