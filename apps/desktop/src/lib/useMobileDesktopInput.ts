import { useEffect, useRef, useState, type PointerEvent } from 'react';
import { bridge, isAndroid, type DesktopInput, type MouseButton } from './tauriBridge';

type Point = { x: number; y: number };
type Viewport = Point & { scale: number };
type Touch = Point & { start: Point; when: number; sampleAt: number };
type Pair = {
  start: Point; last: Point; origin: Point; distance: number;
  viewport: Viewport; pinching: boolean; moved: boolean;
};
type Velocity = Point & { at: number };
export type TouchMode = 'trackpad' | 'direct';
const fit: Viewport = { x: 0, y: 0, scale: 1 };
const center: Point = { x: 0.5, y: 0.5 };
const zero: Velocity = { x: 0, y: 0, at: 0 };
const clamp = (value: number, limit: number) => Math.max(-limit, Math.min(limit, value));
const unit = (value: number) => Math.max(0, Math.min(1, value));
const distance = (a: Point, b: Point) => Math.hypot(a.x - b.x, a.y - b.y);
const midpoint = (a: Point, b: Point) => ({ x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 });

export function touchFeedback() {
  if (!isAndroid) return;
  try { navigator.vibrate?.(10); } catch { /* Some WebViews restrict vibration. */ }
}

function bitmap(canvas: HTMLCanvasElement) {
  const rect = canvas.getBoundingClientRect();
  const ratio = Math.min(rect.width / canvas.width, rect.height / canvas.height);
  const width = canvas.width * ratio;
  const height = canvas.height * ratio;
  return { width, height, x: rect.left + (rect.width - width) / 2, y: rect.top + (rect.height - height) / 2 };
}

const TAP_MAX_MS = 450;
const TAP_SLOP_PX = 8;
const MIN_SCALE = 0.5;
const MAX_SCALE = 4;

function settle(canvas: HTMLCanvasElement, view: Viewport, elastic: boolean): Viewport {
  const scale = Math.max(MIN_SCALE, Math.min(MAX_SCALE, view.scale));
  const xLimit = Math.max(0, canvas.clientWidth * (scale - 1) / 2);
  const yLimit = Math.max(0, canvas.clientHeight * (scale - 1) / 2);
  const x = clamp(view.x, xLimit);
  const y = clamp(view.y, yLimit);
  return {
    scale,
    x: elastic && scale > 1 ? x + clamp((view.x - x) * 0.22, 44) : x,
    y: elastic && scale > 1 ? y + clamp((view.y - y) * 0.22, 44) : y,
  };
}

function smoothVelocity(previous: Velocity, dx: number, dy: number, now: number): Velocity {
  const delta = Math.max(4, Math.min(40, now - previous.at));
  const weight = previous.at && now - previous.at < 55 ? 0.55 : 1;
  return {
    x: previous.x * (1 - weight) + dx / delta * weight,
    y: previous.y * (1 - weight) + dy / delta * weight,
    at: now,
  };
}

