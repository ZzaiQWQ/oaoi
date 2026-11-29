const assert = require('node:assert/strict');
const test = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const root = path.join(__dirname, '..');

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((onResolve, onReject) => {
    resolve = onResolve;
    reject = onReject;
  });
  return { promise, resolve, reject };
}

function loadFunction(context, relativePath, name) {
  const source = fs.readFileSync(path.join(root, relativePath), 'utf8');
  const declaration = source.match(new RegExp(`^(?:async )?function ${name}\\([\\s\\S]*?^}`, 'm'));
  assert.ok(declaration, `缺少生产函数 ${name}`);
  vm.runInContext(declaration[0], context, { filename: relativePath });
}

function deletionContext({ confirmed = true } = {}) {
  const request = deferred();
  const calls = [];
  const removedSettings = [];
  const warnings = [];
  const alerts = [];
  const pageClasses = new Set(['active']);
  const storage = new Map([['gameDir', 'C:\\A\\.minecraft']]);
  let onDelete;
  let backClicks = 0;
  let refreshes = 0;
  const nodes = new Map([
    ['instanceDeleteBtn', { addEventListener: (_, listener) => { onDelete = listener; } }],
    ['instanceBackBtn', { click: () => { backClicks++; } }],
    ['pageInstanceDetail', { classList: { contains: name => pageClasses.has(name) } }],
  ]);
  const context = vm.createContext({
    currentDetailInstance: '同名实例',
    currentDetailInfo: { name: '同名实例', mc_version: '1.21.1', loader_type: 'fabric', instanceIdentity: 'original-instance' },
    instanceDetailContextSeq: 1,
    instancesCache: [],
    localStorage: { getItem: key => storage.get(key) ?? null },
    document: { getElementById: id => nodes.get(id) || null },
    showConfirm: () => confirmed,
    waitForTauri: async () => ({ core: { invoke: (command, args) => {
      calls.push({ command, ...args });
      return request.promise;
    } } }),
    ensureInstanceGameDirIdentity: async () => {},
    migrateInstanceSettings() {},
    removeInstanceSettings: (name, gameDir) => removedSettings.push({ name, gameDir }),
    clearInstanceCache() {},
    loadInstalledVersions: () => { refreshes++; },
    showToast: message => warnings.push(message),
    showAlert: (message, options) => alerts.push({ message, options }),
  });
  loadFunction(context, 'js/pages/instance-detail.js', 'isCurrentDetailContext');
  const source = fs.readFileSync(path.join(root, 'js/pages/instance-detail.js'), 'utf8');
  const start = source.indexOf("  document.getElementById('instanceDeleteBtn')");
  const end = source.lastIndexOf('\n}');
  assert.ok(start >= 0 && end > start);
  vm.runInContext(source.slice(start, end), context, { filename: 'js/pages/instance-detail.js' });
  return {
    context, storage, pageClasses, request, calls, removedSettings, warnings, alerts,
    click: () => onDelete(),
    get backClicks() { return backClicks; },
    get refreshes() { return refreshes; },
  };
}

test('实例删除正常完成时退出原详情并清理原目录设置', async () => {
  const state = deletionContext();
  const pending = state.click();
  state.request.resolve();
  await pending;
  assert.deepEqual(state.calls, [{ command: 'delete_version', gameDir: 'C:\\A\\.minecraft', name: '同名实例',
    expectedInstanceIdentity: 'original-instance' }]);
  assert.deepEqual(state.removedSettings, [{ gameDir: 'C:\\A\\.minecraft', name: '同名实例' }]);
  assert.equal(state.backClicks, 1);
  assert.equal(state.refreshes, 1);
  assert.deepEqual(state.warnings, []);
});

test('实例详情删除告警显示独立的可复制残留路径', async () => {
  const state = deletionContext();
  const retainedPath = 'C:\\A\\.minecraft\\launcher-data\\deleted-instances\\同名实例';
  const pending = state.click();
  state.request.resolve({ cleanup_warning: '实例停止使用后可手动清理', cleanup_path: retainedPath });
  await pending;
  assert.equal(state.alerts.length, 1);
  assert.equal(state.alerts[0].message, '实例停止使用后可手动清理');
  assert.equal(state.alerts[0].options.copyableText, retainedPath);
  assert.equal(state.refreshes, 1);
});

