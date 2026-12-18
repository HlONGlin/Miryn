import assert from 'node:assert/strict';
import { test, after } from 'node:test';
import { createServer } from 'vite';

globalThis.window = globalThis;
const vite = await createServer({
  configFile: false, server: { middlewareMode: true, hmr: false, watch: null }, optimizeDeps: { noDiscovery: true },
});
after(() => vite.close());
const { CanvasVideoRenderer } = await vite.ssrLoadModule('/src/lib/videoRenderer.ts');
const { useMirynStore: store } = await vite.ssrLoadModule('/src/stores/useMirynStore.ts');
const { bridge } = await vite.ssrLoadModule('/src/lib/tauriBridge.ts');

const { FileQueue } = await vite.ssrLoadModule('/src/lib/fileQueue.ts');

function packet(kind) {
  return Uint8Array.of(2, 0, 0, 0, 2, 0, 0, 0, kind, 1).buffer;
}

test('blackout invalidates queued JPEG and decoder callbacks, then accepts fresh video', async () => {
  const draws = [];
  let complete, callbacks, closed = 0;
  globalThis.createImageBitmap = () => new Promise(resolve => { complete = resolve; });
  globalThis.VideoDecoder = class {
    constructor(opts) { callbacks = opts; }
    configure() { this.state = 'configured'; }
    decode() {}
    close() { this.state = 'closed'; }
  };
  globalThis.EncodedVideoChunk = class {};
  const renderer = new CanvasVideoRenderer({ width: 2, height: 2 }, {
    drawImage: frame => draws.push(frame.id), fillRect: () => draws.push('black'),
  });
  const frame = id => ({ id, close: () => closed++ });
  renderer.pushFrame(packet(1));
  renderer.pushFrame(packet(1));
  renderer.pushFrame(packet(3));
  const stale = callbacks;
  renderer.pushFrame(packet(0));
  renderer.pushFrame(packet(3));
  complete(frame('old-jpeg'));
  await Promise.resolve();
  stale.output(frame('old-video'));
  stale.error(new Error('stale'));
  callbacks.output(frame('new-video'));
  assert.deepEqual(draws, ['black', 'new-video']);
  assert.equal(closed, 3);
  renderer.dispose();
});

test('early end is retained, late end cannot disconnect the same device twice', async () => {
  store.setState({ notify: () => {} });
  const session = { type: 'desktop', device: { id: 'test' } };
  let stops = 0, previous;
  bridge.stopDesktop = async () => { stops++; };
  bridge.startDesktop = async id => {
    previous = id;
    store.getState().desktopEnded(id, 'early');
    return {};
  };
  await store.getState().startSession(session);
  assert.equal(store.getState().activeSession, null);
  assert.equal(store.getState().connectionError, 'early');
  bridge.startDesktop = async () => ({});
  await store.getState().startSession(session);
  const id = store.getState().activeSession.sessionId;
  store.getState().desktopEnded(previous, 'late');
  assert.equal(stops, 1);
  assert.equal(store.getState().activeSession.sessionId, id);
  store.getState().desktopEnded(id, 'ended');
  await Promise.resolve();
  assert.equal(stops, 2);
  assert.equal(store.getState().activeSession, null);
});

test('lock clears prompts, previous target and credentials', () => {
  store.setState({ bridgePrompt: {}, retryDesktop: {}, accessKey: 'test', apiToken: 'test', tempPassword: 'test' });
  store.getState().applyLock({ locked: true, hasPin: true, autoLockMinutes: 5 });
  const state = store.getState();
  assert.equal(state.bridgePrompt, null);
  assert.equal(state.retryDesktop, null);
  assert.equal(state.accessKey + state.apiToken + state.tempPassword, '');
});

