const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function eventTarget() {
  const listeners = new Map();
  return {
    listeners,
    addEventListener(name, listener) { listeners.set(name, listener); },
    removeEventListener(name, listener) {
      if (listeners.get(name) === listener) listeners.delete(name);
    },
  };
}

function windowInitialization(options = {}) {
  const calls = [];
  const logs = [];
  const requested = [];
  const removed = [];
  const nativeListeners = new Map();
  const timers = new Map();
  let timerId = 0;
  const styles = [];
  const buttons = new Map(['winMinimize', 'winMaximize', 'winClose', 'diyResetWindowSize']
    .map(id => [id, eventTarget()]));
  const body = eventTarget();
  const values = new Map([['gameDir', 'C:/Test/.minecraft'], ...(options.settings || [])]);
  let ready;
  const appWindow = {
    async setSize() {}, async center() {},
    isMaximized: options.isMaximized || (async () => false),
    scaleFactor: options.scaleFactor || (async () => 1),
    innerSize: options.innerSize || (async () => ({ width: 800, height: 480 })),
    listen(name, listener) {
      requested.push(name);
      const finish = () => {
        nativeListeners.set(name, listener);
        return () => {
          removed.push(name);
          if (options.cleanupError) return Promise.reject(options.cleanupError);
          nativeListeners.delete(name);
        };
      };
      return options.listen ? options.listen(name, finish) : Promise.resolve(finish());
    },
  };
  const tauri = {
    window: {
      getCurrentWindow() {
        if (options.windowError) throw options.windowError;
        return appWindow;
      },
      LogicalSize: class { constructor(width, height) { this.width = width; this.height = height; } },
    },
    core: { async invoke(name) {
      calls.push(name);
      if (name === 'get_update_startup_status') return { pending: options.updatePending === true };
      if (name === 'confirm_update_health') return options.confirmUpdate?.();
      return '1.2.8';
    } },
  };
  const document = {
    body,
    documentElement: { style: { setProperty() {} } },
    head: { appendChild(node) { node.parentNode = this; } },
    getElementById: id => buttons.get(id) || null,
    addEventListener(name, listener) { if (name === 'DOMContentLoaded') ready = listener; },
    createElement() {
      const node = { parentNode: null, remove() { this.parentNode = null; } };
      styles.push(node);
      return node;
    },
  };
  const context = vm.createContext({
    console: {
      log: (...args) => logs.push(args), warn: (...args) => logs.push(args), error: (...args) => logs.push(args),
    },
    window: { innerWidth: 800, innerHeight: 480, addEventListener() {} },
    document,
    localStorage: {
      getItem: key => values.get(key) ?? null,
      setItem: (key, value) => values.set(key, value),
      removeItem: key => values.delete(key),
    },
    waitForTauri: async () => tauri,
    requestAnimationFrame: listener => listener(),
    setTimeout(callback, delay) { const id = ++timerId; timers.set(id, { callback, delay }); return id; },
    clearTimeout: id => timers.delete(id),
    initNavigation() {}, initP2PLink() {}, initAboutPage() {}, initLaunchButton() {}, initNewsHoverEffects() {},
    initVersionDropdown() {}, initDownloadPage() {}, initInstanceDetailPage() {}, initDiyPage() {},
    initSettings: options.initSettings || (() => {}),
    initMsAccountStore: options.initMsAccountStore || (() => {}),
    migrateMsAccountStore: options.migrateMsAccountStore || (() => {}),
    setMsAccountUpdatePending: options.setMsAccountUpdatePending || (() => {}),
    initGameLifecycleListeners: options.initGameLifecycleListeners || (() => {}),
    initModpackDrop: options.initModpackDrop || (() => {}),
  });
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/tauri.js'), 'utf8');
  const initializer = source.match(/^async function initWindowControls\([\s\S]*?^}/m);
  assert.ok(initializer, '缺少窗口初始化函数');
  vm.runInContext(initializer[0], context, { filename: 'js/tauri.js' });
  vm.runInContext(fs.readFileSync(path.join(__dirname, '..', 'js/main.js'), 'utf8'), context, { filename: 'js/main.js' });
  function runResizeTimer() {
    nativeListeners.get('tauri://resize')();
    const [id, { callback }] = [...timers.entries()].find(([, timer]) => timer.delay === 500);
    timers.delete(id);
    return callback();
  }
  return { context, calls, logs, requested, removed, nativeListeners, buttons, body, styles,
    ready: () => ready(), values, runResizeTimer, timers };
}