test('已安装列表删除告警显示独立的可复制残留路径', async () => {
  const retainedPath = 'C:\\A\\.minecraft\\launcher-data\\deleted-instances\\同名实例';
  const alerts = [];
  let onDelete;
  const button = { dataset: { ver: '同名实例' }, addEventListener: (_, listener) => { onDelete = listener; } };
  const installedList = { querySelectorAll: selector => selector === '.ver-delete' ? [button] : [] };
  const context = vm.createContext({
    localStorage: { getItem: key => key === 'gameDir' ? 'C:\\A\\.minecraft' : null },
    document: { getElementById: id => id === 'installedList' ? installedList : null, dispatchEvent() {} },
    CustomEvent: class {},
    installedVersionsRequestSeq: 0,
    instancesCache: [],
    instancesCacheGameDir: 'C:\\A\\.minecraft',
    requestInstalledVersions: async () => [{ name: '同名实例', instanceIdentity: 'listed-instance' }],
    ensureInstanceGameDirIdentity: async () => {},
    escapeHtml: String,
    removeInstanceSettings() {},
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      assert.equal(command, 'delete_version');
      assert.equal(args.expectedInstanceIdentity, 'listed-instance');
      return { cleanup_warning: '实例停止使用后可手动清理', cleanup_path: retainedPath };
    } } }),
    showConfirm: async () => true,
    showAlert: (message, options) => alerts.push({ message, options }),
  });
  loadFunction(context, 'js/pages/home.js', 'loadInstalledVersions');
  await context.loadInstalledVersions();
  await onDelete({ stopPropagation() {} });
  assert.equal(alerts.length, 1);
  assert.equal(alerts[0].message, '实例停止使用后可手动清理');
  assert.equal(alerts[0].options.copyableText, retainedPath);
});

test('实例确认等待期间更换详情时仍提交原来的实例身份', async () => {
  const confirm = deferred();
  const state = deletionContext({ confirmed: confirm.promise });
  const pending = state.click();
  state.context.currentDetailInfo = { name: '同名实例', instanceIdentity: 'reopened-instance' };
  confirm.resolve(true);
  state.request.resolve();
  await pending;
  assert.equal(state.calls[0].expectedInstanceIdentity, 'original-instance');
  assert.equal(state.backClicks, 0);
});

test('取消实例删除确认后不提交删除或退出详情', async () => {
  const state = deletionContext({ confirmed: false });
  await state.click();
  assert.deepEqual(state.calls, []);
  assert.deepEqual(state.removedSettings, []);
  assert.equal(state.backClicks, 0);
  assert.equal(state.refreshes, 0);
});

test('实例删除失败时保留详情和设置并显示失败原因', async () => {
  const state = deletionContext();
  const pending = state.click();
  await new Promise(resolve => setImmediate(resolve));
  state.request.reject(new Error('文件仍被占用'));
  await pending;
  assert.equal(state.backClicks, 0);
  assert.deepEqual(state.removedSettings, []);
  assert.equal(state.refreshes, 0);
  assert.match(state.warnings[0], /文件仍被占用/);
});

for (const navigation of ['切目录同名实例', '切换其他实例', '重新打开同名详情', '离开详情页']) {
  test(`实例删除等待期间${navigation}，旧完成回调不退出当前页面`, async () => {
    const state = deletionContext();
    const pending = state.click();
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(state.calls.length, 1);
    // 分别改变每个保护条件，避免一个条件掩盖另一个条件遗漏。
    if (navigation === '切目录同名实例') state.storage.set('gameDir', 'D:\\B\\.minecraft');
    if (navigation === '切换其他实例') state.context.currentDetailInstance = '其他实例';
    if (navigation === '重新打开同名详情') state.context.instanceDetailContextSeq++;
    if (navigation === '离开详情页') state.pageClasses.delete('active');
    state.request.resolve();
    await pending;
    assert.equal(state.backClicks, 0);
    assert.deepEqual(state.removedSettings, [{ gameDir: 'C:\\A\\.minecraft', name: '同名实例' }]);
    assert.equal(state.refreshes, 1);
    assert.deepEqual(state.warnings, []);
  });
}

