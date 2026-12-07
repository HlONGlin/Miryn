const STORAGE_KEY = 'miryn-device-aliases-v1';

export type DeviceAliasMap = Record<string, string>;

export function loadDeviceAliases(): DeviceAliasMap {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object') return {};
    const clean: DeviceAliasMap = {};
    for (const [k, v] of Object.entries(parsed)) {
      if (typeof k === 'string' && typeof v === 'string' && v.trim()) {
        clean[k] = v.trim();
      }
    }
    return clean;
  } catch {
    return {};
  }
}

export function saveDeviceAlias(deviceId: string, alias: string): DeviceAliasMap {
  const next = loadDeviceAliases();
  const trimmed = alias.trim();
  if (trimmed) next[deviceId] = trimmed;
  else delete next[deviceId];
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(next));
  } catch {
    /* ignore storage errors in restricted webviews */
  }
  return next;
}