test('unexpected end keeps route and view-only but not entered credentials', async () => {
  const device = { id: 'peer' };
  store.getState().applyLock({ locked: false, hasPin: false, autoLockMinutes: 5 });
  store.getState().openBridge({ input: 'peer', device, initialPassword: 'entered', autoConnect: true });
  const session = { type: 'desktop', device, viewOnly: true, bridgeOptions: {
    authMode: 'password', password: 'entered', apiToken: 'private', bridgeMode: 'auto',
  } };
  await store.getState().startSession(session);
  store.getState().desktopEnded(store.getState().activeSession.sessionId, 'lost');
  await new Promise(resolve => setImmediate(resolve));
  const retry = store.getState().retryDesktop;
  assert.equal(retry.viewOnly, true);
  assert.equal(retry.route, 'auto');
  assert.equal(retry.useSavedKey, false);
  assert.equal(retry.initialPassword, undefined);
  assert.equal(retry.autoConnect, undefined);
  assert.doesNotMatch(JSON.stringify(retry), /entered|private/);
  store.getState().openBridge(retry);
  await store.getState().startSession(session);
  await store.getState().disconnect();
  assert.equal(store.getState().retryDesktop, null);
});

test('connect requests ToDesk-style autoConnect with saved key and lockOnConnect defaults off', () => {
  assert.equal(store.getState().lockOnConnect, false);
  store.getState().applyLock({ locked: false, hasPin: false, autoLockMinutes: 5 });
  store.getState().connect({ id: '737088314', source: 'server', hasDesktop: true, hasSsh: true }, 'desktop');
  const prompt = store.getState().bridgePrompt;
  assert.equal(prompt.input, '737088314');
  assert.equal(prompt.autoConnect, true);
  assert.equal(prompt.useSavedKey, true);
  assert.equal(prompt.type, 'desktop');
});

test('overload discards dependent deltas and requests only one IDR until recovery', () => {
  let decoder, requests = 0;
  const decoded = [];
  globalThis.VideoDecoder = class {
    constructor() { decoder = this; }
    configure() { this.state = 'configured'; }
    decode(chunk) { decoded.push(chunk.type); }
    close() { this.state = 'closed'; }
  };
  globalThis.EncodedVideoChunk = class { constructor({ type }) { this.type = type; } };
  const renderer = new CanvasVideoRenderer({}, {}, { onNeedKeyframe: () => requests++ });
  renderer.pushFrame(packet(3));
  decoder.decodeQueueSize = 3;
  renderer.pushFrame(packet(4));
  decoder.decodeQueueSize = 0;
  renderer.pushFrame(packet(4));
  renderer.pushFrame(packet(4));
  assert.deepEqual(decoded, ['key']);
  assert.equal(requests, 1);
  renderer.pushFrame(packet(3));
  renderer.pushFrame(packet(4));
  assert.deepEqual(decoded, ['key', 'key', 'delta']);
});

test('repeated configuration failures signal JPEG once, black frames still work', () => {
  let fallbacks = 0, black = 0;
  globalThis.VideoDecoder = class {
    configure() { throw Error('unsupported codec'); }
    close() {}
  };
  const renderer = new CanvasVideoRenderer({ width: 2, height: 2 }, { fillRect: () => black++ },
    { onFallback: () => fallbacks++ });
  renderer.pushFrame(packet(3));
  renderer.pushFrame(packet(3));
  assert.equal(fallbacks, 0);
  renderer.pushFrame(packet(3));
  renderer.pushFrame(packet(3));
  assert.equal(fallbacks, 1);
  renderer.pushFrame(packet(0));
  assert.equal(black, 1);
});

const settle = () => new Promise(resolve => setImmediate(resolve));

test('file queue serializes, isolates failure and retries at the tail', async () => {
  let items, finish, tries = 0;
  const order = [];
  const queue = new FileQueue(value => { items = value; });
  queue.enqueue('a', (_, report) => new Promise(resolve => {
    order.push('a');
    report(1, 2);
    finish = resolve;
  }));
  const id = queue.enqueue('b', async () => {
    order.push('b');
    if (++tries === 1) throw Error('offline');
    return 'saved';
  });
  queue.enqueue('c', async () => { order.push('c'); return 'c'; });
  assert.deepEqual(order, ['a']);
  assert.equal(items[0].percent, 50);
  finish('a');
  await settle();
  assert.equal(items[1].error, 'offline');
  assert.equal(items[2].status, 'complete');
  queue.retry(id);
  await settle();
  assert.deepEqual(order, ['a', 'b', 'c', 'b']);
  assert.equal(items[2].savedPath, 'saved');
  queue.dismissFinished();
  assert.deepEqual(items, []);
});

