import { useEffect, useRef, type KeyboardEvent, type PointerEvent, type WheelEvent } from 'react';
import { bridge, type DesktopInput, type MouseButton } from './tauriBridge';

const buttons: MouseButton[] = ['Left', 'Middle', 'Right', 'Back', 'Forward'];

function position(event: PointerEvent<HTMLCanvasElement>, clamp: boolean): DesktopInput | undefined {
  const canvas = event.currentTarget;
  const bounds = canvas.getBoundingClientRect();
  if (!canvas.width || !canvas.height || !bounds.width || !bounds.height) return;
  // Canvas layout uses centered object-fit: contain. Normalize the displayed bitmap only.
  const scale = Math.min(bounds.width / canvas.width, bounds.height / canvas.height);
  const width = canvas.width * scale;
  const height = canvas.height * scale;
  const left = bounds.left + (bounds.width - width) / 2;
  const top = bounds.top + (bounds.height - height) / 2;
  const x = (event.clientX - left) / width;
  const y = (event.clientY - top) / height;
  if (!clamp && (x < 0 || x > 1 || y < 0 || y > 1)) return;
  const normalize = (value: number) => Math.round(Math.min(1, Math.max(0, value)) * 65535);
  return { MouseMove: { x: normalize(x), y: normalize(y), normalized: true } };
}

