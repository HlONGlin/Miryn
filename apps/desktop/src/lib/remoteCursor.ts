export interface RemoteCursor {
  css: string;
  dataUrl?: string;
  hotspotX: number;
  hotspotY: number;
  width: number;
  height: number;
}

const ALLOWED_CSS_CURSORS = new Set([
  'auto',
  'default',
  'none',
  'context-menu',
  'help',
  'pointer',
  'progress',
  'wait',
  'cell',
  'crosshair',
  'text',
  'vertical-text',
  'alias',
  'copy',
  'move',
  'no-drop',
  'not-allowed',
  'grab',
  'grabbing',
  'all-scroll',
  'col-resize',
  'row-resize',
  'n-resize',
  'e-resize',
  's-resize',
  'w-resize',
  'ne-resize',
  'nw-resize',
  'se-resize',
  'sw-resize',
  'ew-resize',
  'ns-resize',
  'nesw-resize',
  'nwse-resize',
  'zoom-in',
  'zoom-out',
]);

const PNG_DATA_URL_RE = /^data:image\/png;base64,[A-Za-z0-9+/=]+$/;

export function formatRemoteCursorCss(cursor?: RemoteCursor | null): string {
  if (!cursor) return 'default';
  const fallback = ALLOWED_CSS_CURSORS.has(cursor.css) ? cursor.css : 'default';
  if (cursor.dataUrl && PNG_DATA_URL_RE.test(cursor.dataUrl)) {
    const x = Math.max(0, Math.min(128, Math.round(cursor.hotspotX || 0)));
    const y = Math.max(0, Math.min(128, Math.round(cursor.hotspotY || 0)));
    return `url("${cursor.dataUrl}") ${x} ${y}, ${fallback}`;
  }
  return fallback;
}