test('cancel stops running work, skips pending jobs and clear rejects stale progress', async () => {
  let items, progress, cleaned = 0;
  const queue = new FileQueue(value => { items = value; });
  const blocked = (signal, report) => new Promise((_, reject) => {
    progress = report;
    signal.addEventListener('abort', () => reject(Error('aborted')));
  });
  const a = queue.enqueue('a', blocked);
  const b = queue.enqueue('b', () => assert.fail('cancelled job started'), () => cleaned++);
  queue.enqueue('c', blocked);
  queue.cancel(b);
  queue.cancel(a);
  await settle();
  assert.deepEqual(items.map(item => item.status), ['cancelled', 'cancelled', 'active']);
  queue.clear();
  progress(1, 2);
  await settle();
  assert.deepEqual(items, []);
  assert.equal(cleaned, 1);
});

test('bulk selection publishes once before the first job starts', async () => {
  let updates = 0, items;
  const queue = new FileQueue(value => { updates++; items = value; });
  queue.batch(() => {
    for (let i = 0; i < 100; i++) {
      queue.enqueue(String(i), async () => String(i));
    }
  });
  assert.equal(updates, 2);
  assert.equal(items[0].status, 'active');
  assert.equal(items[99].status, 'queued');
  await settle();
  assert.equal(items.filter(item => item.status === 'complete').length, 100);
});

test('renderer reports blackout transitions for remote lock screen and resumes on decoded frame', () => {
  const transitions = [];
  let callbacks;
  globalThis.VideoDecoder = class {
    constructor(opts) { callbacks = opts; }
    configure() { this.state = 'configured'; }
    decode() {}
    close() { this.state = 'closed'; }
  };
  globalThis.EncodedVideoChunk = class {};
  const renderer = new CanvasVideoRenderer({ width: 2, height: 2, style: { setProperty() {} } }, {
    drawImage() {}, fillRect() {},
  }, {
    onBlackoutChange: (blackout) => transitions.push(blackout),
  });
  renderer.pushFrame(packet(0));
  renderer.pushFrame(packet(0));
  renderer.pushFrame(packet(3));
  callbacks.output({ displayWidth: 2, displayHeight: 2, timestamp: 0, close() {} });
  renderer.pushFrame(packet(0));
  assert.deepEqual(transitions, [true, false, true]);
  renderer.dispose();
});

import { readFileSync } from 'node:fs';
import ts from 'typescript';

// Run the actual hook bodies with deterministic pointer timing and a fake IPC boundary.
function inputHarness(mobile, mode = 'trackpad', captureFails = false, dispatch = async () => {}) {
  const name = mobile ? 'useMobileDesktopInput' : 'useRemoteInput';
  const source = readFileSync(new URL('../src/lib/' + name + '.ts', import.meta.url), 'utf8');
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS },
  });
  const log = [], errors = [], cleanup = [];
  const win = Object.assign(new EventTarget(), { matchMedia: () => ({ matches: true }), setTimeout });
  const react = {
    useState: value => [value, () => {}], useRef: current => ({ current }),
    useEffect: setup => { const stop = setup(); if (stop) cleanup.push(stop); },
  };
  const api = { isAndroid: mobile, bridge: { desktopInput: event => { log.push(event); return dispatch(event); } } };
  let now = 1000;
  const hooks = {};
  new Function('exports', 'require', 'window', 'document', 'performance', 'requestAnimationFrame', 'cancelAnimationFrame', outputText)(
    hooks, id => id === 'react' ? react : api, win, new EventTarget(), { now: () => now }, () => 1, () => {},
  );
  const onError = error => errors.push(error);
  const events = mobile ? hooks[name]('device', true, mode, onError).events :
    hooks[name]('device', true, false, () => {}, onError);
  const event = {
    pointerId: 4, pointerType: mobile ? 'touch' : 'mouse', button: 0, clientX: 25, clientY: 75,
    preventDefault() {},
    currentTarget: {
      width: 100, height: 100, clientWidth: 100, clientHeight: 100, focus() {},
      getBoundingClientRect: () => ({ left: 0, top: 0, width: 100, height: 100 }),
      setPointerCapture() { if (captureFails) throw Error('capture'); },
    },
  };
  return {
    log, errors, events, event, win, buttons: () => log.flatMap(e => e.MouseButton ? [e.MouseButton.pressed] : []),
    tap(ms) { events.onPointerDown(event); now += ms; events.onPointerUp(event); },
    stop() { cleanup.forEach(stop => stop()); },
  };
}