function aiContext({ bridge, onRequest } = {}) {
  const calls = [];
  const request = deferred();
  let bridgeCalls = 0;
  const tauri = { core: { invoke: (command, args) => {
    calls.push({ command, args });
    if (command === 'call_ai_api') {
      onRequest?.();
      return request.promise;
    }
    assert.equal(command, 'cancel_ai_api');
    return Promise.resolve();
  } } };
  const context = vm.createContext({ waitForTauri: async () => {
    bridgeCalls++;
    if (bridge) await bridge.promise;
    return tauri;
  } });
  loadFunction(context, 'js/pages/settings.js', 'callAiApi');
  return {
    calls, request,
    call: signal => context.callAiApi('测试密钥', 'https://example.invalid/v1', '测试模型', '测试内容', signal),
    get bridgeCalls() { return bridgeCalls; },
  };
}

function observedController() {
  const controller = new AbortController();
  const listeners = new Set();
  const { signal } = controller;
  const add = signal.addEventListener.bind(signal);
  const remove = signal.removeEventListener.bind(signal);
  signal.addEventListener = (type, listener, options) => {
    if (type === 'abort') listeners.add(listener);
    add(type, listener, options);
  };
  signal.removeEventListener = (type, listener, options) => {
    if (type === 'abort') listeners.delete(listener);
    remove(type, listener, options);
  };
  return { controller, signal, listeners };
}

for (const withSignal of [false, true]) {
  test(`AI 正常请求${withSignal ? '带取消信号' : '无取消信号'}仍返回后台结果`, async () => {
    const state = aiContext();
    const { controller, signal, listeners } = observedController();
    const pending = state.call(withSignal ? signal : undefined);
    state.request.resolve('连接成功');
    assert.equal(await pending, '连接成功');
    assert.deepEqual(state.calls.map(call => call.command), ['call_ai_api']);
    assert.equal(state.calls[0].args.userMessage, '测试内容');
    assert.equal(listeners.size, 0);
    controller.abort();
    assert.equal(state.calls.length, 1, '完成后的取消不能再发送取消命令');
  });
}

test('AI 调用前已取消时不等待桥接也不发起后台请求', async () => {
  const state = aiContext();
  const controller = new AbortController();
  controller.abort();
  await assert.rejects(state.call(controller.signal), /Aborted/);
  assert.equal(state.bridgeCalls, 0);
  assert.deepEqual(state.calls, []);
});

test('AI 等待桥接时取消，桥接就绪后不发送请求或取消命令', async () => {
  const bridge = deferred();
  const state = aiContext({ bridge });
  const controller = new AbortController();
  const pending = state.call(controller.signal);
  const rejected = assert.rejects(pending, /Aborted/);
  assert.equal(state.bridgeCalls, 1);
  controller.abort();
  bridge.resolve();
  await rejected;
  assert.deepEqual(state.calls, []);
});

test('AI 请求已发出后取消，仍取消原请求并处理迟到的后台拒绝', async () => {
  const state = aiContext();
  const { controller, signal, listeners } = observedController();
  const pending = state.call(signal);
  const rejected = assert.rejects(pending, /Aborted/);
  await new Promise(resolve => setImmediate(resolve));
  controller.abort();
  await rejected;
  assert.deepEqual(state.calls.map(call => call.command), ['call_ai_api', 'cancel_ai_api']);
  assert.equal(state.calls[0].args.requestId, state.calls[1].args.requestId);
  assert.equal(listeners.size, 0);
  state.request.reject(new Error('迟到的网络失败'));
  await new Promise(resolve => setImmediate(resolve));
});

test('AI 订阅取消之前信号已中止时，不丢弃底层请求 Promise', async () => {
  const { controller, signal, listeners } = observedController();
  const state = aiContext({ onRequest: () => controller.abort() });
  await assert.rejects(state.call(signal), /Aborted/);
  assert.deepEqual(state.calls.map(call => call.command), ['call_ai_api', 'cancel_ai_api']);
  assert.equal(listeners.size, 0);
  state.request.reject(new Error('已取消请求的迟到拒绝'));
  await new Promise(resolve => setImmediate(resolve));
});

test('AI 后台请求失败仍向调用方传递原因并清理取消监听', async () => {
  const state = aiContext();
  const { signal, listeners } = observedController();
  const pending = state.call(signal);
  const rejected = assert.rejects(pending, /服务不可用/);
  await new Promise(resolve => setImmediate(resolve));
  state.request.reject(new Error('服务不可用'));
  await rejected;
  assert.equal(listeners.size, 0);
  assert.deepEqual(state.calls.map(call => call.command), ['call_ai_api']);
});
