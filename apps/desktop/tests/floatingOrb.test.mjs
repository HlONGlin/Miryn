import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { createServer } from 'vite';

const storage = new Map();
globalThis.window = {
  setTimeout,
  clearTimeout,
  localStorage: {
    getItem: (k) => (storage.has(k) ? storage.get(k) : null),
    setItem: (k, v) => { storage.set(k, String(v)); },
  },
};

const vite = await createServer({
  configFile: false,
  server: { middlewareMode: true, hmr: false, watch: null },
  optimizeDeps: { noDiscovery: true },
});
after(() => vite.close());

const {
  clampOrbPixels,
  loadOrbPosition,
  loadToolbarMode,
  orbPixelsForEdge,
  saveOrbPosition,
  saveToolbarMode,
  snapOrbToEdge,
} = await vite.ssrLoadModule('/src/components/FloatingControlOrb.tsx');

test('floating orb clamps within stage bounds and snaps to nearest edge', () => {
  const clamped = clampOrbPixels(-50, 9999, 1280, 800);
  assert.equal(clamped.x, 14);
  assert.equal(clamped.y, 800 - 44 - 14);

  const leftSnap = snapOrbToEdge(200, 400, 1280, 800);
  assert.equal(leftSnap.side, 'left');
  assert.ok(leftSnap.yRatio > 0.45 && leftSnap.yRatio < 0.6);

  const rightSnap = snapOrbToEdge(900, 120, 1280, 800);
  assert.equal(rightSnap.side, 'right');
  const px = orbPixelsForEdge(rightSnap, 1280, 800);
  assert.equal(px.x, 1280 - 44 - 14);
  assert.ok(Math.abs(px.y - 120) <= 1);
});

test('toolbar mode and orb edge position persist cleanly in localStorage', () => {
  storage.clear();
  assert.equal(loadToolbarMode(), 'bar');
  saveToolbarMode('orb');
  assert.equal(loadToolbarMode(), 'orb');
  saveToolbarMode('bar');
  assert.equal(loadToolbarMode(), 'bar');

  saveOrbPosition({ side: 'left', yRatio: 0.65 });
  assert.deepEqual(loadOrbPosition(), { side: 'left', yRatio: 0.65 });
});