test('Android slow taps retain move/down/up order, long holds are not taps', async () => {
  for (const mode of ['direct', 'trackpad']) {
    const h = inputHarness(true, mode);
    h.tap(350);
    await settle();
    assert.deepEqual(h.buttons(), [true, false]);
    assert.equal(h.log[0].MouseMove.x, mode === 'direct' ? 16384 : 32768);
    h.stop();
    const hold = inputHarness(true, mode);
    hold.tap(700);
    await settle();
    assert.deepEqual(hold.buttons(), []);
    hold.stop();
  }
});

test('Android capture failures cancel the gesture and throttle errors', async () => {
  const h = inputHarness(true, 'direct', true);
  h.tap(100);
  h.tap(100);
  await settle();
  assert.equal(h.errors.length, 1);
  assert.deepEqual(h.buttons(), []);
  h.stop();
});

test('touch reset discards queued clicks and pairs dispatched presses', async () => {
  for (const blockPress of [false, true]) {
    let resume;
    const h = inputHarness(true, 'direct', false, event => {
      if (blockPress ? event.MouseButton?.pressed : event.MouseMove) return new Promise(resolve => { resume = resolve; });
    });
    h.tap(100);
    await settle();
    h.events.onPointerCancel();
    resume();
    await settle();
    assert.deepEqual(h.buttons(), blockPress ? [true, false] : []);
    h.stop();
  }
});

test('mouse capture failure releases once on window pointerup or cancel', async () => {
  for (const cancel of [true, false]) {
    const h = inputHarness(false, undefined, true);
    h.events.onPointerDown(h.event);
    if (cancel) h.events.onPointerCancel();
    h.win.dispatchEvent(Object.assign(new Event('pointerup'), { pointerId: h.event.pointerId }));
    h.events.onLostPointerCapture();
    await settle();
    assert.deepEqual(h.buttons(), [true, false]);
    h.stop();
  }
});

test('failed positioning throttles IPC errors and does not dispatch a stale press', async () => {
  const h = inputHarness(true, 'direct', false, async () => { throw Error('offline'); });
  h.tap(100);
  await settle();
  h.tap(100);
  await settle();
  assert.equal(h.errors.length, 1);
  assert.deepEqual(h.buttons(), []);
  h.stop();
});

test('reset does not duplicate an in-flight touch release', async () => {
  let resume;
  const h = inputHarness(true, 'trackpad', false, event => {
    if (event.MouseButton?.pressed === false && !resume) return new Promise(resolve => { resume = resolve; });
  });
  h.tap(100);
  await settle();
  h.events.onPointerCancel();
  resume();
  await settle();
  assert.deepEqual(h.buttons(), [true, false]);
  h.stop();
});

test('a fresh renderer clears stale blackout only when the first H264 frame is drawn', () => {
  let callbacks;
  const states = [];
  globalThis.VideoDecoder = class {
    constructor(opts) { callbacks = opts; }
    configure() { this.state = 'configured'; }
    decode() {}
    close() { this.state = 'closed'; }
  };
  globalThis.EncodedVideoChunk = class {};
  const renderer = new CanvasVideoRenderer({ width: 2, height: 2 }, { drawImage() {}, fillRect() {} },
    { onBlackoutChange: state => states.push(state) });
  renderer.pushFrame(packet(3));
  assert.deepEqual(states, []);
  for (let i = 0; i < 2; i++) callbacks.output({ timestamp: 0, close() {} });
  assert.deepEqual(states, [false]);
  renderer.dispose();
  assert.deepEqual(states, [false]);
});

test('first JPEG clears stale blackout and a late bitmap cannot undo a newer black frame', async () => {
  let resolve;
  const states = [];
  globalThis.createImageBitmap = () => new Promise(done => { resolve = done; });
  const renderer = new CanvasVideoRenderer({ width: 2, height: 2 }, { drawImage() {}, fillRect() {} },
    { onBlackoutChange: state => states.push(state) });
  renderer.pushFrame(packet(1));
  resolve({ close() {} });
  await settle();
  assert.deepEqual(states, [false]);
  renderer.pushFrame(packet(1));
  renderer.pushFrame(packet(0));
  resolve({ close() {} });
  await settle();
  assert.deepEqual(states, [false, true]);
  renderer.dispose();
});
