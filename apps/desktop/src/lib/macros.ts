import { bridge } from './tauriBridge';

export interface MacroItem {
  id: string;
  label: string;
  keys: string[];
  delayMs: number;
}

const STORAGE_KEY = 'miryn-macros-v1';

export const defaultMacros: MacroItem[] = [
  { id: 'cad', label: 'Ctrl+Alt+Del', keys: ['ControlLeft+AltLeft+Delete'], delayMs: 40 },
  { id: 'taskmgr', label: '任务管理器', keys: ['ControlLeft+ShiftLeft+Escape'], delayMs: 40 },
  { id: 'desktop', label: '显示桌面', keys: ['MetaLeft+KeyD'], delayMs: 40 },
  { id: 'alttab', label: '切换窗口', keys: ['AltLeft+Tab'], delayMs: 40 },
  { id: 'lockpc', label: '锁定远端', keys: ['MetaLeft+KeyL'], delayMs: 40 },
];

export function loadMacros(): MacroItem[] {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return defaultMacros;
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return defaultMacros;
    return parsed.filter(
      (item): item is MacroItem =>
        item &&
        typeof item.id === 'string' &&
        typeof item.label === 'string' &&
        Array.isArray(item.keys) &&
        typeof item.delayMs === 'number',
    );
  } catch {
    return defaultMacros;
  }
}

export function saveMacros(macros: MacroItem[]): void {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(macros));
  } catch {
    /* ignore storage errors in restricted webviews */
  }
}

function parseChord(step: string) {
  const parts = step.split('+').map((p) => p.trim()).filter(Boolean);
  let ctrl = false;
  let alt = false;
  let shift = false;
  let meta = false;
  const normals: string[] = [];
  for (const part of parts) {
    const low = part.toLowerCase();
    if (low === 'ctrl' || low === 'control' || low === 'controlleft' || low === 'controlright') {
      ctrl = true;
    } else if (low === 'alt' || low === 'altleft' || low === 'altright') {
      alt = true;
    } else if (low === 'shift' || low === 'shiftleft' || low === 'shiftright') {
      shift = true;
    } else if (low === 'meta' || low === 'win' || low === 'cmd' || low === 'metaleft' || low === 'metaright') {
      meta = true;
    } else {
      normals.push(part);
    }
  }
  const code = normals[0] ?? parts[parts.length - 1] ?? '';
  return { code, ctrl, alt, shift, meta };
}

export async function runMacro(deviceId: string, macro: MacroItem): Promise<void> {
  const delay = Math.max(10, Math.min(macro.delayMs || 40, 2000));
  for (const step of macro.keys) {
    const chord = parseChord(step);
    if (!chord.code) continue;
    await bridge.desktopInput({ Key: { ...chord, pressed: true } }, deviceId);
    await new Promise((resolve) => window.setTimeout(resolve, delay));
    await bridge.desktopInput({ Key: { ...chord, pressed: false } }, deviceId);
    await new Promise((resolve) => window.setTimeout(resolve, delay));
  }
}