test('窗口最大化期间保留正常尺寸，恢复后只保存最新逻辑尺寸', async () => {
  let maximized = false;
  let physicalSize = { width: 1800, height: 1200 };
  const ui = windowInitialization({
    isMaximized: async () => maximized,
    innerSize: () => Promise.resolve(physicalSize),
    scaleFactor: async () => 2,
  });
  await ui.ready();
  await ui.runResizeTimer();
  assert.equal(ui.values.get('diy_windowWidth'), 900);
  assert.equal(ui.values.get('diy_windowHeight'), 600);

  maximized = true;
  physicalSize = { width: 3840, height: 2160 };
  await ui.runResizeTimer();
  assert.equal(ui.values.get('diy_windowWidth'), 900);
  assert.equal(ui.values.get('diy_windowHeight'), 600);

  maximized = false;
  const lateSize = deferred();
  physicalSize = lateSize.promise;
  const stale = ui.runResizeTimer();
  await new Promise(resolve => setImmediate(resolve));
  physicalSize = { width: 2000, height: 1400 };
  await ui.runResizeTimer();
  lateSize.resolve({ width: 3840, height: 2160 });
  await stale;
  assert.equal(ui.values.get('diy_windowWidth'), 1000);
  assert.equal(ui.values.get('diy_windowHeight'), 700);
});

test('先加载旧账号，更新健康确认后才自动提交迁移', async () => {
  const events = [];
  const healthy = deferred();
  const ui = windowInitialization({
    initMsAccountStore() { events.push('load'); },
    migrateMsAccountStore() { events.push('migrate'); },
  });
  ui.context.waitForTauri = async () => ({
    window: {
      getCurrentWindow: () => ({
        isMaximized: async () => false, listen: async () => () => {},
      }),
      LogicalSize: class {},
    },
    core: { async invoke(command) {
      if (command === 'get_update_startup_status') return { pending: true };
      if (command === 'confirm_update_health') {
        events.push('check');
        await healthy.promise;
      }
    } },
  });
  const ready = ui.ready();
  try {
    await new Promise(resolve => setImmediate(resolve));
    assert.deepEqual(events, ['load', 'check']);
  } finally {
    healthy.resolve();
    await ready;
  }
  assert.deepEqual(events, ['load', 'check', 'migrate']);
});

test('更新助手迟到提交后在当前窗口重试并只启动一次账号服务', async () => {
  const events = [];
  let committed = false;
  const ui = windowInitialization({
    updatePending: true,
    confirmUpdate() {
      if (!committed) throw new Error('等待提交超时');
    },
    setMsAccountUpdatePending: pending => events.push(pending ? 'pending' : 'ready'),
    migrateMsAccountStore: () => events.push('migrate'),
    initSettings: () => () => events.push('refresh'),
  });
  await ui.ready();
  assert.deepEqual(events, ['pending', 'pending', 'pending']);
  const retry = [...ui.timers.values()].find(timer => timer.delay === 2000);
  assert.ok(retry);
  committed = true;
  retry.callback();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(ui.calls.filter(name => name === 'confirm_update_health').length, 2);
  assert.deepEqual(events.slice(3), ['ready', 'migrate', 'refresh']);
});

test('普通启动的拖拽监听失败时独立启用账号服务', async () => {
  const events = [];
  const ui = windowInitialization({
    initModpackDrop: async () => { throw new Error('拖拽监听失败'); },
    migrateMsAccountStore: () => events.push('migrate'),
    initSettings: () => () => events.push('refresh'),
  });
  await ui.ready();
  assert.equal(ui.calls.includes('confirm_update_health'), false);
  assert.deepEqual(events, ['migrate', 'refresh']);
});

