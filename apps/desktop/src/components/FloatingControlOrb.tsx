import { PanelTop, X } from 'lucide-react';
import { useEffect, useRef, useState, type PointerEvent as ReactPointerEvent, type ReactNode } from 'react';
import { MirynLogo } from './MirynLogo';
import './FloatingControlOrb.css';

export type ToolbarMode = 'bar' | 'orb';

export interface OrbEdgePosition {
  side: 'left' | 'right';
  yRatio: number;
}

const ORB_SIZE = 44;
const ORB_MARGIN = 14;
const ORB_POS_KEY = 'miryn.rd.orbPos';
const TOOLBAR_MODE_KEY = 'miryn.rd.toolbarMode';

export function loadToolbarMode(): ToolbarMode {
  try {
    return window.localStorage.getItem(TOOLBAR_MODE_KEY) === 'orb' ? 'orb' : 'bar';
  } catch {
    return 'bar';
  }
}

export function saveToolbarMode(mode: ToolbarMode): void {
  try {
    window.localStorage.setItem(TOOLBAR_MODE_KEY, mode);
  } catch {
    // Ignore storage errors in restricted webviews.
  }
}

export function loadOrbPosition(): OrbEdgePosition {
  try {
    const raw = window.localStorage.getItem(ORB_POS_KEY);
    if (!raw) return { side: 'right', yRatio: 0.24 };
    const parsed = JSON.parse(raw) as Partial<OrbEdgePosition>;
    const side = parsed.side === 'left' ? 'left' : 'right';
    const yRatio = typeof parsed.yRatio === 'number' && Number.isFinite(parsed.yRatio)
      ? Math.min(0.92, Math.max(0.08, parsed.yRatio))
      : 0.24;
    return { side, yRatio };
  } catch {
    return { side: 'right', yRatio: 0.24 };
  }
}

export function saveOrbPosition(pos: OrbEdgePosition): void {
  try {
    window.localStorage.setItem(ORB_POS_KEY, JSON.stringify(pos));
  } catch {
    // Ignore storage errors in restricted webviews.
  }
}

export function orbPixelsForEdge(pos: OrbEdgePosition, width: number, height: number): { x: number; y: number } {
  const maxX = Math.max(ORB_MARGIN, width - ORB_SIZE - ORB_MARGIN);
  const maxY = Math.max(ORB_MARGIN, height - ORB_SIZE - ORB_MARGIN);
  const x = pos.side === 'left' ? ORB_MARGIN : maxX;
  const y = Math.round(ORB_MARGIN + (maxY - ORB_MARGIN) * Math.min(1, Math.max(0, pos.yRatio)));
  return { x, y };
}

export function clampOrbPixels(x: number, y: number, width: number, height: number): { x: number; y: number } {
  const maxX = Math.max(ORB_MARGIN, width - ORB_SIZE - ORB_MARGIN);
  const maxY = Math.max(ORB_MARGIN, height - ORB_SIZE - ORB_MARGIN);
  return {
    x: Math.min(maxX, Math.max(ORB_MARGIN, Math.round(x))),
    y: Math.min(maxY, Math.max(ORB_MARGIN, Math.round(y))),
  };
}

export function snapOrbToEdge(x: number, y: number, width: number, height: number): OrbEdgePosition {
  const clamped = clampOrbPixels(x, y, width, height);
  const centerX = clamped.x + ORB_SIZE / 2;
  const side: 'left' | 'right' = centerX < width / 2 ? 'left' : 'right';
  const spanY = Math.max(1, height - ORB_SIZE - ORB_MARGIN * 2);
  const yRatio = Math.min(1, Math.max(0, (clamped.y - ORB_MARGIN) / spanY));
  return { side, yRatio };
}

interface FloatingControlOrbProps {
  deviceName: string;
  route?: string;
  readOnly?: boolean;
  statText: string;
  onSwitchToBar: () => void;
  onDisconnect: () => void;
  children: ReactNode;
}