export function useRemoteInput(
  deviceId: string,
  enabled: boolean,
  locked: boolean,
  unlock: () => void,
  onError?: (error: unknown) => void,
  onBeforePaste?: () => Promise<void>,
) {
  const pending = useRef<DesktopInput>();
  const moving = useRef(false);
  const writes = useRef(Promise.resolve());
  const keys = useRef(new Set<string>());
  const pressed = useRef(new Set<MouseButton>());
  const uncaptured = useRef(new Set<number>());
  const lastErrorAt = useRef(0);
  const positioningFailed = useRef(false);
  const skippedPresses = useRef(new Set<MouseButton>());
  const beforePasteRef = useRef(onBeforePaste);
  beforePasteRef.current = onBeforePaste;

  function send(event: DesktopInput) {
    const result = writes.current.then(async () => {
      if ('MouseButton' in event) {
        const { button, pressed: down } = event.MouseButton;
        if (down && positioningFailed.current) {
          skippedPresses.current.add(button);
          return;
        }
        if (!down && skippedPresses.current.delete(button)) return;
      }
      await bridge.desktopInput(event, deviceId);
      if ('MouseMove' in event) positioningFailed.current = false;
    });
    writes.current = result.catch((error) => {
      if ('MouseMove' in event) positioningFailed.current = true;
      if (onError) {
        const now = Date.now();
        if (now - lastErrorAt.current >= 3000) {
          lastErrorAt.current = now;
          onError(error);
        }
      }
    });
    return writes.current;
  }

  function flushMove() {
    const event = pending.current;
    pending.current = undefined;
    if (event) return send(event);
  }

  function move(event: PointerEvent<HTMLCanvasElement>) {
    pending.current = position(event, pressed.current.size !== 0);
    if (moving.current || !pending.current) return;
    moving.current = true;
    void (async () => {
      while (pending.current) {
        await flushMove();
        await new Promise<void>((resolve) => window.setTimeout(resolve, 32));
      }
      moving.current = false;
    })();
  }

  function mouse(event: PointerEvent<HTMLCanvasElement>, down: boolean) {
    const button = buttons[event.button];
    if (!button) return;
    const point = position(event, !down || pressed.current.size !== 0);
    if (down) {
      if (!point) return;
      event.currentTarget.focus({ preventScroll: true });
      try {
        event.currentTarget.setPointerCapture(event.pointerId);
      } catch {
        uncaptured.current.add(event.pointerId);
      }
      pressed.current.add(button);
    } else {
      uncaptured.current.delete(event.pointerId);
      if (!pressed.current.delete(button)) return;
    }
    event.preventDefault();
    pending.current = point;
    void flushMove();
    void send({ MouseButton: { button, pressed: down } });
  }

  function key(event: globalThis.KeyboardEvent, down: boolean) {
    if (!event.code || event.isComposing || event.defaultPrevented) return;
    event.preventDefault();
    if (down) keys.current.add(event.code);
    else if (!keys.current.delete(event.code)) return;
    if (down && event.code === 'KeyV' && event.ctrlKey && !event.altKey && !event.metaKey) {
      const syncPaste = beforePasteRef.current;
      if (syncPaste) {
        writes.current = writes.current.then(() =>
          Promise.race([
            syncPaste().catch(() => {}),
            new Promise<void>((resolve) => window.setTimeout(resolve, 250)),
          ]),
        );
      }
    }
    void send({ Key: { code: event.code, pressed: down, ctrl: event.ctrlKey, alt: event.altKey, shift: event.shiftKey, meta: event.metaKey } });
  }

  function releasePointer() {
    pending.current = undefined;
    uncaptured.current.clear();
    for (const button of pressed.current) void send({ MouseButton: { button, pressed: false } });
    pressed.current.clear();
  }

  function release() {
    releasePointer();
    for (const code of keys.current) void send({ Key: { code, pressed: false, ctrl: false, alt: false, shift: false, meta: false } });
    keys.current.clear();
  }

  useEffect(() => {
    if (!enabled) return;
    const endOutside = (event: globalThis.PointerEvent) => {
      if (uncaptured.current.has(event.pointerId)) releasePointer();
    };
    window.addEventListener('pointerup', endOutside);
    window.addEventListener('pointercancel', endOutside);
    window.addEventListener('blur', release);
    const releaseHidden = () => { if (document.hidden) release(); };
    document.addEventListener('visibilitychange', releaseHidden);
    return () => {
      window.removeEventListener('pointerup', endOutside);
      window.removeEventListener('pointercancel', endOutside);
      window.removeEventListener('blur', release);
      document.removeEventListener('visibilitychange', releaseHidden);
      release();
    };
  }, [enabled, deviceId]);

  useEffect(() => {
    if (!enabled || !locked) return;
    const capture = (event: globalThis.KeyboardEvent) => {
      if (event.target instanceof HTMLElement && event.target.closest('.android-remote-keyboard')) return;
      if (event.isComposing) return;
      const down = event.type === 'keydown';
      if (down && event.ctrlKey && event.altKey && event.shiftKey &&
          /^(Control|Alt|Shift)(Left|Right)$/.test(event.code)) {
        event.preventDefault();
        event.stopPropagation();
        release();
        unlock();
        return;
      }
      key(event, down);
      event.stopPropagation();
    };
    window.addEventListener('keydown', capture, true);
    window.addEventListener('keyup', capture, true);
    return () => {
      window.removeEventListener('keydown', capture, true);
      window.removeEventListener('keyup', capture, true);
      release();
    };
  }, [deviceId, enabled, locked, unlock]);

  if (!enabled) return {};
  return {
    onPointerMove: move,
    onPointerDown: (event: PointerEvent<HTMLCanvasElement>) => mouse(event, true),
    onPointerUp: (event: PointerEvent<HTMLCanvasElement>) => mouse(event, false),
    onPointerCancel: releasePointer,
    onLostPointerCapture: releasePointer,
    onContextMenu: (event: React.MouseEvent<HTMLCanvasElement>) => event.preventDefault(),
    onWheel: (event: WheelEvent<HTMLCanvasElement>) => {
      const multiplier = event.deltaMode === 1 ? 40 : event.deltaMode === 2 ? 120 : 1;
      void send({ MouseWheel: { dx: Math.round(event.deltaX * multiplier), dy: -Math.round(event.deltaY * multiplier) } });
    },
    onKeyDown: (event: KeyboardEvent<HTMLCanvasElement>) => key(event.nativeEvent, true),
    onKeyUp: (event: KeyboardEvent<HTMLCanvasElement>) => key(event.nativeEvent, false),
    onBlur: release,
  };
}