export function useMobileDesktopInput(deviceId: string, enabled: boolean, mode: TouchMode, onError?: (error: unknown) => void) {
  const [viewport, setViewport] = useState(fit);
  const [cursor, setCursor] = useState<Point | null>(null);
  const input = useRef({
    contacts: new Map<number, Touch>(),
    pair: undefined as Pair | undefined,
    point: center,
    view: fit,
    moved: false,
    dragging: false,
    suppress: false,
    lastTap: 0,
    pointer: zero,
    wheel: zero,
    momentum: undefined as 'pointer' | 'wheel' | undefined,
    snap: false,
    lastFrame: 0,
    frame: 0,
    canvas: null as HTMLCanvasElement | null,
    movePending: false,
    wheelPending: 0,
    viewPending: false,
  }).current;
  const output = useRef({
    queue: [] as DesktopInput[], sending: false, held: new Set<MouseButton>(), lastError: -Infinity,
  }).current;

  function report(error: unknown) {
    const now = performance.now();
    if (now - output.lastError < 3000) return;
    output.lastError = now;
    onError?.(error);
  }

  async function drain() {
    if (output.sending) return;
    output.sending = true;
    try {
      while (output.queue.length) {
        const event = output.queue.shift()!;
        // Count an in-flight press before awaiting IPC so reset can pair it with a release.
        if ('MouseButton' in event) {
          if (event.MouseButton.pressed) output.held.add(event.MouseButton.button);
          else output.held.delete(event.MouseButton.button);
        }
        try {
          await bridge.desktopInput(event, deviceId);
        } catch (error) {
          if ('MouseButton' in event && !event.MouseButton.pressed) output.held.add(event.MouseButton.button);
          // Never click the previous cursor location after a failed positioning request.
          if ('MouseMove' in event) reset();
          report(error);
        }
      }
    } finally { output.sending = false; }
  }

  function stageMotion() {
    if (input.movePending) {
      const event: DesktopInput = { MouseMove: {
        x: Math.round(input.point.x * 65535), y: Math.round(input.point.y * 65535), normalized: true,
      } };
      const tail = output.queue.at(-1);
      if (tail && 'MouseMove' in tail) output.queue[output.queue.length - 1] = event;
      else output.queue.push(event);
      input.movePending = false;
    }
    const wheel = Math.trunc(input.wheelPending);
    if (wheel) {
      const tail = output.queue.at(-1);
      if (tail && 'MouseWheel' in tail) tail.MouseWheel.dy = clamp(tail.MouseWheel.dy + wheel, 720);
      else output.queue.push({ MouseWheel: { dx: 0, dy: clamp(wheel, 720) } });
      input.wheelPending -= wheel;
    }
  }

  function send(event: DesktopInput) {
    stageMotion();
    output.queue.push(event);
    return drain();
  }

  function button(pressed: boolean, name: MouseButton = 'Left') {
    void send({ MouseButton: { button: name, pressed } });
  }

  function moveTo(x: number, y: number) {
    const next = { x: unit(x), y: unit(y) };
    if (next.x === input.point.x && next.y === input.point.y) return;
    input.point = next;
    input.movePending = true;
  }

  function drawCursor(canvas: HTMLCanvasElement) {
    if (mode !== 'trackpad') return;
    const parent = canvas.parentElement?.getBoundingClientRect();
    const image = bitmap(canvas);
    if (!parent || !image.width || !image.height) return;
    setCursor({ x: image.x - parent.left + input.point.x * image.width, y: image.y - parent.top + input.point.y * image.height });
  }

  function schedule() {
    if (!input.frame && !document.hidden) input.frame = requestAnimationFrame(animate);
  }

  function animate(now: number) {
    input.frame = 0;
    const canvas = input.canvas;
    if (!canvas || document.hidden) return;
    const dt = input.lastFrame ? Math.max(0, Math.min(32, now - input.lastFrame)) : 0;
    input.lastFrame = now;
    if (input.momentum) {
      const pointer = input.momentum === 'pointer';
      const velocity = pointer ? input.pointer : input.wheel;
      const decay = Math.exp(-dt / (pointer ? 58 : 95));
      const span = (1 - decay) * (pointer ? 58 : 95);
      if (pointer) moveTo(input.point.x + velocity.x * span, input.point.y + velocity.y * span);
      else input.wheelPending += velocity.y * span;
      velocity.x *= decay;
      velocity.y *= decay;
      if (now - velocity.at > 450 || Math.hypot(velocity.x, velocity.y) < (pointer ? 0.000025 : 0.018)) input.momentum = undefined;
    }
    if (input.snap) {
      const target = settle(canvas, input.view, false);
      const ease = 1 - Math.exp(-dt / 44);
      const dx = target.x - input.view.x;
      const dy = target.y - input.view.y;
      input.snap = Math.hypot(dx, dy) > 0.3;
      input.view = input.snap
        ? { scale: target.scale, x: input.view.x + dx * ease, y: input.view.y + dy * ease }
        : target;
      input.viewPending = true;
    }
    if (input.viewPending) {
      setViewport(input.view);
      input.viewPending = false;
      setCursor(null);
      if (mode === 'trackpad') drawCursor(canvas);
    } else if (input.movePending) drawCursor(canvas);
    stageMotion();
    void drain();
    if (input.momentum || input.snap) schedule();
    else input.lastFrame = 0;
  }

  function reset() {
    cancelAnimationFrame(input.frame);
    input.frame = 0;
    input.lastFrame = 0;
    input.contacts.clear();
    input.pair = undefined;
    input.momentum = undefined;
    input.snap = false;
    input.pointer = input.wheel = zero;
    input.movePending = false;
    input.wheelPending = 0;
    output.queue.length = 0;
    for (const name of output.held) button(false, name);
    input.dragging = false;
    input.suppress = false;
    input.lastTap = 0;
    if (input.canvas) {
      input.view = settle(input.canvas, input.view, false);
      input.viewPending = false;
      setViewport(input.view);
    }
  }

  useEffect(() => {
    const onVisibility = () => { if (document.hidden) reset(); };
    window.addEventListener('blur', reset);
    document.addEventListener('visibilitychange', onVisibility);
    return () => {
      window.removeEventListener('blur', reset);
      document.removeEventListener('visibilitychange', onVisibility);
      reset();
    };
  }, [enabled, mode, deviceId]);

  function absolute(event: PointerEvent<HTMLCanvasElement>, at = { x: event.clientX, y: event.clientY }) {
    const image = bitmap(event.currentTarget);
    if (!image.width || !image.height) return;
    const x = (at.x - image.x) / image.width;
    const y = (at.y - image.y) / image.height;
    return { x, y, inside: x === unit(x) && y === unit(y) };
  }

  function pressAt(event: PointerEvent<HTMLCanvasElement>, target: Point) {
    moveTo(target.x, target.y);
    drawCursor(event.currentTarget);
    button(true);
  }

  function onPointerDown(event: PointerEvent<HTMLCanvasElement>) {
    if (event.pointerType !== 'touch' || !enabled || input.contacts.size >= 2) return;
    event.preventDefault();
    const canvas = event.currentTarget;
    try {
      canvas.setPointerCapture(event.pointerId);
    } catch (error) {
      reset();
      report(error);
      return;
    }
    input.canvas = canvas;
    input.momentum = undefined;
    input.snap = false;
    const finger = { x: event.clientX, y: event.clientY };
    const now = performance.now();
    input.contacts.set(event.pointerId, { ...finger, start: finger, when: now, sampleAt: now });
    if (input.contacts.size === 2) {
      if (input.dragging) button(false);
      input.dragging = false;
      input.suppress = true;
      input.wheel = zero;
      const [a, b] = input.contacts.values();
      const rect = (canvas.parentElement ?? canvas).getBoundingClientRect();
      const start = midpoint(a, b);
      input.pair = {
        start, last: start, origin: { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 },
        distance: Math.max(1, distance(a, b)), viewport: input.view, pinching: false, moved: false,
      };
      return;
    }
    input.moved = input.dragging = input.suppress = false;
    input.pointer = zero;
    const target = absolute(event);
    if (mode === 'direct' && target?.inside && input.view.scale === 1 && !isAndroid) {
      input.dragging = true;
      pressAt(event, target);
    } else if (mode === 'trackpad' && input.lastTap && now - input.lastTap < 260) {
      input.dragging = true;
      button(true);
    }
  }

  function onPointerMove(event: PointerEvent<HTMLCanvasElement>) {
    const previous = input.contacts.get(event.pointerId);
    if (!previous || !enabled) return;
    const canvas = event.currentTarget;
    const now = performance.now();
    const dx = event.clientX - previous.x;
    const dy = event.clientY - previous.y;
    const next = { ...previous, x: event.clientX, y: event.clientY, sampleAt: now };
    input.contacts.set(event.pointerId, next);

    const gesture = input.pair;
    if (input.contacts.size === 2 && gesture) {
      const [a, b] = input.contacts.values();
      const nextCenter = midpoint(a, b);
      const span = distance(a, b);
      if (Math.abs(span - gesture.distance) > 6) {
        gesture.pinching = true;
        input.wheel = zero;
        input.wheelPending = 0;
      }
      if (distance(gesture.start, nextCenter) > 8) gesture.moved = true;
      if (gesture.pinching || (gesture.moved && gesture.viewport.scale > 1)) {
        const scale = gesture.pinching
          ? Math.max(MIN_SCALE, Math.min(MAX_SCALE, gesture.viewport.scale * span / gesture.distance))
          : gesture.viewport.scale;
        const ratio = scale / gesture.viewport.scale;
        input.view = settle(canvas, {
          scale,
          x: ratio * gesture.viewport.x + nextCenter.x - gesture.start.x + (1 - ratio) * (gesture.start.x - gesture.origin.x),
          y: ratio * gesture.viewport.y + nextCenter.y - gesture.start.y + (1 - ratio) * (gesture.start.y - gesture.origin.y),
        }, isAndroid);
        input.viewPending = true;
      } else if (gesture.moved && mode === 'trackpad') {
        const wheel = (gesture.last.y - nextCenter.y) * 4;
        input.wheelPending += wheel;
        input.wheel = smoothVelocity(input.wheel, 0, wheel, now);
      }
      gesture.last = nextCenter;
      schedule();
      return;
    }
    if (input.suppress) return;
    if (distance(previous.start, next) > TAP_SLOP_PX) input.moved = true;
    if (!input.moved) return;
    if (mode === 'direct') {
      if (input.view.scale > 1) {
        input.view = settle(canvas, { ...input.view, x: input.view.x + dx, y: input.view.y + dy }, isAndroid);
        input.viewPending = true;
      } else {
        const target = absolute(event);
        if (target && !input.dragging && isAndroid) {
          const start = absolute(event, previous.start);
          if (start?.inside) {
            input.dragging = true;
            pressAt(event, start);
          }
        }
        if (target && input.dragging) moveTo(target.x, target.y);
      }
    } else {
      const image = bitmap(canvas);
      if (!image.width || !image.height) return;
      const speed = Math.hypot(dx, dy) / Math.max(4, now - previous.sampleAt);
      const gain = isAndroid ? 0.8 + Math.min(2.0, Math.pow(speed, 0.9) * 0.9) : 1.55;
      const x = dx * gain / image.width;
      const y = dy * gain / image.height;
      moveTo(input.point.x + x, input.point.y + y);
      input.pointer = smoothVelocity(input.pointer, x, y, now);
    }
    schedule();
  }

  function onPointerUp(event: PointerEvent<HTMLCanvasElement>) {
    const finger = input.contacts.get(event.pointerId);
    if (!finger) return;
    input.contacts.delete(event.pointerId);
    const now = performance.now();
    const reduce = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
    const gesture = input.pair;
    if (gesture) {
      if (input.contacts.size) return;
      if (!gesture.moved && !gesture.pinching && now - finger.when < 300 && mode === 'trackpad') {
        button(true, 'Right');
        button(false, 'Right');
        touchFeedback();
      } else if (isAndroid && !reduce && !gesture.pinching && now - input.wheel.at < 75 && Math.abs(input.wheel.y) > 0.08) {
        input.momentum = 'wheel';
      }
      input.pair = undefined;
    } else if (input.dragging) {
      const target = mode === 'direct' ? absolute(event) : undefined;
      if (target) moveTo(target.x, target.y);
      button(false);
      input.dragging = false;
      input.lastTap = 0;
      if (!input.moved) touchFeedback();
    } else if (!input.moved && now - finger.when <= TAP_MAX_MS &&
        distance(finger.start, { x: event.clientX, y: event.clientY }) <= TAP_SLOP_PX) {
      const target = absolute(event);
      if (mode === 'trackpad' || target?.inside) {
        const point = mode === 'trackpad' ? input.point : target!;
        // Place the remote cursor even when this is the first tap and the local point is unchanged.
        input.movePending = true;
        pressAt(event, point);
        button(false);
        touchFeedback();
        input.lastTap = mode === 'trackpad' ? now : 0;
      }
    } else if (isAndroid && !reduce && mode === 'trackpad' && now - input.pointer.at < 65 &&
        Math.hypot(input.pointer.x, input.pointer.y) > 0.0004) {
      input.momentum = 'pointer';
    }
    const canvas = event.currentTarget;
    if (!input.contacts.size && input.view.scale >= 0.95 && input.view.scale <= 1.05) {
      input.view = fit;
      input.viewPending = true;
    }
    const bounded = settle(canvas, input.view, false);
    if (bounded.x !== input.view.x || bounded.y !== input.view.y) {
      if (reduce) input.view = bounded;
      else input.snap = true;
      input.viewPending = true;
    }
    schedule();
  }

  return {
    viewport, cursor, send,
    resetZoom: () => { input.snap = false; input.view = fit; setViewport(fit); setCursor(null); },
    events: { onPointerDown, onPointerMove, onPointerUp, onPointerCancel: reset, onLostPointerCapture: (event: PointerEvent<HTMLCanvasElement>) => {
      if (input.contacts.has(event.pointerId)) reset();
    } },
  };
}