export function FloatingControlOrb({
  deviceName,
  route,
  readOnly,
  statText,
  onSwitchToBar,
  onDisconnect,
  children,
}: FloatingControlOrbProps) {
  const layerRef = useRef<HTMLDivElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const [edge, setEdge] = useState<OrbEdgePosition>(() => loadOrbPosition());
  const [stageSize, setStageSize] = useState<{ width: number; height: number }>({ width: 1200, height: 760 });
  const [dragPos, setDragPos] = useState<{ x: number; y: number } | null>(null);
  const [open, setOpen] = useState(false);

  const dragState = useRef<{
    pointerId: number;
    startClientX: number;
    startClientY: number;
    startX: number;
    startY: number;
    moved: boolean;
  } | null>(null);

  useEffect(() => {
    const el = layerRef.current;
    if (!el) return;
    const sync = () => {
      const rect = el.getBoundingClientRect();
      if (rect.width > 0 && rect.height > 0) {
        setStageSize({ width: rect.width, height: rect.height });
      }
    };
    sync();
    if (typeof ResizeObserver !== 'undefined') {
      const observer = new ResizeObserver(sync);
      observer.observe(el);
      return () => observer.disconnect();
    }
    window.addEventListener('resize', sync);
    return () => window.removeEventListener('resize', sync);
  }, []);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: globalThis.PointerEvent) => {
      const target = event.target as Node | null;
      if (panelRef.current?.contains(target)) return;
      if (layerRef.current?.querySelector('.rd-orb-anchor')?.contains(target)) return;
      setOpen(false);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') setOpen(false);
    };
    window.addEventListener('pointerdown', onPointerDown, true);
    window.addEventListener('keydown', onKeyDown, true);
    return () => {
      window.removeEventListener('pointerdown', onPointerDown, true);
      window.removeEventListener('keydown', onKeyDown, true);
    };
  }, [open]);

  const activeCoords = dragPos ?? orbPixelsForEdge(edge, stageSize.width, stageSize.height);
  const isRightSide = dragPos
    ? dragPos.x + ORB_SIZE / 2 >= stageSize.width / 2
    : edge.side === 'right';

  function handlePointerDown(event: ReactPointerEvent<HTMLButtonElement>) {
    event.stopPropagation();
    if (event.button !== 0) return;
    event.currentTarget.setPointerCapture(event.pointerId);
    dragState.current = {
      pointerId: event.pointerId,
      startClientX: event.clientX,
      startClientY: event.clientY,
      startX: activeCoords.x,
      startY: activeCoords.y,
      moved: false,
    };
  }

  function handlePointerMove(event: ReactPointerEvent<HTMLButtonElement>) {
    const drag = dragState.current;
    if (!drag || drag.pointerId !== event.pointerId) return;
    event.stopPropagation();
    const dx = event.clientX - drag.startClientX;
    const dy = event.clientY - drag.startClientY;
    if (!drag.moved && Math.hypot(dx, dy) >= 5) {
      drag.moved = true;
      setOpen(false);
    }
    if (drag.moved) {
      setDragPos(clampOrbPixels(drag.startX + dx, drag.startY + dy, stageSize.width, stageSize.height));
    }
  }

  function handlePointerEnd(event: ReactPointerEvent<HTMLButtonElement>, cancelled = false) {
    const drag = dragState.current;
    if (!drag || drag.pointerId !== event.pointerId) return;
    event.stopPropagation();
    dragState.current = null;
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
    if (drag.moved && !cancelled) {
      const dx = event.clientX - drag.startClientX;
      const dy = event.clientY - drag.startClientY;
      const snapped = snapOrbToEdge(drag.startX + dx, drag.startY + dy, stageSize.width, stageSize.height);
      setEdge(snapped);
      saveOrbPosition(snapped);
    } else if (!cancelled) {
      setOpen((prev) => !prev);
    }
    setDragPos(null);
  }

  const panelTop = Math.min(
    Math.max(12, activeCoords.y - 12),
    Math.max(12, stageSize.height - 340),
  );
  const panelStyle = isRightSide
    ? { right: `${Math.max(12, stageSize.width - activeCoords.x + 10)}px`, top: `${panelTop}px` }
    : { left: `${activeCoords.x + ORB_SIZE + 10}px`, top: `${panelTop}px` };

  return (
    <div className="rd-orb-layer" ref={layerRef}>
      <div
        className={`rd-orb-anchor${dragPos ? ' dragging' : ''}${open ? ' open' : ''}`}
        style={{ left: `${activeCoords.x}px`, top: `${activeCoords.y}px` }}
        onPointerDown={(e) => e.stopPropagation()}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <button
          type="button"
          className="rd-orb-btn"
          id="rd-floating-orb"
          aria-expanded={open}
          aria-label={open ? '收起远控悬浮菜单' : '展开远控悬浮菜单（可拖动贴边）'}
          title={`${deviceName} · ${statText}（单击展开菜单，拖动贴边）`}
          onPointerDown={handlePointerDown}
          onPointerMove={handlePointerMove}
          onPointerUp={(e) => handlePointerEnd(e, false)}
          onPointerCancel={(e) => handlePointerEnd(e, true)}
        >
          <MirynLogo size={22} />
          <span className="rd-orb-status-dot" aria-hidden="true" />
        </button>
      </div>
      {open && (
        <div
          ref={panelRef}
          className="rd-orb-panel"
          style={panelStyle}
          role="dialog"
          aria-label="远控悬浮控制菜单"
          onPointerDown={(e) => e.stopPropagation()}
          onMouseDown={(e) => e.stopPropagation()}
        >
          <div className="rd-orb-panel-head">
            <div className="rd-orb-panel-title">
              <span className="dot online" />
              <span>{deviceName}</span>
              {readOnly && <span className="rd-viewonly-badge">只读</span>}
              {route && <span className="mono" style={{ opacity: 0.72, fontSize: '11px' }}>{route}</span>}
            </div>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: '6px' }}>
              <span className="mono rd-orb-panel-stat">{statText}</span>
              <button
                type="button"
                className="close-icon-btn"
                aria-label="收起悬浮菜单"
                onClick={() => setOpen(false)}
              >
                <X size={13} />
              </button>
            </div>
          </div>
          <div className="rd-orb-panel-grid">{children}</div>
          <div className="rd-orb-panel-footer">
            <button
              type="button"
              className="rd-pill-btn rd-orb-mode-btn"
              id="rd-switch-to-bar"
              onClick={() => {
                setOpen(false);
                onSwitchToBar();
              }}
            >
              <PanelTop size={13} />
              <span>切回顶部栏</span>
            </button>
            <button
              type="button"
              className="rd-disconnect"
              id="rd-orb-disconnect-btn"
              onClick={() => {
                setOpen(false);
                onDisconnect();
              }}
            >
              断开
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