test('已提交的旧更新清理失败仍启动正版账号迁移和刷新', async () => {
  const events = [];
  const ui = windowInitialization({
    migrateMsAccountStore() { events.push('migrate'); },
    initSettings: () => () => events.push('refresh'),
  });
  const original = ui.context.waitForTauri;
  ui.context.waitForTauri = async () => {
    const tauri = await original();
    return {
      ...tauri,
      core: { invoke: (command, args) => command === 'confirm_update_health'
        ? Promise.resolve('旧备份被占用')
        : tauri.core.invoke(command, args) },
    };
  };
  await ui.ready();
  assert.deepEqual(events, ['migrate', 'refresh']);
  assert.ok(ui.logs.some(entry => entry.includes('旧备份被占用')));
});

test('窗口 API 同步初始化失败时主入口不确认更新健康状态', async () => {
  const ui = windowInitialization({ windowError: new Error('模拟窗口不可用') });
  await ui.ready();
  assert.ok(ui.logs.some(entry => String(entry[0]).includes('窗口控制初始化失败')));
  assert.equal(ui.calls.includes('confirm_update_health'), false);
  assert.deepEqual(ui.requested, []);
});

test('窗口异步监听注册失败时撤销部分初始化并阻止健康确认', async () => {
  const pending = deferred();
  const ui = windowInitialization({
    listen: (name, finish) => name === 'tauri://focus' ? pending.promise : Promise.resolve(finish()),
  });
  const initialized = ui.ready();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(ui.requested, ['tauri://resize', 'tauri://blur', 'tauri://focus']);
  assert.equal(ui.calls.includes('confirm_update_health'), false);
  ui.nativeListeners.get('tauri://blur')();
  assert.ok(ui.styles[0].parentNode);
  pending.reject(new Error('模拟监听注册失败'));
  await initialized;
  assert.equal(ui.calls.includes('confirm_update_health'), false);
  assert.deepEqual(ui.removed, ['tauri://blur', 'tauri://resize']);
  assert.equal(ui.nativeListeners.size, 0);
  assert.equal(ui.body.listeners.size, 0);
  assert.ok([...ui.buttons.values()].every(button => button.listeners.size === 0));
  assert.equal(ui.styles[0].parentNode, null);
});

test('窗口监听全部注册完成后才能确认更新健康状态', async () => {
  const pending = deferred();
  let completeFocus;
  const ui = windowInitialization({
    listen(name, finish) {
      if (name === 'tauri://focus') {
        completeFocus = finish;
        return pending.promise;
      }
      return Promise.resolve(finish());
    },
  });
  const initialized = ui.ready();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(ui.calls.includes('confirm_update_health'), false);
  pending.resolve(completeFocus());
  await initialized;
  assert.equal(ui.calls.filter(name => name === 'confirm_update_health').length, 1);
  assert.equal(ui.nativeListeners.size, 3);
  assert.ok([...ui.buttons.values()].every(button => button.listeners.has('click')));
  assert.ok(ui.body.listeners.has('mousedown'));
  assert.deepEqual(ui.removed, []);
});

test('窗口清理异步失败不会吞掉最初的注册异常', async () => {
  const failure = new Error('原始监听注册失败');
  const ui = windowInitialization({
    cleanupError: new Error('模拟注销失败'),
    listen: (name, finish) => name === 'tauri://focus' ? Promise.reject(failure) : Promise.resolve(finish()),
  });
  await assert.rejects(ui.context.initWindowControls(), error => error === failure);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(ui.removed, ['tauri://blur', 'tauri://resize']);
  assert.ok(ui.logs.some(entry => String(entry[0]).includes('清理窗口监听器失败')));
  assert.equal(ui.body.listeners.size, 0);
  ui.nativeListeners.get('tauri://blur')();
  assert.equal(ui.styles[0].parentNode, null);
});

test('整合包拖拽和游戏事件监听必须全部注册后才确认更新健康状态', async () => {
  const gameListeners = deferred();
  const dragListeners = deferred();
  const ui = windowInitialization({
    initGameLifecycleListeners: () => gameListeners.promise,
    initModpackDrop: () => dragListeners.promise,
  });
  const initialized = ui.ready();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(ui.calls.includes('confirm_update_health'), false);
  gameListeners.resolve();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(ui.calls.includes('confirm_update_health'), false);
  dragListeners.reject(new Error('模拟拖拽监听注册失败'));
  await initialized;
  assert.equal(ui.calls.includes('confirm_update_health'), false);
  assert.ok(ui.logs.some(entry => String(entry[0]).includes('整合包拖拽初始化失败')));
});
