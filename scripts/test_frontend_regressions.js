const assert = require('node:assert/strict');
const test = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { webcrypto } = require('node:crypto');

function createContext() {
  const storage = new Map();
  const context = vm.createContext({
    crypto: webcrypto,
    TextEncoder,
    URL,
    localStorage: {
      getItem: key => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, String(value)),
      removeItem: key => storage.delete(key),
    },
    getInstanceSettingStorageKey: (kind, name, directory) => `${directory}/${name}/${kind}`,
    ensureInstanceGameDirIdentity: async directory => directory,
    instanceGameDirIdentities: new Map(),
    installedVersionRequests: new Map(),
    getLegacyInstanceSettingKeys: () => [],
    oaoiUiTaskSequence: 0,
    gameDownloadAccountRequirement: null,
    renderedModUpdatePlans: new WeakMap(),
    onlineModDownloadResetTimers: new Map(),
    modUpdatePlanGeneration: '',
    openAppModals: new Set(), toastDismissals: new Set(), deferredToasts: [],
    Image: class { async decode() {} },
    closeModpackVersionModal() {}, setTimeout() {}, clearTimeout() {},
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['reportInstanceDialogIssue']);
  loadFunctions(context, 'js/pages/home.js', ['normalizeInstanceGameDir', 'resolveMinecraftGameDir',
    'matchesRuntimeGameDirectory', 'requestInstalledVersions', 'getCachedJavaList', 'saveCachedJavaList', 'readInstanceSetting']);
  loadFunctions(context, 'js/utils.js', ['sanitizeUiError', 'reportDownloadFailure', 'createUiTaskId',
    'formatSearchSourceErrors', 'createInstallTerminalWatcher', 'confirmJavaExecutable',
    'bindAppModalCancel', 'showAppModal', 'openAppModal', 'validateSelectedGameDirectory']);
  const settingsSource = fs.readFileSync(path.join(__dirname, '..', 'js/pages/settings.js'), 'utf8');
  vm.runInContext(settingsSource.slice(0, settingsSource.indexOf('function selectJavaSearchPath(')),
    context, { filename: 'js/pages/settings.js' });
  loadFunctions(context, 'js/pages/download.js', ['readGameDownloadAccountRequirement', 'getGameDownloadAccount',
    'getGameDownloadCredentials', 'createModpackInstallFlow']);
  return context;
}

function forbidDownloadAccountAccess(context) {
  for (const name of ['readActiveMsAccount', 'readStoredMsAccounts', 'refreshMsAccountForLaunch']) {
    context[name] = () => assert.fail(`游戏下载账号验证关闭时不应调用 ${name}`);
  }
}

function loadFunctions(context, relativePath, names) {
  const source = fs.readFileSync(path.join(__dirname, '..', relativePath), 'utf8');
  for (const name of names) {
    const declaration = source.match(new RegExp(`^([ \\t]*)(?:async )?function ${name}\\([\\s\\S]*?^\\1}`, 'm'));
    assert.ok(declaration, `缺少生产函数 ${name}`);
    vm.runInContext(declaration[0], context, { filename: relativePath });
  }
}

function mockAccountProtection(command, args) {
  if (command === 'protect_ms_accounts') return 'oaoi-dpapi-v1:' + Buffer.from(args.accountsJson, 'utf8').toString('base64');
  if (command === 'unprotect_ms_accounts') {
    return Buffer.from(args.protectedAccounts.slice('oaoi-dpapi-v1:'.length), 'base64').toString('utf8');
  }
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((resolvePromise, rejectPromise) => {
    resolve = resolvePromise;
    reject = rejectPromise;
  });
  return { promise, resolve, reject };
}

function newsLoadingContext({ cached, supportsAbort, body }) {
  const context = createContext();
  const container = { innerHTML: '加载中', querySelectorAll: () => [] };
  const timers = new Map();
  const bodyStarted = deferred();
  const warnings = [];
  let signal;
  let clearedTimers = 0;
  Object.assign(context, {
    document: { getElementById: id => id === 'newsCards' ? container : null },
    AbortController: supportsAbort ? AbortController : undefined,
    fetch: async (_, options) => {
      signal = options?.signal;
      return { ok: true, json: () => { bodyStarted.resolve(); return body.promise; } };
    },
    setTimeout: (callback, delay) => {
      const id = {};
      timers.set(id, { callback, delay });
      return id;
    },
    clearTimeout: id => { timers.delete(id); clearedTimers++; },
    escapeHtml: String, initNewsHoverEffects() {}, openExternalUrl() {},
    console: { warn: (...args) => warnings.push(args) },
  });
  if (cached) context.localStorage.setItem('mcOfficialNewsCache', JSON.stringify(cached));
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/home.js'), 'utf8');
  const start = source.indexOf('const MC_NEWS_API =');
  const end = source.indexOf('\n})();', start);
  assert.ok(start >= 0 && end > start);
  const pending = vm.runInContext(source.slice(start, end + '\n})();'.length), context, { filename: 'js/pages/home.js' });
  return { context, container, timers, bodyStarted, warnings, pending,
    get signal() { return signal; }, get clearedTimers() { return clearedTimers; } };
}

for (const supportsAbort of [false, true]) {
  for (const hasCache of [false, true]) {
    test(`新闻正文挂起时${supportsAbort ? '支持' : '不支持'}中止请求也会超时${hasCache ? '回退缓存' : '显示失败'}`, { timeout: 1000 }, async () => {
      const body = deferred();
      const cached = hasCache ? [{ title: '缓存新闻', desc: '已有内容', img: 'cache.webp' }] : undefined;
      const state = newsLoadingContext({ cached, supportsAbort, body });
      await state.bodyStarted.promise;
      assert.equal(state.timers.size, 1, '收到响应头后仍需保留超时计时器');
      const timer = [...state.timers.values()][0];
      assert.equal(timer.delay, 8000);
      timer.callback();
      await state.pending;
      assert.match(state.container.innerHTML, hasCache ? /缓存新闻/ : /官方资讯加载失败，请稍后重试/);
      assert.equal(state.timers.size, 0);
      assert.equal(state.clearedTimers, 1);
      assert.equal(state.warnings.length, 1);
      if (supportsAbort) assert.equal(state.signal.aborted, true);
      const fallbackHtml = state.container.innerHTML;
      body.resolve({ entries: [{ title: '迟到的新闻', date: '2026-10-20' }] });
      await body.promise;
      await Promise.resolve();
      assert.equal(state.container.innerHTML, fallbackHtml);
      assert.equal(state.context.localStorage.getItem('mcOfficialNewsCache'), cached ? JSON.stringify(cached) : null);
    });
  }

  test(`新闻正文成功读取后${supportsAbort ? '支持' : '不支持'}中止请求均释放计时器并更新缓存`, { timeout: 1000 }, async () => {
    const body = deferred();
    const state = newsLoadingContext({ supportsAbort, body });
    await state.bodyStarted.promise;
    body.resolve({ entries: [{ title: '新版本资讯', shortText: '新内容', date: '2026-10-20' }] });
    await state.pending;
    assert.match(state.container.innerHTML, /<button type="button" class="news-card-link" data-link="[^"]+">新版本资讯<\/button>/);
    assert.equal(JSON.parse(state.context.localStorage.getItem('mcOfficialNewsCache'))[0].title, '新版本资讯');
    assert.equal(state.timers.size, 0);
    assert.equal(state.clearedTimers, 1);
    assert.equal(state.warnings.length, 0);
    if (supportsAbort) assert.equal(state.signal.aborted, false);
  });
}

test('资讯缓存配额不足时仍渲染本次官方资讯', async () => {
  const body = deferred();
  const state = newsLoadingContext({ supportsAbort: true, body });
  await state.bodyStarted.promise;
  state.context.localStorage.setItem = () => { throw new Error('QuotaExceededError'); };
  body.resolve({ entries: [{ title: '实时资讯', shortText: '新内容', date: '2026-10-20' }] });
  await state.pending;
  assert.match(state.container.innerHTML, /实时资讯/);
  assert.doesNotMatch(state.container.innerHTML, /加载失败/);
});

for (const { physical, requested, expected } of [
  { physical: 8189, requested: 12293, expected: 8189 },
  { physical: 32768, requested: 19877, expected: 19877 },
]) {
  test(`设置页迟到的物理内存 ${physical} MB 重新校验最新输入并同步保存`, async () => {
    const context = createContext();
    const memory = deferred();
    const input = {
      min: '512', max: '16384', value: '4096',
      get valueAsNumber() { return this.value ? Number(this.value) : NaN; },
      addEventListener(name, listener) { this[name] = listener; },
    };
    const slider = { min: '512', max: '16384', value: '4096', classList: { toggle() {} },
      addEventListener(name, listener) { this[name] = listener; } };
    const labels = [{}, {}, {}];
    Object.assign(context, {
      document: {
        getElementById: id => id === 'memSlider' ? slider : id === 'memValue' ? input : null,
        querySelector: () => ({ classList: { toggle() {} }, querySelectorAll: () => labels }),
      },
      waitForTauri: async () => ({ core: { invoke: name => {
        assert.equal(name, 'get_system_memory');
        return memory.promise;
      } } }),
    });
    context.localStorage.setItem('memAlloc', '6201');
    const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/settings.js'), 'utf8');
    const start = source.indexOf('  // 内存滑块');
    const end = source.indexOf('  initJvmArgsSettings();', start);
    assert.ok(start >= 0 && end > start);
    vm.runInContext(source.slice(start, end), context, { filename: 'js/pages/settings.js' });
    assert.equal(input.value, '6201');
    slider.value = '733';
    slider.input();
    assert.equal(input.value, '733');
    input.value = String(requested);
    input.input();
    input.change();
    assert.equal(context.localStorage.getItem('memAlloc'), String(Math.min(16384, requested)));

    memory.resolve(physical);
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(input.max, String(physical));
    assert.equal(slider.max, String(physical));
    assert.equal(input.value, String(expected));
    assert.equal(slider.value, String(expected));
    assert.equal(context.localStorage.getItem('memAlloc'), String(expected));
    assert.equal(labels[0].textContent, '512MB');
    assert.equal(labels[2].textContent, physical + 'MB');
  });
}

function modeSelectionContext(savedMode = 'online', beforeInit = () => {}) {
  const context = createContext();
  const nodes = new Map(['modeOffline', 'modeOnline', 'sidebarPlayerName'].map(id => [id, {
    classList: { toggle() {} }, addEventListener: (_, listener) => { nodes.get(id).click = listener; },
    setAttribute(name, value) { this[name] = value; },
  }]));
  const policyRequests = [];
  const availabilityChecks = [];
  Object.assign(context, {
    document: { getElementById: id => nodes.get(id) || null },
    getOfflineAccess: () => {
      const pending = deferred();
      policyRequests.push(pending);
      return pending.promise;
    },
    refreshOfflineModeAvailability: access => availabilityChecks.push(access?.status),
    getActiveIdx: context.readActiveMsAccountIndex,
    onSavedAccountRefreshed() {},
  });
  context.localStorage.setItem('loginMode', savedMode);
  context.localStorage.setItem('msAccounts', JSON.stringify([{ name: '正版玩家', uuid: 'online-account' }]));
  beforeInit(context);
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/settings.js'), 'utf8');
  const start = source.indexOf('  // ===== 侧栏头像和登录模式 =====');
  const end = source.indexOf('  // 内存滑块', start);
  assert.ok(start >= 0 && end > start);
  vm.runInContext(source.slice(start, end), context, { filename: 'js/pages/settings.js' });
  loadFunctions(context, 'js/pages/settings.js', ['startMsAccountServices']);
  void context.startMsAccountServices();
  return { context, nodes, policyRequests, availabilityChecks };
}

for (const initialMode of ['offline', 'online']) {
  test(`设置页${initialMode === 'offline' ? '初始化' : '手动切换'}离线模式忽略过时的限制缓存`, async () => {
    let backendReads = 0;
    const { context, nodes } = modeSelectionContext(initialMode, context => {
      context.window = {};
      context.waitForTauri = async () => ({ core: { invoke: async command => {
        assert.equal(command, 'get_offline_access');
        backendReads++;
        return { status: 'allowed' };
      } } });
      installOfflinePolicyFixture(context, false);
    });
    if (initialMode === 'online') await nodes.get('modeOffline').click();
    else await new Promise(resolve => setImmediate(resolve));
    assert.equal(backendReads, 1);
    assert.equal(context.localStorage.getItem('loginMode'), 'offline');
  });
}

for (const allowed of [false, true]) {
  test(`离线地区校验晚返回 ${allowed} 时保留较新的正版选择`, async () => {
    const { context, nodes, policyRequests } = modeSelectionContext();
    const pending = nodes.get('modeOffline').click();
    nodes.get('modeOnline').click();
    policyRequests[0].resolve({ status: allowed ? 'allowed' : 'denied' });
    await pending;
    assert.equal(context.localStorage.getItem('loginMode'), 'online');
    assert.equal(nodes.get('sidebarPlayerName').textContent, '正版玩家');
  });
}

test('连续离线选择按最新请求生效，旧的拒绝结果不能覆盖允许结果', async () => {
  const { context, nodes, policyRequests } = modeSelectionContext();
  const first = nodes.get('modeOffline').click();
  const second = nodes.get('modeOffline').click();
  policyRequests[1].resolve({ status: 'allowed' });
  await second;
  policyRequests[0].resolve({ status: 'denied' });
  await first;
  assert.equal(context.localStorage.getItem('loginMode'), 'offline');
});

test('初始化地区校验晚返回时不能覆盖之后明确选择的离线模式', async () => {
  const { context, nodes, policyRequests, availabilityChecks } = modeSelectionContext('offline');
  const selected = nodes.get('modeOffline').click();
  policyRequests[1].resolve({ status: 'allowed' });
  await selected;
  assert.equal(nodes.get('modeOffline')['aria-pressed'], 'true');
  assert.equal(nodes.get('modeOnline')['aria-pressed'], 'false');
  policyRequests[0].resolve({ status: 'denied' });
  await policyRequests[0].promise;
  assert.equal(context.localStorage.getItem('loginMode'), 'offline');
  assert.deepEqual(availabilityChecks, ['allowed']);
});

test('初始化地区校验在用户选正版后不再刷新过期的离线状态', async () => {
  const { context, nodes, policyRequests, availabilityChecks } = modeSelectionContext('offline');
  nodes.get('modeOnline').click();
  policyRequests[0].resolve({ status: 'allowed' });
  await policyRequests[0].promise;
  assert.equal(context.localStorage.getItem('loginMode'), 'online');
  assert.deepEqual(availabilityChecks, [undefined]);
});

test('保存的离线模式被新地区判定限制后，复用该结果更新按钮状态', async () => {
  const { context, policyRequests, availabilityChecks } = modeSelectionContext('offline');
  policyRequests[0].resolve({ status: 'denied' });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(context.localStorage.getItem('loginMode'), 'online');
  assert.deepEqual(availabilityChecks, ['denied']);
  assert.equal(policyRequests.length, 1);
});

test('添加或切换正版账号使待处理的离线选择失效', async () => {
  const { context, nodes, policyRequests } = modeSelectionContext();
  const pending = nodes.get('modeOffline').click();
  context.setLoginMode('online');
  policyRequests[0].resolve({ status: 'allowed' });
  await pending;
  assert.equal(context.localStorage.getItem('loginMode'), 'online');
});

test('异步保存账号选择时，稍后选择的离线模式保留', async () => {
  const protectionStarted = deferred();
  const protection = deferred();
  const choose = { dataset: { idx: '1' }, addEventListener: (_, listener) => { choose.click = listener; } };
  const { context, nodes, policyRequests } = modeSelectionContext('online', state => {
    state.localStorage.setItem('msAccounts', JSON.stringify([
      { uuid: 'a', name: '玩家甲' }, { uuid: 'b', name: '玩家乙' },
    ]));
  });
  Object.assign(context, {
    accountListEl: { querySelectorAll: selector => selector === '.account-card-select' ? [choose] : [] },
    _escHtml: String, getAccounts: () => context.readStoredMsAccounts(),
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      assert.equal(command, 'protect_ms_accounts');
      protectionStarted.resolve();
      await protection.promise;
      return mockAccountProtection(command, args);
    } } }),
  });
  loadFunctions(context, 'js/pages/settings.js', ['renderAccountList', 'applySavedAccountSelection', 'onSavedAccountRefreshed']);
  context.renderAccountList();
  const saving = choose.click();
  await protectionStarted.promise;
  const selectingOffline = nodes.get('modeOffline').click();
  policyRequests[0].resolve({ status: 'allowed' });
  await selectingOffline;
  protection.resolve();
  await saving;
  assert.equal(context.readActiveMsAccount().uuid, 'b');
  assert.equal(context.localStorage.getItem('loginMode'), 'offline');
  assert.equal(nodes.get('sidebarPlayerName').textContent, '离线玩家');
});

test('离线资格暂不可用时保留已保存的模式，下一次可重新确认', async () => {
  const { context, nodes, policyRequests, availabilityChecks } = modeSelectionContext('offline');
  policyRequests[0].resolve({ status: 'unavailable' });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(context.localStorage.getItem('loginMode'), 'offline');
  assert.deepEqual(availabilityChecks, ['unavailable']);

  const retry = nodes.get('modeOffline').click();
  policyRequests[1].resolve({ status: 'allowed' });
  await retry;
  assert.equal(context.localStorage.getItem('loginMode'), 'offline');
  assert.deepEqual(availabilityChecks, ['unavailable', 'allowed']);
});

test('自定义实例选择通知真实 Java 推荐订阅者一次，清空时移除旧选择', () => {
  const context = createContext();
  const nodes = new Map();
  for (const id of ['launchBtn', 'versionSelector', 'versionDropdown', 'versionDropdownBtn', 'versionDropdownList', 'versionDropdownText']) {
    const node = new EventTarget();
    Object.assign(node, { classList: { add() {}, remove() {}, toggle() {} }, value: '', contains: () => false });
    nodes.set(id, node);
  }
  const items = ['', '旧整合包', '新整合包'].map(value => ({
    dataset: { value }, textContent: value || '-- 选择版本 --', classList: { add() {}, remove() {} },
  }));
  const list = nodes.get('versionDropdownList');
  list.querySelectorAll = () => items;
  let selectItem;
  list.addEventListener = (_, listener) => { selectItem = listener; };
  let openButtonUpdates = 0;
  Object.assign(context, {
    Event, window: {}, document: { getElementById: id => nodes.get(id), addEventListener() {} },
    initOpenSelectedInstanceButton() {}, loadInstalledVersions() {},
    updateOpenInstanceButton: () => { openButtonUpdates++; },
    instancesCacheGameDir: '游戏目录',
    instancesCache: [{ name: '旧整合包', mc_version: '1.16.5' }, { name: '新整合包', mc_version: '1.21' }],
  });
  context.localStorage.setItem('gameDir', '游戏目录');
  loadFunctions(context, 'js/pages/home.js', ['initLaunchButton', 'initVersionDropdown', 'getRequiredJavaMajor']);
  loadFunctions(context, 'js/pages/settings.js', ['isInstanceCacheReady', 'resolveRecommendedJavaMajor']);
  const recommendations = [];
  context.refreshJavaRecommendationDisplay = () => recommendations.push(context.resolveRecommendedJavaMajor());
  context.initLaunchButton();
  context.initVersionDropdown();
  const settingsSource = fs.readFileSync(path.join(__dirname, '..', 'js/pages/settings.js'), 'utf8');
  const recommendationListener = settingsSource.match(/^.*getElementById\('versionSelector'\).*addEventListener\('change'.*$/m);
  assert.ok(recommendationListener);
  vm.runInContext(recommendationListener[0], context);
  for (const index of [1, 2, 2, 0]) selectItem({ target: { closest: () => items[index] } });
  assert.deepEqual(recommendations, [8, 21, null]);
  assert.equal(context.localStorage.getItem('selectedVersion'), null);
  assert.equal(openButtonUpdates, 3);
  context.localStorage.setItem('selectedVersion', '已从目录移除的实例');
  selectItem({ target: { closest: () => items[0] } });
  assert.equal(context.localStorage.getItem('selectedVersion'), null);
  assert.equal(openButtonUpdates, 4);
  assert.deepEqual(recommendations, [8, 21, null, null]);
});

test('崩溃和首次目录弹窗迁出缩放容器，重复初始化保持原节点及已有处理器', () => {
  const context = createContext();
  const mounted = [];
  const container = {};
  const close = () => {};
  const nodes = new Map(['newInstanceModal', 'modpackVersionModal', 'crashModal', 'firstLaunchModal'].map(id => [id, { id, parentElement: container, onclick: close }]));
  const body = { appendChild: modal => { mounted.push(modal); modal.parentElement = body; } };
  context.document = { body, getElementById: id => nodes.get(id) };
  loadFunctions(context, 'js/main.js', ['moveViewportModals']);
  context.moveViewportModals();
  context.moveViewportModals();
  assert.equal(mounted.length, 4);
  assert.equal(nodes.get('firstLaunchModal').parentElement, body);
  assert.equal(nodes.get('firstLaunchModal').onclick, close);
  assert.equal(nodes.get('crashModal').parentElement, body);
  assert.equal(nodes.get('crashModal').onclick, close);
});

function accountDeleteContext(accounts, selectedIndex, activeIndex = 0, offlineAllowed = true) {
  const context = createContext();
  const confirmation = deferred();
  const button = { dataset: { idx: String(selectedIndex) }, addEventListener: (_, callback) => { button.click = callback; } };
  const sidebar = [];
  Object.assign(context, {
    document: { activeElement: null },
    accountListEl: { querySelectorAll: selector => selector === '.account-card-del' ? [button] : [] },
    _escHtml: String,
    getAccounts: () => structuredClone(context.readStoredMsAccounts()),
    saveAccounts: accountsToSave => context.localStorage.setItem('msAccounts', JSON.stringify(accountsToSave)),
    getActiveIdx: () => context.readActiveMsAccountIndex(),
    setActiveIdx: index => context.localStorage.setItem('activeAccountIdx', index),
    waitForTauri: async () => ({ core: { invoke: async (command, args) => mockAccountProtection(command, args) } }),
    showConfirm: () => confirmation.promise,
    loginModeRevision: 0,
    getOfflineAccess: async () => ({ status: offlineAllowed ? 'allowed' : 'denied' }),
    setLoginMode: mode => context.localStorage.setItem('loginMode', mode),
    prioritizeMsAccountRefresh() {},
    updateSidebarPlayer: (name, uuid) => sidebar.push({ name, uuid }),
  });
  context.saveAccounts(accounts);
  context.setActiveIdx(activeIndex);
  context.localStorage.setItem('loginMode', 'online');
  loadFunctions(context, 'js/pages/settings.js', ['renderAccountList', 'syncOfflineSelection']);
  context.renderAccountList();
  return { context, confirmation, button, sidebar };
}

test('删除确认期间增删账号和刷新令牌后，只删除目标 UUID 并保留最新活动账号', async () => {
  const { context, confirmation, button, sidebar } = accountDeleteContext([
    { uuid: 'a', name: '甲' }, { uuid: 'b', name: '乙' }, { uuid: 'c', name: '丙', access_token: 'old' },
  ], 1);
  const pending = button.click({ stopPropagation() {} });
  const refreshed = { uuid: 'c', name: '丙', access_token: 'new', refresh_token: 'new-refresh' };
  const added = { uuid: 'd', name: '丁' };
  context.saveAccounts([{ uuid: 'b', name: '乙' }, refreshed, added]);
  context.setActiveIdx(2);
  confirmation.resolve(true);
  await pending;
  assert.deepEqual(context.getAccounts(), [refreshed, added]);
  assert.equal(context.getActiveIdx(), 1);
  assert.deepEqual(sidebar, [{ name: '丁', uuid: 'd' }]);
});

for (const confirmed of [false, true]) {
  test(`删除目标已被移除后${confirmed ? '确认' : '取消'}不会删掉原索引上的其他账号`, async () => {
    const { context, confirmation, button } = accountDeleteContext([{ uuid: 'a', name: '甲' }, { uuid: 'b', name: '乙' }], 0);
    const pending = button.click({ stopPropagation() {} });
    const remaining = [{ uuid: 'b', name: '乙', access_token: 'latest' }];
    context.saveAccounts(remaining);
    confirmation.resolve(confirmed);
    await pending;
    assert.deepEqual(context.getAccounts(), remaining);
    assert.equal(context.getActiveIdx(), 0);
  });
}

test('删除活动账号后使用前一个账号，删除最后一个账号后切回离线模式', async () => {
  const { context, confirmation, button, sidebar } = accountDeleteContext([{ uuid: 'a', name: '甲' }, { uuid: 'b', name: '乙' }], 1, 1);
  const pending = button.click({ stopPropagation() {} });
  confirmation.resolve(true);
  await pending;
  assert.equal(context.getActiveIdx(), 0);
  assert.deepEqual(sidebar, [{ name: '甲', uuid: 'a' }]);

  const last = accountDeleteContext([{ uuid: 'a', name: '甲' }], 0);
  const lastPending = last.button.click({ stopPropagation() {} });
  last.confirmation.resolve(true);
  await lastPending;
  assert.deepEqual(last.context.getAccounts(), []);
  assert.equal(last.context.getActiveIdx(), 0);
  assert.equal(last.context.localStorage.getItem('loginMode'), 'offline');
});

test('删除最后一个账号后地区仍受限时停留在未登录的正版模式', async () => {
  const last = accountDeleteContext([{ uuid: 'a', name: '甲' }], 0, 0, false);
  const pending = last.button.click({ stopPropagation() {} });
  last.confirmation.resolve(true);
  await pending;
  assert.equal(last.context.localStorage.getItem('loginMode'), 'online');
  assert.deepEqual(last.sidebar, [{ name: '未登录', uuid: null }]);
});
function accountSessionContext(accounts = [], options = {}) {
  const context = createContext();
  const calls = [], starts = [], refreshes = [], timers = [], alerts = [], sidebar = [];
  const button = { textContent: '添加微软账号', disabled: false,
    addEventListener: (_, handler) => { button.click = handler; } };
  const status = { style: { display: 'none' }, textContent: '' };
  const sidebarPlayerName = { textContent: '' };
  const tauri = { core: { invoke: (command, args) => {
    if (command === 'protect_ms_accounts' && options.protect) return options.protect(args);
    if (command === 'unprotect_ms_accounts' && options.unprotect) return options.unprotect(args);
    const protectedReply = mockAccountProtection(command, args);
    if (protectedReply !== undefined) return Promise.resolve(protectedReply);
    calls.push({ command, args });
    if (command === 'cancel_ms_login') return options.cancel?.() ?? Promise.resolve();
    const pending = deferred();
    if (command === 'start_ms_login') starts.push(pending);
    else if (command === 'refresh_ms_login') refreshes.push(pending);
    else assert.fail(`不应调用 ${command}`);
    return pending.promise;
  } } };
  Object.assign(context, {
    msLoginBtn: button, msLoginStatus: status,
    waitForTauri: options.waitForTauri || (async () => tauri),
    getAccounts: () => structuredClone(context.readStoredMsAccounts()),
    saveAccounts: value => context.localStorage.setItem('msAccounts', JSON.stringify(value)),
    getActiveIdx: () => context.readActiveMsAccountIndex(),
    setActiveIdx: value => context.localStorage.setItem('activeAccountIdx', value),
    syncOfflineSelection() {},
    renderAccountList() {},
    sidebarPlayerName,
    updateSidebarPlayer: (name, uuid) => {
      sidebarPlayerName.textContent = name;
      sidebar.push({ name, uuid });
    },
    loginModeRevision: 0,
    setLoginMode: mode => {
      context.loginModeRevision++;
      context.localStorage.setItem('loginMode', mode);
      if (mode === 'online') {
        const profile = context.readActiveMsAccount();
        context.updateSidebarPlayer(profile?.name || '未登录', profile?.uuid || null);
      }
    },
    setTimeout: (callback, delay) => timers.push({ callback, delay }),
    showAlert: async message => alerts.push(message),
    showConfirm: options.confirmRecovery || (async () => false),
    console: { log() {}, warn() {} },
  });
  context.saveAccounts(accounts);
  context.localStorage.setItem('activeAccountIdx', '0');
  context.localStorage.setItem('loginMode', 'offline');
  loadFunctions(context, 'js/pages/settings.js', ['readStoredMsAccounts', 'refreshMsAccountForLaunch',
    'prioritizeMsAccountRefresh', 'refreshSavedMsAccountsAtStartup', 'isMsAccountAccessExpired',
    'applySavedAccountSelection', 'onSavedAccountRefreshed']);
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/settings.js'), 'utf8');
  const backgroundStart = source.indexOf('  function onSavedAccountRefreshed');
  const loginStart = source.indexOf('  let msLoginPending =', backgroundStart);
  const loginEnd = source.indexOf('  // playerNameInput 已在上方声明', loginStart);
  assert.ok(backgroundStart >= 0 && loginStart > backgroundStart && loginEnd > loginStart);
  vm.runInContext(source.slice(loginStart, loginEnd), context, { filename: 'js/pages/settings.js' });
  return { context, calls, starts, refreshes, timers, alerts, sidebar, button, status, tauri,
    background: () => vm.runInContext(source.slice(backgroundStart, loginStart) + '\nstartMsAccountServices();', context),
    tick: () => new Promise(resolve => setImmediate(resolve)),
  };
}

const sessionAccountA = { uuid: 'a', name: '玩家甲', access_token: 'access-a', refresh_token: 'refresh-a' };
const sessionAccountB = { uuid: 'b', name: '玩家乙', access_token: 'access-b', refresh_token: 'refresh-b' };

test('三处入口对带空记录的旧账号列表使用同一个活动账号 UUID', () => {
  const context = createContext();
  context.localStorage.setItem('msAccounts', JSON.stringify([null, sessionAccountA, null, sessionAccountB]));
  context.localStorage.setItem('activeAccountIdx', 1);
  loadFunctions(context, 'js/offline_policy.js', ['offlineAccountCredentials']);
  assert.equal(context.readActiveMsAccount().uuid, 'b');
  assert.equal(context.getGameDownloadAccount().uuid, 'b');
  assert.equal(context.offlineAccountCredentials().onlineAccountUuid, 'b');
});

test('静默刷新时侧栏只更新当前正版账号的新名字', async () => {
  const state = accountSessionContext([sessionAccountA]);
  state.context.localStorage.setItem('loginMode', 'online');
  state.context.sidebarPlayerName.textContent = sessionAccountA.name;
  state.background();
  await state.tick();
  state.refreshes[0].resolve({ ...sessionAccountA, name: '已更名' });
  await state.tick();
  assert.deepEqual(state.sidebar, [{ uuid: 'a', name: '已更名' }]);
  assert.equal(state.context.localStorage.getItem('loginMode'), 'online');
});

for (const failure of ['保护失败', '写入失败']) {
  test(`授权成功但账号${failure}时保留原账号和选择`, async () => {
    const state = accountSessionContext([sessionAccountA], failure === '保护失败' ? {
      protect: () => Promise.reject(new Error('模拟 Windows 保护失败')),
    } : {});
    const store = state.context.localStorage;
    const write = store.setItem;
    if (failure === '写入失败') {
      store.setItem = (key, value) => {
        if (key === 'msAccounts') throw new Error('QuotaExceededError');
        write(key, value);
      };
    }
    const attempt = state.button.click();
    await state.tick();
    state.starts[0].resolve(sessionAccountB);
    await attempt;
    assert.match(state.alerts[0], /微软已完成授权.*无法保护或保存账号/);
    assert.match(state.alerts[0], failure === '保护失败' ? /模拟 Windows 保护失败/ : /QuotaExceededError/);
    assert.equal(state.context.getActiveIdx(), 0);
    assert.deepEqual(state.context.getAccounts(), [sessionAccountA]);
    assert.equal(store.getItem('loginMode'), 'offline');
  });
}

test('更新确认前已有正版账号可读，登录和刷新等写操作等待提交', async () => {
  const state = accountSessionContext([sessionAccountA]);
  const controls = { disabled: false };
  const status = { textContent: '' };
  state.context.document = { getElementById: id => ({
    msAccountWriteControls: controls, msAccountUpdateStatus: status,
  })[id] || null };
  state.context.setMsAccountUpdatePending(true);
  assert.equal(controls.disabled, true);
  assert.match(status.textContent, /确认更新/);
  await state.button.click();
  await assert.rejects(state.context.refreshMsAccountForLaunch('a'), /确认更新/);
  await assert.rejects(state.context.updateMsAccountStore(() => ({ activeIndex: 1 })), /确认更新/);
  assert.deepEqual(state.calls, []);
  assert.deepEqual(state.context.getAccounts(), [sessionAccountA]);

  state.context.setMsAccountUpdatePending(false);
  assert.equal(controls.disabled, false);
  assert.equal(status.textContent, '');
  const login = state.button.click();
  await state.tick();
  state.starts[0].resolve(sessionAccountB);
  await login;
  assert.deepEqual(state.context.getAccounts(), [sessionAccountA, sessionAccountB]);
});

test('主动打开浏览器后启动的地区核验不覆盖正版模式', async () => {
  const state = accountSessionContext();
  const policy = deferred();
  state.context.getOfflineAccess = () => policy.promise;
  loadFunctions(state.context, 'js/pages/settings.js', ['syncOfflineSelection']);
  const attempt = state.button.click();
  await state.tick();
  await state.background();
  policy.resolve({ status: 'allowed' });
  await state.tick();
  state.starts[0].resolve(sessionAccountA);
  await attempt;
  assert.equal(state.context.localStorage.getItem('loginMode'), 'online');
  assert.equal(state.sidebar.at(-1).uuid, sessionAccountA.uuid);
});

test('旧账号先加载，密文写入成功后才清除唯一明文记录', async () => {
  const { context } = accountSessionContext();
  const store = context.localStorage;
  const legacy = JSON.stringify(sessionAccountA);
  store.setItem('msProfile', legacy);
  await context.initMsAccountStore();
  assert.equal(store.getItem('msProfile'), legacy);
  assert.equal(store.getItem('msAccounts'), '[]');
  assert.deepEqual(context.getAccounts(), [sessionAccountA]);

  const save = store.setItem;
  store.setItem = () => { throw new Error('存储配额不足'); };
  await assert.rejects(context.migrateMsAccountStore());
  assert.equal(store.getItem('msProfile'), legacy);
  assert.equal(store.getItem('msAccounts'), '[]');

  store.setItem = save;
  await context.migrateMsAccountStore();
  assert.deepEqual(context.getAccounts(), [sessionAccountA]);
  const saved = store.getItem('msAccounts');
  assert.match(JSON.parse(saved).protectedAccounts, /^oaoi-dpapi-v1:/);
  assert.doesNotMatch(saved, /refresh-a|access-a/);
  assert.equal(store.getItem('msProfile'), null);

  const reopened = accountSessionContext([sessionAccountB]).context;
  reopened.localStorage.setItem('msAccounts', saved);
  await reopened.initMsAccountStore();
  assert.deepEqual(reopened.getAccounts(), [sessionAccountA]);
  assert.equal(reopened.readActiveMsAccount().uuid, 'a');
});

test('同一账号的旧版凭据更新时保留有效令牌和已选账号', async () => {
  const expired = { ...sessionAccountA, access_token_expires_at_ms: Date.now() - 1000 };
  const current = { ...sessionAccountA, access_token: 'new-access-a', refresh_token: 'new-refresh-a',
    access_token_expires_at_ms: Date.now() + 3600000 };
  const { context } = accountSessionContext();
  const store = context.localStorage;
  const protectedAccounts = mockAccountProtection('protect_ms_accounts', {
    accountsJson: JSON.stringify([expired, sessionAccountB]),
  });
  store.setItem('msAccounts', JSON.stringify({ protectedAccounts, activeIndex: 1 }));
  store.setItem('msProfile', JSON.stringify(current));
  await context.initMsAccountStore();
  assert.deepEqual(context.getAccounts(), [current, sessionAccountB]);
  assert.equal(context.readActiveMsAccount().uuid, sessionAccountB.uuid);
  await context.migrateMsAccountStore();
  assert.equal(store.getItem('msProfile'), null);
  await context.initMsAccountStore();
  assert.deepEqual(context.getAccounts(), [current, sessionAccountB]);
  assert.equal(context.readActiveMsAccount().uuid, sessionAccountB.uuid);
});

test('旧账号迁移证明损坏时继续保存和重启不会复活已删除账号', async () => {
  const { context } = accountSessionContext();
  context.crypto = undefined;
  const store = context.localStorage;
  const protectedAccounts = mockAccountProtection('protect_ms_accounts', { accountsJson: '[]' });
  const legacyProfileProof = 'oaoi-dpapi-v1:damaged-proof';
  store.setItem('msAccounts', JSON.stringify({ protectedAccounts, activeIndex: 0, legacyProfileProof }));
  store.setItem('msProfile', JSON.stringify(sessionAccountA));
  await context.initMsAccountStore();
  assert.deepEqual(context.getAccounts(), []);
  await context.updateMsAccountStore(() => ({ accounts: [sessionAccountB] }));
  assert.equal(JSON.parse(store.getItem('msAccounts')).legacyProfileProof, legacyProfileProof);
  await context.initMsAccountStore();
  assert.deepEqual(context.getAccounts(), [sessionAccountB]);
});

for (const digestAvailable of [true, false]) {
  test(`旧版账号迁移后清理失败时，${digestAvailable ? '摘要' : '受保护的记录'}阻止删除后重新导入`, async () => {
    const { context, confirmation, button } = accountDeleteContext([], 0);
    if (!digestAvailable) context.crypto = undefined;
    const store = context.localStorage;
    const legacy = JSON.stringify(sessionAccountA);
    store.setItem('msProfile', legacy);
    const removeItem = store.removeItem;
    store.removeItem = key => {
      if (key === 'msProfile') throw new Error('模拟旧记录清理失败');
      removeItem(key);
    };
    await context.initMsAccountStore();
    await context.migrateMsAccountStore();
    context.renderAccountList();
    const pendingDelete = button.click({ stopPropagation() {} });
    confirmation.resolve(true);
    await pendingDelete;
    assert.deepEqual(context.getAccounts(), []);
    const saved = store.getItem('msAccounts');
    assert.equal(store.getItem('msProfile'), legacy);
    assert.doesNotMatch(saved, /refresh-a|access-a/);
    const envelope = JSON.parse(saved);
    if (digestAvailable) assert.match(envelope.legacyProfileDigest, /^[0-9a-f]{64}$/);
    else assert.match(envelope.legacyProfileProof, /^oaoi-dpapi-v1:/);

    const reopened = accountSessionContext().context;
    if (!digestAvailable) reopened.crypto = undefined;
    reopened.localStorage.setItem('msAccounts', saved);
    reopened.localStorage.setItem('msProfile', legacy);
    await reopened.initMsAccountStore();
    assert.deepEqual(reopened.getAccounts(), []);
    await reopened.migrateMsAccountStore();
    assert.equal(reopened.localStorage.getItem('msProfile'), null);
    assert.equal(JSON.parse(reopened.localStorage.getItem('msAccounts')).legacyProfileProof, undefined);

    const replacement = { ...sessionAccountA, refresh_token: 'updated-legacy-token' };
    reopened.localStorage.setItem('msProfile', JSON.stringify(replacement));
    await reopened.initMsAccountStore();
    assert.deepEqual(reopened.getAccounts(), [replacement]);
  });
}

for (const accept of [true, false]) {
  test(`旧账号无法解封时${accept ? '可另存新账号并保留受保护备份' : '取消不会覆盖原记录'}`, async () => {
    const old = '{"protectedAccounts":"oaoi-dpapi-v1:locked","activeIndex":1}';
    const state = accountSessionContext([], { confirmRecovery: async () => accept,
      unprotect: args => {
        if (args.protectedAccounts === 'oaoi-dpapi-v1:locked') throw new Error('模拟旧 Windows 账号不可用');
        return mockAccountProtection('unprotect_ms_accounts', args);
      } });
    const store = state.context.localStorage;
    store.setItem('msAccounts', old);
    await assert.rejects(state.context.initMsAccountStore());

    const pending = state.button.click();
    await state.tick();
    assert.equal(store.getItem('msAccounts'), old);
    assert.equal(state.starts.length, accept ? 1 : 0);
    if (accept) state.starts[0].resolve(sessionAccountB);
    await pending;
    if (!accept) {
      assert.equal(store.getItem('msAccounts'), old);
      return;
    }
    await state.context.initMsAccountStore();
    assert.deepEqual(state.context.getAccounts(), [sessionAccountB]);
    await state.context.updateMsAccountStore(() => ({ activeIndex: 0 }));
    const saved = JSON.parse(store.getItem('msAccounts'));
    assert.match(saved.recoveryBackup, /^oaoi-dpapi-v1:/);
    const backup = mockAccountProtection('unprotect_ms_accounts', { protectedAccounts: saved.recoveryBackup });
    assert.equal(JSON.parse(backup)[0].raw, old);
  });
}

test('已保留恢复备份的旧单账号清理失败时，重开仍使用新账号', async () => {
  const oldAccounts = '{损坏的旧列表';
  const oldProfile = JSON.stringify(sessionAccountA);
  const state = accountSessionContext([], { confirmRecovery: async () => true });
  const store = state.context.localStorage;
  store.setItem('msAccounts', oldAccounts);
  store.setItem('msProfile', oldProfile);
  const remove = store.removeItem;
  store.removeItem = key => {
    if (key === 'msProfile') throw new Error('模拟清理旧账号失败');
    remove(key);
  };
  await assert.rejects(state.context.initMsAccountStore());
  const pending = state.button.click();
  await state.tick();
  state.starts[0].resolve(sessionAccountB);
  await pending;
  assert.equal(store.getItem('msProfile'), oldProfile);
  const saved = store.getItem('msAccounts');
  const recoveryBackup = JSON.parse(saved).recoveryBackup;

  const reopened = accountSessionContext().context;
  reopened.localStorage.setItem('msAccounts', saved);
  reopened.localStorage.setItem('msProfile', oldProfile);
  await reopened.initMsAccountStore();
  assert.deepEqual(reopened.getAccounts(), [sessionAccountB]);
  await reopened.migrateMsAccountStore();
  assert.equal(reopened.localStorage.getItem('msProfile'), null);
  assert.equal(JSON.parse(reopened.localStorage.getItem('msAccounts')).recoveryBackup, recoveryBackup);
  assert.equal(reopened.readActiveMsAccount().uuid, 'b');
});

test('等待中的刷新可直接使用同一个账号后来成功保存的新授权', async () => {
  const state = accountSessionContext([sessionAccountA]);
  const backgroundRefresh = state.context.refreshMsAccountForLaunch('a');
  await state.tick();
  const login = state.button.click();
  await state.tick();
  const renewed = { ...sessionAccountA, access_token: 'new-login', refresh_token: 'new-refresh' };
  state.starts[0].resolve(renewed);
  await login;
  try {
    const result = await Promise.race([backgroundRefresh, state.tick()]);
    assert.equal(result?.access_token, 'new-login');
  } finally {
    state.refreshes[0].resolve({ ...sessionAccountA, access_token: 'stale' });
    await backgroundRefresh;
    await state.tick();
  }
  assert.equal(state.context.readActiveMsAccount().access_token, 'new-login');
});

for (const change of ['add', 'delete', 'relogin']) {
  test(`后台账号刷新期间 ${change} 不被旧列表或旧凭据覆盖`, async () => {
    const state = accountSessionContext([sessionAccountA]);
    const pending = state.background();
    await state.tick();
    assert.equal(state.refreshes.length, 1);
    const newLogin = { ...sessionAccountA, name: '重新登录甲', access_token: 'new-login', refresh_token: 'new-refresh' };
    const latest = change === 'add' ? [sessionAccountA, sessionAccountB] : change === 'delete' ? [] : [newLogin];
    state.context.saveAccounts(latest);
    state.context.setActiveIdx(change === 'add' ? 1 : 0);
    const refreshed = { ...sessionAccountA, name: '刷新甲', access_token: 'refreshed-a', refresh_token: 'rotated-a' };
    state.refreshes[0].resolve(refreshed);
    await pending;
    assert.deepEqual(state.context.getAccounts(), change === 'add' ? [refreshed, sessionAccountB] : latest);
    assert.equal(state.context.getActiveIdx(), change === 'add' ? 1 : 0);
    assert.equal(state.context.localStorage.getItem('loginMode'), 'offline');
    assert.equal(state.alerts.length, 0);
  });
}

test('后台与游戏下载共享刷新请求，轮换后的凭据只合并一次', async () => {
  const state = accountSessionContext([sessionAccountA]);
  const pending = state.background();
  await state.tick();
  const downloading = state.context.refreshMsAccountForLaunch('a');
  assert.equal(state.refreshes.length, 1);
  assert.equal(state.calls[0].command, 'refresh_ms_login');
  assert.equal(state.calls[0].args.refreshToken, 'refresh-a');
  assert.deepEqual(Object.keys(state.calls[0].args), ['refreshToken']);
  state.refreshes[0].resolve({ ...sessionAccountA, access_token: 'fresh', refresh_token: 'rotated' });
  const result = await downloading;
  await pending;
  assert.equal(result.access_token, 'fresh');
  assert.equal(state.context.getAccounts()[0].refresh_token, 'rotated');
  assert.equal(vm.runInContext('msAccountRefreshTasks.size', state.context), 0);
});

test('后台刷新失败保持账号和登录模式，不弹登录失败窗口', async () => {
  const state = accountSessionContext([sessionAccountA]);
  const pending = state.background();
  await state.tick();
  state.refreshes[0].reject(new Error('网络暂不可用'));
  await pending;
  assert.deepEqual(state.context.getAccounts(), [sessionAccountA]);
  assert.equal(state.context.localStorage.getItem('loginMode'), 'offline');
  assert.equal(state.alerts.length, 0);
});

test('冷启动先刷新当前账号，再处理列表中更早的账号', async () => {
  const state = accountSessionContext([sessionAccountA, sessionAccountB]);
  state.context.setActiveIdx(1);
  const pending = state.background();
  await state.tick();
  assert.deepEqual(state.calls.map(call => call.args.refreshToken), ['refresh-b']);
  state.refreshes[0].resolve({ ...sessionAccountB, access_token: 'fresh-b' });
  await state.tick();
  assert.deepEqual(state.calls.map(call => call.args.refreshToken), ['refresh-b', 'refresh-a']);
  state.refreshes[1].resolve(sessionAccountA);
  await pending;
});

test('正常微软登录与同账号重新登录仍保存凭据并切换正版模式', async () => {
  const state = accountSessionContext([sessionAccountA]);
  const attemptIds = new Set();
  for (const profile of [sessionAccountB, { ...sessionAccountB, access_token: 'login-again' }]) {
    const pending = state.button.click();
    await state.tick();
    assert.equal(state.calls.at(-1).command, 'start_ms_login');
    const { attemptId } = state.calls.at(-1).args;
    assert.ok(attemptId);
    assert.equal(attemptIds.has(attemptId), false);
    attemptIds.add(attemptId);
    assert.deepEqual(Object.keys(state.calls.at(-1).args), ['attemptId']);
    state.starts.at(-1).resolve(profile);
    await pending;
    assert.deepEqual(state.context.getAccounts(), [sessionAccountA, profile]);
    assert.equal(state.context.getActiveIdx(), 1);
    assert.equal(state.context.localStorage.getItem('loginMode'), 'online');
    assert.equal(state.button.disabled, false);
    assert.equal(state.button.textContent, '添加微软账号');
    assert.equal(state.status.textContent, '玩家乙 登录成功');
  }
});

test('迟到的微软授权保存凭据并保留后来选中的正版账号', async () => {
  const state = accountSessionContext([sessionAccountA, sessionAccountB]);
  const { context } = state;
  const accountCard = { dataset: { idx: '1' }, addEventListener: (_, callback) => { accountCard.click = callback; } };
  Object.assign(context, {
    document: { activeElement: null },
    accountListEl: { querySelectorAll: selector => selector === '.account-card-select' ? [accountCard] : [] },
    _escHtml: String,
    prioritizeMsAccountRefresh() {},
  });
  loadFunctions(context, 'js/pages/settings.js', ['renderAccountList']);
  context.renderAccountList();
  const pending = state.button.click();
  await state.tick();
  await accountCard.click();
  assert.equal(context.readActiveMsAccount().uuid, sessionAccountB.uuid);
  const renewed = { ...sessionAccountA, access_token: 'renewed-a' };
  state.starts[0].resolve(renewed);
  await pending;
  assert.deepEqual(context.getAccounts(), [renewed, sessionAccountB]);
  assert.equal(context.readActiveMsAccount().uuid, sessionAccountB.uuid);
  assert.equal(state.sidebar.at(-1).uuid, sessionAccountB.uuid);
});

test('稍后选择离线时，迟到的微软授权只保存账号', async () => {
  const state = accountSessionContext();
  const pending = state.button.click();
  await state.tick();
  state.context.setLoginMode('offline');
  state.starts[0].resolve(sessionAccountA);
  await pending;
  assert.equal(state.context.readActiveMsAccount().uuid, 'a');
  assert.equal(state.context.localStorage.getItem('loginMode'), 'offline');
  assert.deepEqual(state.sidebar, []);
});

test('正常登录失败仍提示原因且允许重新登录', async () => {
  const state = accountSessionContext();
  const failed = state.button.click();
  await state.tick();
  state.starts[0].reject(new Error('换取Token失败: 测试错误'));
  await failed;
  assert.match(state.alerts[0], /换取Token失败/);
  assert.equal(state.button.disabled, false);
  const retry = state.button.click();
  await state.tick();
  state.starts[1].resolve(sessionAccountB);
  await retry;
  assert.deepEqual(state.context.getAccounts(), [sessionAccountB]);
});

for (const staleResult of ['success', 'failure']) {
  for (const newLoginFinished of [false, true]) {
    test(`取消后旧登录 ${staleResult} 不影响${newLoginFinished ? '已成功' : '等待中'}的新登录`, async () => {
      const state = accountSessionContext();
      const old = state.button.click();
      await state.tick();
      await state.button.click();
      const current = state.button.click();
      await state.tick();
      if (newLoginFinished) { state.starts[1].resolve(sessionAccountB); await current; }
      const before = { button: state.button.textContent, status: state.status.textContent,
        accounts: state.context.getAccounts(), mode: state.context.localStorage.getItem('loginMode') };
      if (staleResult === 'success') state.starts[0].resolve(sessionAccountA);
      else state.starts[0].reject(new Error('旧登录失败'));
      await old;
      assert.deepEqual({ button: state.button.textContent, status: state.status.textContent,
        accounts: state.context.getAccounts(), mode: state.context.localStorage.getItem('loginMode') }, before);
      assert.equal(state.alerts.length, 0);
      if (!newLoginFinished) { state.starts[1].resolve(sessionAccountB); await current; }
      assert.deepEqual(state.context.getAccounts(), [sessionAccountB]);
      assert.deepEqual(state.sidebar, [{ name: '玩家乙', uuid: 'b' }]);
    });
  }
}

test('取消登录后留在离线模式，迟到成功不会恢复账号', async () => {
  const state = accountSessionContext();
  const pending = state.button.click();
  await state.tick();
  await state.button.click();
  state.starts[0].resolve(sessionAccountA);
  await pending;
  assert.deepEqual(state.context.getAccounts(), []);
  assert.equal(state.context.localStorage.getItem('loginMode'), 'offline');
  assert.equal(state.status.textContent, '已取消登录');
});

test('等待 Tauri 时取消不再发起登录，后续登录仍能正常开始', async () => {
  const ready = deferred();
  const state = accountSessionContext([], { waitForTauri: () => ready.promise });
  const old = state.button.click();
  await state.tick();
  await state.button.click();
  const current = state.button.click();
  ready.resolve(state.tauri);
  await state.tick();
  assert.deepEqual(state.calls.map(call => call.command), ['start_ms_login']);
  state.starts[0].resolve(sessionAccountB);
  await Promise.all([old, current]);
  assert.deepEqual(state.context.getAccounts(), [sessionAccountB]);
});

test('新登录等待取消指令完成，等待期间取消新会话也不会多发后端请求', async () => {
  const cancelled = deferred();
  const state = accountSessionContext([], { cancel: () => cancelled.promise });
  const old = state.button.click();
  await state.tick();
  const cancelling = state.button.click();
  const skipped = state.button.click();
  await state.tick();
  assert.deepEqual(state.calls.map(call => call.command), ['start_ms_login', 'cancel_ms_login']);
  assert.ok(state.calls[0].args.attemptId);
  assert.equal(state.calls[1].args.attemptId, state.calls[0].args.attemptId);
  await state.button.click();
  const current = state.button.click();
  await state.tick();
  assert.equal(state.starts.length, 1);
  cancelled.resolve();
  await cancelling;
  await state.tick();
  assert.equal(state.starts.length, 2);
  state.starts[0].resolve(sessionAccountA);
  state.starts[1].resolve(sessionAccountB);
  await Promise.all([old, skipped, current]);
  assert.deepEqual(state.context.getAccounts(), [sessionAccountB]);
});

for (const previousState of ['cancelled', 'success']) {
  test(`旧登录 ${previousState} 的隐藏计时器不会隐藏新登录状态`, async () => {
    const state = accountSessionContext();
    const old = state.button.click();
    await state.tick();
    if (previousState === 'cancelled') await state.button.click();
    else { state.starts[0].resolve(sessionAccountA); await old; }
    const oldTimers = [...state.timers];
    const current = state.button.click();
    await state.tick();
    oldTimers.forEach(timer => timer.callback());
    assert.match(state.status.textContent, /请在浏览器中/);
    state.starts[0].resolve(sessionAccountA);
    state.starts[1].resolve(sessionAccountB);
    await Promise.all([old, current]);
    state.timers.at(-1).callback();
    assert.equal(state.status.textContent, '');
  });
}

test('启动刷新期间切换到同名实例，Java、内存和启动目录仍使用原实例快照', async () => {
  const context = createContext();
  const listed = deferred();
  const listStarted = deferred();
  const requiredMajors = [];
  let launchOptions;
  const button = { style: {}, addEventListener() {} };
  const selector = { value: '同名整合包', selectedOptions: [{ dataset: { instanceIdentity: 'original-pack' } }], addEventListener() {} };
  const tauri = {
    core: { invoke: async (command, args) => {
      if (command === 'list_installed_versions') {
        assert.equal(args.gameDir, 'directory-a');
        assert.equal(args.versionName, '同名整合包');
        assert.equal(args.includeDamaged, true);
        listStarted.resolve();
        return listed.promise;
      }
      if (command === 'get_system_memory') return 16384;
      if (command === 'find_automatic_java') {
        const major = args.expectedMajor;
        requiredMajors.push(major);
        return { major, path: 'java' + major, is_64_bit: true };
      }
      assert.equal(command, 'launch_minecraft');
      launchOptions = args.options;
      return '启动成功';
    } },
    event: { listen: async () => () => {} },
  };
  Object.assign(context, {
    document: { getElementById: id => id === 'launchBtn' ? button : selector },
    window: {}, console: { log() {}, warn() {} }, setTimeout() {},
    isLaunching: false, activeLaunchTask: null,
    instancesCacheGameDir: 'directory-a', instancesCache: [],
    initOpenSelectedInstanceButton() {}, loadInstalledVersions() {}, migrateInstanceSettings() {},
    waitForTauri: async () => tauri,
    createPetalBurst() {}, finishLaunchRepairModal() {},
    showToast: message => assert.fail(message),
  });
  context.localStorage.setItem('gameDir', 'directory-a');
  context.localStorage.setItem('memoryMode', 'auto');
  context.localStorage.setItem('playerName', '玩家');
  loadFunctions(context, 'js/pages/home.js', ['createLaunchTaskId', 'initLaunchButton', 'refreshInstanceForLaunch', 'getRequiredJavaMajor',
    'getInstanceAutoMemory', 'getSafeAutoMemory', 'parseMemoryMb', 'estimateMemoryByModCount', 'resolveInstanceJavaSelection', 'resolveManualJavaPath', 'findInstalledJava']);
  loadFunctions(context, 'js/pages/settings.js', ['readStoredMsAccounts']);
  context.initLaunchButton();
  const pending = context.window.launchMinecraftInstance();
  await listStarted.promise;
  context.localStorage.setItem('gameDir', 'directory-b');
  context.instancesCacheGameDir = 'directory-b';
  context.instancesCache = [{ name: '同名整合包', mc_version: '1.21', packRecommendedMemory: 8192 }];
  listed.resolve([{ name: '同名整合包', instanceIdentity: 'original-pack', mc_version: '1.16.5', packRecommendedMemory: 6144 }]);
  await pending;
  assert.deepEqual(requiredMajors, [8]);
  assert.equal(launchOptions.java_path, 'java8');
  assert.equal(launchOptions.memory_mb, 6144);
  assert.equal(launchOptions.game_dir, 'directory-a');
  assert.equal(launchOptions.version_name, '同名整合包');
  assert.equal(launchOptions.expected_instance_identity, 'original-pack');
  assert.ok(Number.isInteger(launchOptions.startup_timing.java_ms));
  assert.ok(launchOptions.startup_timing.frontend_ms >= launchOptions.startup_timing.java_ms);
});

function launchCredentialsContext({ accounts = [], totalMemory = 8192, instance = { modCount: 251 }, waitForJava = false, offlineAllowed = true, checkOfflineAccess,
  launch = async () => '启动成功',
  refresh = async () => ({ uuid: 'a', name: '玩家甲', access_token: 'new', refresh_token: 'rotated' }) } = {}) {
  const context = createContext();
  const javaStarted = deferred();
  const javaReady = deferred();
  const launches = [];
  const refreshCalls = [];
  const toasts = [];
  let memoryReads = 0;
  let policyReads = 0;
  const offlineAccessRequests = [];
  let cleanedListeners = 0;
  const eventListeners = new Map();
  const button = { style: {}, addEventListener(name, handler) { if (name === 'click') this.click = handler; } };
  const selector = { value: '整合包', selectedOptions: [{ dataset: { instanceIdentity: 'pack-id' } }], addEventListener() {} };
  const offlineModeButton = recoveryUiNode();
  offlineModeButton.setAttribute = (name, value) => { offlineModeButton[name] = value; };
  const tauri = {
    core: { invoke: async (command, args) => {
      const protectedReply = mockAccountProtection(command, args);
      if (protectedReply !== undefined) return protectedReply;
      if (command === 'get_system_memory') { memoryReads++; return totalMemory; }
      if (command === 'refresh_ms_login') { refreshCalls.push(args.refreshToken); return refresh(args); }
      if (command === 'get_offline_policy') { policyReads++; return { offline_allowed: offlineAllowed }; }
      if (command === 'get_offline_access') {
        offlineAccessRequests.push(args);
        if (checkOfflineAccess) return checkOfflineAccess(args);
        if (offlineAllowed || args.onlineAccountAccessToken === 'proof-after-refresh') return { status: 'allowed' };
        return {
          status: 'denied',
          message: args.onlineAccountUuid ? '当前账号失效，请到设置页重新登录。' : '当前地区暂不开放离线模式。',
        };
      }
      assert.equal(command, 'launch_minecraft');
      launches.push(args.options);
      return launch(args.options);
    } },
    event: { listen: async (name, listener) => {
      eventListeners.set(name, listener);
      return () => { cleanedListeners++; if (eventListeners.get(name) === listener) eventListeners.delete(name); };
    } },
  };
  Object.assign(context, {
    document: { getElementById: id => ({ launchBtn: button, versionSelector: selector, modeOffline: offlineModeButton }[id] || null) },
    window: {}, console: { log() {}, warn() {} }, setTimeout() {}, escapeHtml: String,
    isLaunching: false, activeLaunchTask: null, msAccountRefreshTasks: new Map(), msAccountRefreshQueue: new Set(),
    msAccountRefreshFailures: new Map(),
    initOpenSelectedInstanceButton() {}, loadInstalledVersions() {}, migrateInstanceSettings() {},
    waitForTauri: async () => tauri,
    refreshInstanceForLaunch: async () => instance,
    resolveInstanceJavaSelection: () => ({ mode: 'auto', requiredMajor: 21 }),
    findInstalledJava: async () => { javaStarted.resolve(); if (waitForJava) await javaReady.promise; return { path: 'java21' }; },
    createPetalBurst() {}, finishLaunchRepairModal() {}, resetLaunchBtn() {},
    showToast: message => toasts.push(message),
  });
  context.localStorage.setItem('gameDir', 'game');
  context.localStorage.setItem('memoryMode', 'auto');
  context.localStorage.setItem('memAlloc', '4096');
  context.localStorage.setItem('playerName', '离线玩家');
  context.localStorage.setItem('msAccounts', JSON.stringify(accounts));
  context.localStorage.setItem('loginMode', accounts.length ? 'online' : 'offline');
  loadFunctions(context, 'js/pages/home.js', ['createLaunchTaskId', 'initLaunchButton', 'getSafeAutoMemory', 'getInstanceAutoMemory', 'parseMemoryMb', 'estimateMemoryByModCount']);
  loadFunctions(context, 'js/pages/settings.js', ['readStoredMsAccounts', 'refreshMsAccountForLaunch',
    'prioritizeMsAccountRefresh', 'refreshSavedMsAccountsAtStartup', 'isMsAccountAccessExpired']);
  context.initLaunchButton();
  return { context, launches, refreshCalls, toasts, javaStarted, javaReady, button, eventListeners, offlineModeButton, offlineAccessRequests,
    get memoryReads() { return memoryReads; }, get policyReads() { return policyReads; },
    get cleanedListeners() { return cleanedListeners; } };
}

for (const cachedMatch of [true, false]) {
  test(cachedMatch ? '启动直接使用缓存中匹配的本机 Java' : '快查无结果后直接使用全盘发现的匹配 Java', async () => {
    const { context, launches, toasts } = launchCredentialsContext();
    const tauri = await context.waitForTauri();
    const originalInvoke = tauri.core.invoke;
    const localRuntime = String.raw`E:\java\21java\bin\java.exe`;
    const localRuntimeInfo = { path: localRuntime, major: 21, is_64_bit: true, requires_confirmation: false };
    const scans = [];
    const notifications = [];
    context.CustomEvent = class {
      constructor(type, { detail }) { Object.assign(this, { type, detail }); }
    };
    context.document.dispatchEvent = event => notifications.push(event);
    if (cachedMatch) {
      context.saveCachedJavaList([
        { path: localRuntime, major: 21, requires_confirmation: true },
        { path: 'older-cached-java', major: 0 },
        { path: 'java25', major: 25 },
        { path: localRuntime, major: 21 },
      ], 'game');
    }
    loadFunctions(context, 'js/pages/home.js', ['findInstalledJava']);
    tauri.core.invoke = async (command, args) => {
      if (command === 'find_automatic_java') {
        scans.push(args);
        assert.equal(args.expectedMajor, 21);
        if (cachedMatch) {
          assert.deepEqual(Array.from(args.candidatePaths), [localRuntime, 'older-cached-java']);
          return localRuntimeInfo;
        }
        return args.deepScan === true ? localRuntimeInfo : null;
      }
      assert.notEqual(command, 'download_java');
      assert.notEqual(command, 'probe_selected_java');
      return originalInvoke(command, args);
    };
    await context.window.launchMinecraftInstance();
    assert.deepEqual(scans.map(args => Boolean(args.deepScan)), cachedMatch ? [false] : [false, true]);
    assert.ok(scans[0].searchId);
    assert.ok(scans.every(args => args.searchId === scans[0].searchId));
    assert.equal(launches[0].java_path, localRuntime);
    assert.equal(context.getCachedJavaList()[0].requires_confirmation, false);
    assert.equal(context.localStorage.getItem('selectedJavaPath'), null);
    assert.deepEqual(Array.from(toasts), []);
    assert.equal(notifications[0].type, 'oaoi:java-runtime-selected');
    assert.equal(notifications[0].detail.gameDir, 'game');
  });
}

test('本机 Java 全盘回退沿用查找编号、可取消且迟到完成不会下载', { timeout: 1000 }, async () => {
  const { context, button, launches, toasts } = launchCredentialsContext();
  const tauri = await context.waitForTauri();
  const originalInvoke = tauri.core.invoke;
  const waitingForDeepScan = deferred();
  const deepScan = deferred();
  const timers = new Map();
  const scans = [];
  const cancelled = [];
  Object.assign(context, {
    setTimeout(callback, delay) { timers.set(delay, callback); return delay; },
    clearTimeout: id => timers.delete(id),
  });
  loadFunctions(context, 'js/pages/home.js', ['findInstalledJava', 'resetLaunchBtn']);
  tauri.core.invoke = async (command, args) => {
    if (command === 'cancel_find_java') { cancelled.push(args.searchId); return; }
    if (command !== 'find_automatic_java') {
      assert.notEqual(command, 'download_java');
      return originalInvoke(command, args);
    }
    scans.push(args);
    if (scans.length > 2) return { path: 'java-retry', major: 21, is_64_bit: true };
    if (!args.deepScan) return null;
    waitingForDeepScan.resolve();
    return deepScan.promise;
  };

  const first = button.click();
  await waitingForDeepScan.promise;
  assert.equal(scans[1].searchId, scans[0].searchId);
  assert.match(button.innerHTML, /查找本机 Java 21 · 取消/);
  assert.equal(timers.has(31000), false);
  button.click();
  await first;
  assert.deepEqual(cancelled, [scans[0].searchId]);
  assert.match(toasts[0], /已取消查找/);
  assert.equal(launches.length, 0);

  await button.click();
  assert.notEqual(scans[2].searchId, scans[0].searchId);
  deepScan.resolve(null);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(launches.map(options => options.java_path), ['java-retry']);
});

for (const exit of ['取消', '超时']) {
  test(`自动查找 Java 挂起时可${exit}，迟到的结果不会启动或写入缓存`, { timeout: 1000 }, async () => {
    const state = launchCredentialsContext();
    const { context, button, launches } = state;
    const tauri = await context.waitForTauri();
    const invoke = tauri.core.invoke;
    const waiting = deferred();
    const late = deferred();
    const pendingCancellation = deferred();
    const timers = new Map();
    const cancelled = [];
    const searchIds = [];
    Object.assign(context, {
      setTimeout: (callback, delay) => { timers.set(delay, callback); return delay; },
      clearTimeout: delay => timers.delete(delay),
    });
    loadFunctions(context, 'js/pages/home.js', ['findInstalledJava', 'resetLaunchBtn']);
    tauri.core.invoke = (command, args) => {
      if (command === 'find_automatic_java') {
        searchIds.push(args.searchId);
        if (searchIds.length > 1) return Promise.resolve({ major: 21, is_64_bit: true, path: 'java-retry' });
        waiting.resolve();
        return late.promise;
      }
      if (command === 'cancel_find_java') {
        cancelled.push(args.searchId);
        return pendingCancellation.promise;
      }
      return invoke(command, args);
    };

    const pending = button.click();
    await waiting.promise;
    assert.equal(button.style.pointerEvents, '');
    assert.match(button.innerHTML, /取消查找 Java/);
    assert.ok(searchIds[0]);
    if (exit === '取消') button.click();
    else {
      const watchdog = [...timers].find(([delay]) => delay >= 30000 && delay < 60000);
      assert.ok(watchdog);
      watchdog[1]();
    }
    await pending;
    assert.deepEqual(cancelled, [searchIds[0]]);
    assert.match(state.toasts[0], new RegExp(exit));
    assert.match(button.innerHTML, /启动游戏/);
    assert.equal(launches.length, 0);
    assert.equal(timers.size, 0);

    await button.click();
    assert.notEqual(searchIds[1], searchIds[0]);
    assert.equal(launches[0].java_path, 'java-retry');
    late.resolve({ major: 21, is_64_bit: true, path: 'java-late' });
    pendingCancellation.resolve();
    await new Promise(resolve => setImmediate(resolve));
    assert.deepEqual(Array.from(context.getCachedJavaList(), java => java.path), ['java-retry']);
    assert.equal(launches.length, 1);
  });
}

test('手动完整修复保留实例身份，警告不会替换修复进度', async () => {
  const ready = deferred();
  const finished = deferred();
  const state = launchCredentialsContext({ launch: options => { ready.resolve(options); return finished.promise; } });
  const dialogs = [];
  state.context.updateLaunchRepairModal = (_, payload, task) => dialogs.push([payload.stage, task.fullRepair]);
  const pending = state.context.window.launchMinecraftInstance('整合包', 'pack-id', { fullRepair: true });
  const options = await ready.promise;
  assert.equal(options.expected_instance_identity, 'pack-id');
  assert.equal(options.full_repair, true);
  const progress = state.eventListeners.get('install-progress');
  progress({ payload: { task_id: options.launch_task_id, stage: 'repair', repairing: false } });
  assert.deepEqual(dialogs, [['repair', true]]);
  const payload = { task_id: options.launch_task_id, stage: 'warning', detail: '部分资源待补齐' };
  progress({ payload: { ...payload, task_id: '旧任务' } });
  progress({ payload });
  progress({ payload });
  assert.deepEqual(state.toasts, ['部分资源待补齐']);
  assert.deepEqual(dialogs, [['repair', true]]);
  finished.resolve('启动成功');
  await pending;

  const ordinary = launchCredentialsContext();
  await ordinary.context.window.launchMinecraftInstance();
  assert.equal(ordinary.launches[0].full_repair, false);
});

test('实例详情的完整修复按钮通过同一启动入口提交，不触发打开目录', async () => {
  const context = createContext();
  const button = () => ({ handlers: [], addEventListener(_name, listener) { this.handlers.push(listener); } });
  const repair = button();
  const launch = button();
  const folder = { ...button(), dataset: { sub: '' } };
  const home = { classList: { add() {} } };
  const launches = [];
  const folderCalls = [];
  const nodes = { instanceFullRepairBtn: repair, instanceLaunchBtn: launch, pageHome: home };
  Object.assign(context, {
    document: {
      getElementById: id => nodes[id] || null,
      querySelector: () => null,
      querySelectorAll: selector => ({
        '.instance-folder-btn[data-sub]': [folder],
        '.instance-folder-btn': [repair, folder],
      })[selector] || [],
    },
    window: {
      addEventListener() {},
      launchMinecraftInstance: (name, identity, { fullRepair }) => launches.push([name, identity, fullRepair]),
    },
    ensureModpackExportModal() {}, bindModListEvents() {}, bindModUpdateListEvents() {},
    bindModUpdateCacheEvents() {}, scheduleQuickAccessFit() {},
    currentDetailInstance: '测试实例', currentDetailInfo: { instanceIdentity: '本次身份' },
    instanceDetailContextSeq: 1, isCurrentDetailContext: () => true,
    waitForTauri: async () => ({ core: { invoke: async (command, params) => folderCalls.push([command, params.subDir]) } }),
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['initInstanceDetailPage']);
  context.initInstanceDetailPage();
  assert.equal(repair.handlers.length, 1);
  repair.handlers[0]();
  launch.handlers[0]();
  assert.deepEqual(launches, [['测试实例', '本次身份', true], ['测试实例', '本次身份', false]]);
  assert.deepEqual(folderCalls, []);
  await folder.handlers[0]();
  assert.deepEqual(folderCalls, [['open_folder', '']]);
});

function installOfflinePolicyFixture(context, cachedOfflineAllowed) {
  const relativePath = 'js/offline_policy.js';
  vm.runInContext(fs.readFileSync(path.join(__dirname, '..', relativePath), 'utf8'), context, { filename: relativePath });
  context.localStorage.setItem('offlinePolicyCache', JSON.stringify({
    savedAt: Date.now(), policy: { offline_allowed: cachedOfflineAllowed },
  }));
}

async function installGameLifecycleListeners(state) {
  Object.assign(state.context, {
    crashAnalysisSeq: 0, activeCrashAnalysisTask: null, showCrashModal() {}, reportedLaunchCrashes: new Set(),
  });
  loadFunctions(state.context, 'js/pages/home.js', ['resetLaunchBtn', 'handleGameCrash', 'initGameLifecycleListeners']);
  await state.context.initGameLifecycleListeners();
}

test('启动拒绝旧设置中的超长离线玩家名', async () => {
  const state = launchCredentialsContext();
  state.context.localStorage.setItem('playerName', '12345678901234567');
  await state.context.window.launchMinecraftInstance();
  assert.equal(state.launches.length, 0);
  assert.match(state.toasts.at(-1), /最多 16 个字符/);
});

test('JVM 参数读取失败会注销本轮启动监听', async () => {
  const state = launchCredentialsContext();
  state.context.getGlobalJvmArgs = () => { throw new Error('模拟 JVM 默认参数写入失败'); };
  await state.context.window.launchMinecraftInstance();
  assert.equal(state.launches.length, 0);
  assert.equal(state.cleanedListeners, 3);
  assert.equal(state.eventListeners.size, 0);
});

test('普通启动仅在必要文件开始修复时打开当前任务的进度', async () => {
  const started = deferred();
  const finished = deferred();
  const state = launchCredentialsContext({ launch: () => { started.resolve(); return finished.promise; } });
  const repairs = [];
  state.context.updateLaunchRepairModal = (name, payload) => repairs.push({ name, payload });
  const pending = state.context.window.launchMinecraftInstance();
  await started.promise;
  const listener = state.eventListeners.get('install-progress');
  for (const task_id of [undefined, 'other-directory-install', 'previous-launch']) {
    listener({ payload: { name: '整合包', task_id, stage: 'libraries', repairing: true } });
  }
  const task_id = state.launches[0].launch_task_id;
  for (const stage of ['repair', 'logging', 'natives', 'assets-preflight', 'assets']) {
    listener({ payload: { name: '整合包', task_id, stage, current: 0, total: 0, cancellable: true } });
  }
  assert.equal(repairs.length, 0);
  assert.match(state.button.innerHTML, /正在检查文件/);
  listener({ payload: { name: '整合包', task_id, stage: 'libraries', current: 1, total: 2, repairing: true } });
  assert.equal(repairs.length, 1);
  listener({ payload: { task_id, stage: 'repair', current: 1, total: 1, cancellable: false } });
  assert.equal(repairs.length, 2);
  state.eventListeners.get('launch-window-waiting')({ payload: { launch_task_id: task_id } });
  listener({ payload: { task_id, stage: 'libraries', repairing: true, cancellable: true } });
  assert.equal(repairs.length, 2);
  assert.match(state.button.innerHTML, /等待游戏窗口/);
  finished.resolve('启动成功');
  await pending;
});

test('普通启动仅检查时不弹窗，仍能从启动按钮取消', async () => {
  const started = deferred();
  const finished = deferred();
  const cancellation = deferred();
  const state = launchCredentialsContext({ launch: options => { started.resolve(options); return finished.promise; } });
  state.context.updateLaunchRepairModal = () => assert.fail('例行检查不能打开弹窗');
  state.context.finishLaunchRepairModal = () => assert.fail('例行检查不能更新旧弹窗');
  const tauri = await state.context.waitForTauri();
  const invoke = tauri.core.invoke;
  const cancelled = [];
  tauri.core.invoke = (command, args) => {
    if (command !== 'cancel_launch_repair') return invoke(command, args);
    cancelled.push(args.launchTaskId);
    return cancellation.promise;
  };

  const pending = state.button.click();
  const options = await started.promise;
  state.eventListeners.get('install-progress')({
    payload: { task_id: options.launch_task_id, stage: 'repair', cancellable: true },
  });
  assert.equal(state.button.style.pointerEvents, '');
  const cancel = state.button.click();
  assert.match(state.button.innerHTML, /正在取消检查/);
  await state.button.click();
  assert.deepEqual(cancelled, [options.launch_task_id]);
  cancellation.resolve('已取消');
  await cancel;
  finished.reject({ kind: 'launch-repair-cancelled', message: '已取消启动前文件检查' });
  await pending;
  assert.equal(state.context.activeLaunchTask, null);
  assert.equal(state.eventListeners.size, 0);
});

test('Fabric 升级按操作标识接收进度，不接收另一目录同名实例的组件下载', async () => {
  const context = createContext();
  const started = deferred();
  const finished = deferred();
  const states = [];
  let listener;
  let submitted;
  Object.assign(context, {
    fabricUpgradeRunning: false, fabricUpgradeSeq: 0,
    currentDetailInstance: '同名实例',
    currentDetailInfo: { loader_type: 'fabric', loader_version: 'old', mc_version: '1.21.1', instanceIdentity: 'original-fabric' },
    document: { getElementById: () => ({ dataset: { targetLoader: 'new' } }) },
    showConfirm: async () => true, isCurrentDetailContext: () => true,
    createUiTaskId: () => 'fabric-current', setFabricUpgradeButton: value => states.push(value),
    applyFabricUpgradeResult() {}, showToast() {}, refreshFabricUpgradeButton() {},
    waitForTauri: async () => ({ event: { listen: async (_, handler) => { listener = handler; return () => {}; } },
      core: { invoke: (_, args) => { submitted = args; started.resolve(); return finished.promise; } } }),
  });
  context.localStorage.setItem('gameDir', 'directory-b');
  context.fabricUpgradeCandidate = { gameDir: 'directory-b', instanceName: context.currentDetailInstance,
    info: context.currentDetailInfo, version: 'new' };
  loadFunctions(context, 'js/pages/instance-detail.js', ['upgradeCurrentFabricLoader']);
  const pending = context.upgradeCurrentFabricLoader();
  await started.promise;
  const before = states.length;
  for (const task_id of [undefined, 'directory-a-install', 'previous-upgrade']) {
    listener({ payload: { task_id, name: '同名实例', stage: 'fabric-libs', current: 8, total: 10 } });
  }
  assert.equal(states.length, before);
  assert.equal(submitted.progressId, 'fabric-current');
  assert.equal(submitted.expectedInstanceIdentity, 'original-fabric');
  listener({ payload: { task_id: submitted.progressId, name: '同名实例', stage: 'fabric-libs', current: 2, total: 10 } });
  assert.equal(states.at(-1).text, '更新 2/10');
  finished.resolve({ newLoaderVersion: 'new' });
  await pending;
});

test('Fabric 提交结果只刷新原实例身份的缓存与详情', () => {
  const context = createContext();
  const source = { name: '同名实例', instanceIdentity: 'old', loader_version: '0.14.0' };
  const current = { ...source, instanceIdentity: 'new', loader_version: '0.15.0' };
  Object.assign(context, { instancesCache: [current], currentDetailInfo: current, isCurrentDetailContext: () => true,
    document: { getElementById: () => assert.fail('同名新实例不接收旧升级结果') } });
  context.localStorage.setItem('gameDir', 'game');
  loadFunctions(context, 'js/pages/instance-detail.js', ['applyFabricUpgradeResult']);
  context.applyFabricUpgradeResult({ newLoaderVersion: '0.18.0' }, 'game', source.name, source);
  assert.equal(source.loader_version, '0.18.0');
  assert.equal(current.loader_version, '0.15.0');
});

for (const oldEvent of ['game-exited', 'game-crashed']) {
  test('页面重载后旧游戏的 ' + oldEvent + ' 不清除同名实例的新启动任务', async () => {
    // 两个独立上下文模拟重载前后的页面，游戏后端仍保留第一页的任务编号。
    const oldPage = launchCredentialsContext();
    await oldPage.context.window.launchMinecraftInstance();
    const oldId = oldPage.launches[0].launch_task_id;
    const launchStarted = deferred();
    const launchReady = deferred();
    const newPage = launchCredentialsContext({
      launch: async () => { launchStarted.resolve(); return launchReady.promise; },
    });
    await installGameLifecycleListeners(newPage);
    const pending = newPage.context.window.launchMinecraftInstance();
    await launchStarted.promise;
    const newId = newPage.launches[0].launch_task_id;
    assert.equal(typeof newId, 'string');
    assert.match(newId, /^[0-9a-f]{32}$/);
    assert.notEqual(newId, oldId);
    const waitingText = newPage.button.innerHTML;
    for (const name of ['launch-window-waiting', 'launch-window-ready', oldEvent]) {
      await newPage.eventListeners.get(name)({ payload: { version: '整合包', launch_task_id: oldId, exit_code: 0 } });
    }
    assert.equal(newPage.context.activeLaunchTask.id, newId);
    assert.equal(newPage.context.isLaunching, true);
    assert.equal(newPage.button.innerHTML, waitingText);
    launchReady.resolve('启动成功');
    await pending;
    assert.match(newPage.button.innerHTML, /启动成功/);
    await newPage.eventListeners.get('game-exited')({ payload: { launch_task_id: newId, exit_code: 0 } });
    assert.equal(newPage.context.activeLaunchTask, null);
    assert.equal(newPage.context.isLaunching, false);
    assert.equal(newPage.button.innerHTML, '<span>启动游戏</span>');
    assert.deepEqual(newPage.toasts, []);
  });
}

test('安全随机源不可用时启动错误走统一恢复流程，不提交没有身份的任务', async () => {
  const state = launchCredentialsContext();
  const timers = new Map();
  let nextTimer = 0;
  loadFunctions(state.context, 'js/pages/home.js', ['resetLaunchBtn']);
  state.context.crypto = undefined;
  state.context.setTimeout = callback => { timers.set(++nextTimer, callback); return nextTimer; };
  state.context.clearTimeout = handle => timers.delete(handle);
  await state.context.window.launchMinecraftInstance();
  assert.equal(state.launches.length, 0);
  assert.equal(state.toasts.length, 1);
  assert.equal(timers.size, 1);
  timers.values().next().value();
  assert.equal(state.context.isLaunching, false);
  assert.equal(state.context.activeLaunchTask, null);
  assert.equal(state.button.style.pointerEvents, '');
  assert.equal(state.button.innerHTML, '<span>启动游戏</span>');
});

for (const scenario of [
  { name: '8 GB 机器上的 251 个 Mod', expected: 6144 },
  { name: '过高的整合包推荐值', instance: { packRecommendedMemory: 32768 }, expected: 6144 },
  { name: '4 GB 机器保留系统内存', totalMemory: 4096, expected: 3072 },
  { name: '低内存机器仍满足后端最低值', totalMemory: 1024, expected: 512 },
  { name: '物理内存充足时保留推荐值', totalMemory: 16384, expected: 10240 },
  { name: '缺少实例信息时裁剪全局备用值', instance: null, memAlloc: 10240, expected: 6144 },
  { name: '全局手动值保持原意', memoryMode: 'manual', memAlloc: 10240, expected: 10240, reads: 0 },
  { name: '实例手动值优先于自动模式', instanceMemory: 7168, expected: 7168, reads: 0 },
]) {
  test(`启动自动内存：${scenario.name}`, async () => {
    const state = launchCredentialsContext(scenario);
    if (scenario.memoryMode) state.context.localStorage.setItem('memoryMode', scenario.memoryMode);
    if (scenario.memAlloc) state.context.localStorage.setItem('memAlloc', scenario.memAlloc);
    if (scenario.instanceMemory) state.context.localStorage.setItem('game/整合包/mem', scenario.instanceMemory);
    await state.context.window.launchMinecraftInstance();
    assert.equal(state.launches[0]?.memory_mb, scenario.expected);
    assert.equal(state.memoryReads, scenario.reads ?? 1);
    assert.equal(state.toasts.length, 0);
  });
}

test('物理内存读取无效时不提交未限制的自动值，并允许重新启动', async () => {
  const state = launchCredentialsContext({ totalMemory: 0 });
  await state.context.window.launchMinecraftInstance();
  assert.equal(state.launches.length, 0);
  assert.equal(state.context.isLaunching, false);
  assert.match(state.toasts[0], /自动内存计算失败/);
});

test('按副本恢复正版启动：直接使用已有登录凭据，不强制再次刷新', async () => {
  const state = launchCredentialsContext({ accounts: [{ uuid: 'a', name: '玩家甲', access_token: 'existing' }],
    refresh: async () => { throw new Error('不应触发启动前刷新'); } });
  installOfflinePolicyFixture(state.context, false);
  await state.context.window.launchMinecraftInstance();
  assert.equal(state.launches.length, 1);
  assert.equal(state.launches[0].access_token, 'existing');
  assert.equal(state.launches[0].uuid, 'a');
  assert.equal(state.policyReads, 0);
  assert.deepEqual(state.refreshCalls, []);
  assert.deepEqual(state.toasts, []);
});

test('仅有刷新凭据的正版账号可以主动刷新后启动', async () => {
  const state = launchCredentialsContext({ accounts: [{ uuid: 'a', refresh_token: 'refresh' }] });
  await state.context.window.launchMinecraftInstance();
  assert.equal(state.launches.length, 1);
  assert.equal(state.launches[0].access_token, 'new');
  assert.equal(state.launches[0].player_name, '玩家甲');
  assert.deepEqual(state.refreshCalls, ['refresh']);
  assert.deepEqual(state.toasts, []);
});

test('实例扫描期间同一账号完成首次刷新，首页使用补齐后的凭据', async () => {
  const entered = deferred();
  const scanned = deferred();
  const state = launchCredentialsContext({ accounts: [{ uuid: 'a', name: '玩家甲', refresh_token: 'refresh' }] });
  state.context.refreshInstanceForLaunch = () => { entered.resolve(); return scanned.promise; };
  const launch = state.context.window.launchMinecraftInstance();
  await entered.promise;
  await state.context.refreshMsAccountForLaunch('a');
  scanned.resolve({ modCount: 0 });
  await launch;
  assert.equal(state.launches[0].access_token, 'new');
  assert.equal(state.launches[0].uuid, 'a');
  assert.deepEqual(state.toasts, []);
});

for (const outcome of ['success', 'second-error', 'game-started', 'account-changed']) {
  test('后端在启动过程中报告凭据过期时按原实例重试一次 ' + outcome, async () => {
    const initialExpiry = Date.now() + 60_000;
    const newerExpiry = initialExpiry + 60_000;
    const expired = { kind: 'online-account-expired', message: '访问令牌已过期' };
    const state = launchCredentialsContext({
      accounts: [{ ...sessionAccountA, access_token_expires_at_ms: initialExpiry }, sessionAccountB],
      refresh: async () => {
        if (outcome === 'account-changed') state.context.localStorage.setItem('activeAccountIdx', 1);
        return { ...sessionAccountA, access_token: 'fresh', access_token_expires_at_ms: newerExpiry };
      },
      launch: async options => {
        if (state.launches.length > 1 && outcome === 'success') return '启动成功';
        if (outcome === 'game-started') state.eventListeners.get('launch-window-waiting')({
          payload: { launch_task_id: options.launch_task_id },
        });
        throw expired;
      },
    });
    await state.context.window.launchMinecraftInstance();
    assert.equal(state.launches[0].access_token_expires_at_ms, initialExpiry);
    assert.deepEqual(state.refreshCalls, outcome === 'game-started' ? [] : ['refresh-a']);
    if (outcome === 'game-started' || outcome === 'account-changed') {
      assert.equal(state.launches.length, 1);
      if (outcome === 'account-changed') assert.match(state.toasts.at(-1), /所选账号或登录模式已改变/);
    } else {
      assert.equal(state.launches.length, 2);
      assert.deepEqual({ ...state.launches[1] }, { ...state.launches[0],
        access_token: 'fresh', online_account_access_token: 'fresh', access_token_expires_at_ms: newerExpiry });
    }
  });
}

test('旧刷新失败不覆盖期间重新登录的凭据，失败任务清理后允许重试', async () => {
  const response = deferred();
  const started = deferred();
  let calls = 0;
  const state = launchCredentialsContext({ accounts: [{ uuid: 'a', name: '玩家甲', access_token: 'old', refresh_token: 'old-refresh' }],
    refresh: async () => {
      if (++calls === 1) { started.resolve(); return response.promise; }
      return { uuid: 'a', name: '新账号名', access_token: 'retried', refresh_token: 'retried-refresh' };
    } });
  const pending = state.context.refreshMsAccountForLaunch('a');
  await started.promise;
  state.context.localStorage.setItem('msAccounts', JSON.stringify([{ uuid: 'a', name: '重新登录', access_token: 'new-login', refresh_token: 'new-refresh' }]));
  response.reject(new Error('旧刷新失效'));
  assert.equal((await pending).access_token, 'new-login');
  assert.equal(vm.runInContext('msAccountRefreshTasks.size', state.context), 0);
  assert.equal((await state.context.refreshMsAccountForLaunch('a')).access_token, 'retried');
  assert.deepEqual(state.refreshCalls, ['old-refresh', 'new-refresh']);
});

test('同一账号重新授权后直接用新凭据启动，旧刷新完成也不会覆盖', async () => {
  const response = deferred();
  const state = launchCredentialsContext({ accounts: [sessionAccountA], refresh: () => response.promise });
  const refresh = state.context.refreshMsAccountForLaunch('a');
  const renewed = { ...sessionAccountA, access_token: 'new-login', refresh_token: 'new-refresh' };
  await state.context.updateMsAccountStore(() => ({ accounts: [renewed] }));
  const launch = state.context.window.launchMinecraftInstance();
  try {
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(state.launches[0]?.access_token, 'new-login');
    assert.deepEqual(state.refreshCalls, ['refresh-a']);
  } finally {
    response.resolve({ ...sessionAccountA, access_token: 'stale-fresh' });
    await Promise.all([refresh, launch]);
  }
  assert.equal(state.context.readActiveMsAccount().access_token, 'new-login');
});

test('需要正版证明的离线启动遇到官方 401 时刷新没有本地过期时间的账号', async () => {
  const state = launchCredentialsContext({
    accounts: [sessionAccountA],
    offlineAllowed: false,
    checkOfflineAccess: args => ({
      status: args.onlineAccountAccessToken === 'new' ? 'allowed' : 'denied',
      reason: args.onlineAccountAccessToken === 'new' ? undefined : 'token_expired',
    }),
  });
  state.context.localStorage.setItem('loginMode', 'offline');
  installOfflinePolicyFixture(state.context, false);
  await state.context.window.launchMinecraftInstance();
  assert.deepEqual(state.refreshCalls, ['refresh-a']);
  assert.deepEqual(state.offlineAccessRequests.map(args => args.onlineAccountAccessToken), ['access-a', 'new']);
  assert.equal(state.launches[0].access_token, null);
  assert.equal(state.launches[0].online_account_access_token, 'new');
});

test('正版启动等待当前账号已发出的刷新，并在完成后读取新令牌', async () => {
  const response = deferred();
  const state = launchCredentialsContext({
    accounts: [{ uuid: 'a', name: '玩家甲', access_token: 'old', refresh_token: 'refresh-a' }],
    refresh: () => response.promise,
  });
  const refresh = state.context.refreshMsAccountForLaunch('a');
  const launch = state.context.window.launchMinecraftInstance();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(state.refreshCalls, ['refresh-a']);
  assert.equal(state.launches.length, 0);
  response.resolve({ uuid: 'a', name: '玩家甲', access_token: 'fresh' });
  await Promise.all([refresh, launch]);
  assert.equal(state.launches.length, 1);
  assert.equal(state.launches[0].access_token, 'fresh');
});

test('启动已切换的排队账号时优先刷新该账号，慢请求仍运行也能用新令牌启动', async () => {
  const first = deferred();
  const active = deferred();
  const state = launchCredentialsContext({
    accounts: [sessionAccountA, sessionAccountB],
    refresh: ({ refreshToken }) => refreshToken === 'refresh-a' ? first.promise : active.promise,
  });
  const startupRefresh = state.context.refreshSavedMsAccountsAtStartup(
    () => Number(state.context.localStorage.getItem('activeAccountIdx')), () => {},
  );
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(state.refreshCalls, ['refresh-a']);
  state.context.localStorage.setItem('activeAccountIdx', 1);
  const launch = state.context.window.launchMinecraftInstance();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(state.refreshCalls, ['refresh-a', 'refresh-b']);
  assert.equal(state.launches.length, 0);
  active.resolve({ ...sessionAccountB, access_token: 'fresh-b' });
  await launch;
  assert.equal(state.launches[0].access_token, 'fresh-b');
  assert.equal(state.launches[0].uuid, 'b');
  first.resolve(sessionAccountA);
  await startupRefresh;
  assert.deepEqual(state.refreshCalls, ['refresh-a', 'refresh-b']);
});

test('正版启动等待刷新失败时仍保留已保存的令牌', async () => {
  const response = deferred();
  const state = launchCredentialsContext({
    accounts: [{ uuid: 'a', name: '玩家甲', access_token: 'old', refresh_token: 'refresh-a' }],
    refresh: () => response.promise,
  });
  const refresh = assert.rejects(state.context.refreshMsAccountForLaunch('a'), /刷新失败/);
  const launch = state.context.window.launchMinecraftInstance();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(state.launches.length, 0);
  response.reject(new Error('模拟接口不可用'));
  await Promise.all([refresh, launch]);
  assert.equal(state.launches[0].access_token, 'old');
  assert.deepEqual(state.refreshCalls, ['refresh-a']);
});

test('启动时静默刷新遇到断网，下一次手动启动使用重试取得的令牌', async () => {
  let remainingFailures = 1;
  const state = launchCredentialsContext({
    accounts: [sessionAccountA],
    refresh: async () => {
      if (remainingFailures-- > 0) throw new Error('模拟断网');
      return { ...sessionAccountA, access_token: 'recovered', refresh_token: 'rotated' };
    },
  });
  await state.context.refreshSavedMsAccountsAtStartup(() => 0, () => {});
  assert.deepEqual(state.refreshCalls, ['refresh-a']);
  await state.context.window.launchMinecraftInstance();
  assert.deepEqual(state.refreshCalls, ['refresh-a', 'refresh-a']);
  assert.equal(state.launches[0].access_token, 'recovered');
});

test('已过期的正版令牌在本次启动刷新，失败时显示错误且不会提交旧令牌', async () => {
  const account = { ...sessionAccountA, access_token_expires_at_ms: Date.now() - 1000 };
  const expiresAt = Date.now() + 60_000;
  const success = launchCredentialsContext({
    accounts: [account],
    refresh: async () => ({ ...account, access_token: 'fresh', access_token_expires_at_ms: expiresAt }),
  });
  await success.context.window.launchMinecraftInstance();
  assert.equal(success.launches[0].access_token, 'fresh');
  assert.equal(success.context.readStoredMsAccounts()[0].access_token_expires_at_ms, expiresAt);

  const failure = launchCredentialsContext({
    accounts: [account],
    refresh: async () => { throw new Error('模拟接口暂时不可用'); },
  });
  await failure.context.window.launchMinecraftInstance();
  assert.deepEqual(failure.refreshCalls, ['refresh-a']);
  assert.equal(failure.launches.length, 0);
  assert.match(failure.toasts.at(-1), /模拟接口暂时不可用/);
});

for (const policyAllowsOffline of [true, false]) {
  test(`离线启动忽略界面旧缓存：后端策略${policyAllowsOffline ? '允许时不等待刷新' : '需要凭据时等待同账号的在途刷新'}`, async () => {
    const response = deferred();
    const state = launchCredentialsContext({
      accounts: [sessionAccountA],
      offlineAllowed: policyAllowsOffline,
      refresh: () => response.promise,
    });
    state.context.localStorage.setItem('loginMode', 'offline');
    installOfflinePolicyFixture(state.context, !policyAllowsOffline);
    const refresh = state.context.refreshMsAccountForLaunch('a');
    const launch = state.context.window.launchMinecraftInstance();
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(state.launches.length, policyAllowsOffline ? 1 : 0);
    response.resolve({ ...sessionAccountA, access_token: 'proof-after-refresh' });
    await Promise.all([refresh, launch]);
    assert.deepEqual(state.refreshCalls, ['refresh-a']);
    assert.equal(state.policyReads, 1);
    assert.deepEqual(state.offlineAccessRequests.map(args => args.onlineAccountAccessToken),
      policyAllowsOffline ? ['access-a'] : ['access-a', 'proof-after-refresh']);
    assert.equal(state.launches[0].access_token, null);
    assert.equal(state.launches[0].online_account_access_token, policyAllowsOffline ? 'access-a' : 'proof-after-refresh');
  });
}

for (const [reason, expected] of [
  ['微软刷新令牌失败：服务暂时异常，请稍后再试。', 'unavailable'],
  ['刷新Token失败: 请求连接失败', 'unavailable'],
  ['微软刷新令牌失败：授权已失效，请重新登录微软账号。', 'denied'],
]) {
  test(`离线选择等待刷新以及后台刷新先结束均能区分 ${reason}`, async () => {
    const response = deferred();
    const state = launchCredentialsContext({ accounts: [sessionAccountA], offlineAllowed: false, refresh: () => response.promise });
    installOfflinePolicyFixture(state.context, false);
    const refresh = state.context.refreshMsAccountForLaunch('a');
    const pending = state.context.getOfflineAccess({ waitForAccountRefresh: true });
    await new Promise(resolve => setImmediate(resolve));
    response.reject(new Error(reason));
    await assert.rejects(refresh);
    assert.equal((await pending).status, expected);
    assert.equal((await state.context.getOfflineAccess({ waitForAccountRefresh: true })).status, expected);
  });
}

test('无正版账号时也以启动时的后端离线判定为准', async () => {
  const state = launchCredentialsContext({ offlineAllowed: false });
  installOfflinePolicyFixture(state.context, true);
  await state.context.window.launchMinecraftInstance();
  assert.equal(state.policyReads, 0);
  assert.equal(state.offlineAccessRequests.length, 1);
  assert.equal(state.launches.length, 0);
  assert.equal(state.offlineModeButton.classList.contains('restricted'), true);
  assert.match(state.toasts.at(-1), /当前地区暂不开放离线模式/);
});

test('查离线资格时换号会结束旧启动，资格请求仍只检查发起时的账号', async () => {
  const started = deferred();
  const reply = deferred();
  const state = launchCredentialsContext({
    accounts: [sessionAccountA, sessionAccountB],
    checkOfflineAccess: () => { started.resolve(); return reply.promise; },
  });
  state.context.localStorage.setItem('loginMode', 'offline');
  installOfflinePolicyFixture(state.context, false);
  const pending = state.context.window.launchMinecraftInstance();
  await started.promise;
  state.context.localStorage.setItem('activeAccountIdx', '1');
  reply.resolve({ status: 'allowed' });
  await pending;
  assert.deepEqual(state.offlineAccessRequests.map(args => args.onlineAccountUuid), ['a']);
  assert.equal(state.launches.length, 0);
  assert.equal(state.context.isLaunching, false);
  assert.match(state.toasts.at(-1), /账号或登录模式已改变/);
});

test('离线资格确认后在扫描 Java 时切换登录模式会停止本次启动', async () => {
  const state = launchCredentialsContext({ accounts: [sessionAccountA], waitForJava: true });
  state.context.localStorage.setItem('loginMode', 'offline');
  installOfflinePolicyFixture(state.context, true);
  const pending = state.context.window.launchMinecraftInstance();
  await state.javaStarted.promise;
  state.context.localStorage.setItem('loginMode', 'online');
  state.javaReady.resolve();
  await pending;
  assert.equal(state.launches.length, 0);
  assert.equal(state.context.isLaunching, false);
  assert.match(state.toasts.at(-1), /账号或登录模式已改变/);
});

test('保存的正版账号失效时，离线按钮使用后端拒绝结果提示重新登录', async () => {
  const account = { ...sessionAccountA, access_token_expires_at_ms: Date.now() - 1000 };
  const state = launchCredentialsContext({
    accounts: [account], offlineAllowed: false,
    refresh: async () => { throw new Error('微软刷新令牌失败：授权已失效，请重新登录微软账号。'); },
  });
  state.context.localStorage.setItem('loginMode', 'offline');
  installOfflinePolicyFixture(state.context, true);
  await state.context.window.launchMinecraftInstance();
  assert.equal(state.launches.length, 0);
  assert.deepEqual(state.refreshCalls, ['refresh-a']);
  assert.deepEqual(state.offlineAccessRequests.map(args => args.onlineAccountAccessToken), ['access-a']);
  assert.equal(state.offlineModeButton.classList.contains('restricted'), true);
  assert.match(state.toasts.at(-1), /请到设置页重新登录/);
});

for (const matchingDirectory of [true, false]) {
  test(`启动刷新失败时${matchingDirectory ? '保留原目录快照' : '拒绝其他目录缓存'}`, async () => {
    const context = createContext();
    const listed = deferred();
    const started = deferred();
    Object.assign(context, {
      instancesCacheGameDir: matchingDirectory ? 'directory-a' : 'directory-b',
      instancesCache: [{ name: 'pack', mc_version: '1.16.5' }],
      console: { warn() {} },
      waitForTauri: async () => ({ core: { invoke: () => { started.resolve(); return listed.promise; } } }),
    });
    loadFunctions(context, 'js/pages/home.js', ['refreshInstanceForLaunch']);
    const pending = context.refreshInstanceForLaunch('directory-a', 'pack');
    await started.promise;
    context.instancesCache[0].mc_version = '1.21';
    context.instancesCacheGameDir = 'directory-b';
    listed.reject(new Error('模拟目录读取失败'));
    const instance = await pending;
    assert.equal(instance?.mc_version ?? null, matchingDirectory ? '1.16.5' : null);
  });
}

for (const issue of [null, { message: '版本 JSON 已损坏' }]) {
  test(`实例扫描确认${issue ? '配置损坏' : '缺失'}时在检查 Java 前停止启动`, async () => {
    const state = launchCredentialsContext();
    const previous = { name: '整合包', instanceIdentity: 'pack-id', mc_version: '1.20.1' };
    const other = { name: '其他实例', instanceIdentity: 'other-id', mc_version: '1.21.1' };
    const entries = issue ? [{ ...previous, config_issue: issue }] : [];
    const tauri = await state.context.waitForTauri();
    const invoke = tauri.core.invoke;
    tauri.core.invoke = async (command, args) => {
      if (command !== 'list_installed_versions') return invoke(command, args);
      assert.equal(args.versionName, '整合包');
      return entries;
    };
    Object.assign(state.context, {
      instancesCacheGameDir: 'game', instancesCache: [previous, other],
      resolveInstanceJavaSelection: () => assert.fail('不能查找或下载 Java'),
    });
    loadFunctions(state.context, 'js/pages/home.js', ['refreshInstanceForLaunch']);
    await state.context.window.launchMinecraftInstance();
    assert.equal(state.context.isLaunching, false);
    assert.equal(state.launches.length, 0);
    assert.equal(state.context.instancesCache.length, 1);
    assert.equal(state.context.instancesCache[0], other);
    assert.match(state.toasts.at(-1), issue ? /版本 JSON 已损坏/ : /已不存在/);
  });
}

test('启动列表刷新检测到同目录内的同名替换时停止', async () => {
  const context = createContext();
  Object.assign(context, {
    instancesCacheGameDir: 'game', instancesCache: [],
    waitForTauri: async () => ({ core: { invoke: async () => [{ name: '整合包', instanceIdentity: 'new' }] } }),
  });
  loadFunctions(context, 'js/pages/home.js', ['refreshInstanceForLaunch']);
  await assert.rejects(context.refreshInstanceForLaunch('game', '整合包', 'old'), /同名目录替换/);
});

function modCacheContext() {
  const context = createContext();
  const applied = [];
  Object.assign(context, {
    currentDetailInstance: '同名整合包', currentDetailInfo: { mc_version: '1.21', loader_type: 'fabric', instanceIdentity: 'instance-identity' },
    modUpdateSeq: 1, modUpdateLoadingKey: '', modUpdatePendingRefreshKey: '', modUpdateFailure: null,
    bindModUpdateCacheEvents() {}, applyModUpdateCacheView: view => applied.push(view),
    console: { warn() {} },
  });
  context.localStorage.setItem('gameDir', 'directory-a');
  loadFunctions(context, 'js/pages/home.js', ['normalizeInstanceGameDir']);
  loadFunctions(context, 'js/pages/instance-detail.js', ['getModUpdateCheckKey', 'getModUpdateArgs', 'loadModUpdateCache', 'warmModUpdateCache']);
  return { context, applied };
}

for (const change of ['directory', 'sequence']) {
  test(`Mod 预热等待期间切换${change === 'directory' ? '同名实例目录' : '页面序号'}，旧缓存不会写入新页面`, async () => {
    const { context, applied } = modCacheContext();
    const warmed = deferred();
    const warmStarted = deferred();
    context.waitForTauri = async () => ({ core: { invoke: async command => {
      if (command === 'get_mod_update_cache') return { name: '同名整合包', stale: true, refreshing: false };
      assert.equal(command, 'warm_mod_update_cache');
      warmStarted.resolve();
      return warmed.promise;
    } } });
    const pending = context.loadModUpdateCache({ warm: true });
    await warmStarted.promise;
    if (change === 'directory') context.localStorage.setItem('gameDir', 'directory-b');
    else context.modUpdateSeq++;
    context.modUpdateLoadingKey = '新的加载任务';
    warmed.resolve();
    await pending;
    assert.deepEqual(applied, []);
    assert.equal(context.modUpdateLoadingKey, '新的加载任务');
  });
}

for (const operation of ['loadModUpdateCache', 'warmModUpdateCache']) {
  test(`${operation} 等待桥接就绪时固定原实例参数`, async () => {
    const { context, applied } = modCacheContext();
    const bridge = deferred();
    let invokedArgs;
    context.waitForTauri = () => bridge.promise;
    const pending = context[operation]();
    context.localStorage.setItem('gameDir', 'directory-b');
    context.currentDetailInstance = '另一个实例';
    context.currentDetailInfo = { mc_version: '1.16.5', loader_type: 'forge' };
    bridge.resolve({ core: { invoke: async (_, args) => { invokedArgs = args; return {}; } } });
    await pending;
    assert.equal(invokedArgs.gameDir, 'directory-a');
    assert.equal(invokedArgs.name, '同名整合包');
    assert.equal(invokedArgs.mcVersion, '1.21');
    assert.equal(invokedArgs.loader, 'fabric');
    assert.deepEqual(applied, []);
  });
}

test('Mod 预热完成且页面未切换时正常显示缓存', async () => {
  const { context, applied } = modCacheContext();
  context.waitForTauri = async () => ({ core: { invoke: async command => command === 'get_mod_update_cache' ? { stale: true } : undefined } });
  await context.loadModUpdateCache({ warm: true });
  assert.equal(applied.length, 1);
  assert.equal(applied[0].refreshing, true);
  assert.equal(context.modUpdateLoadingKey, '');
});

for (const stage of ['get', 'warm']) {
  test(`Mod 完成事件在${stage === 'get' ? '读取' : '预热'}期间到达时合并重读，结束刷新状态且不重复预热`, async () => {
    const { context, applied } = modCacheContext();
    const blocked = deferred();
    const started = deferred();
    let listener;
    let reads = 0;
    let warms = 0;
    const identity = { name: '同名整合包', mcVersion: '1.21', loader: 'fabric', instanceIdentity: 'instance-identity' };
    const fresh = { ...identity, stale: false, refreshing: false, updates: [] };
    Object.assign(context, { modUpdateCacheEventBound: false, modUpdateCacheEventBinding: null });
    loadFunctions(context, 'js/pages/instance-detail.js', ['bindModUpdateCacheEvents']);
    context.waitForTauri = async () => ({
      event: { listen: async (_, callback) => { listener = callback; } },
      core: { invoke: async command => {
        if (command === 'get_mod_update_cache') {
          reads++;
          if (reads > 1) return fresh;
          assert.equal(typeof listener, 'function', '读取缓存前应已安装完成事件监听');
          if (stage === 'get') {
            started.resolve();
            await blocked.promise;
          }
          return { ...identity, stale: true, refreshing: false };
        }
        assert.equal(command, 'warm_mod_update_cache');
        warms++;
        started.resolve();
        await blocked.promise;
      } },
    });
    const pending = context.loadModUpdateCache({ warm: true });
    await started.promise;
    await context.loadModUpdateCache({ warm: true });
    listener({ payload: identity });
    listener({ payload: identity });
    blocked.resolve();
    await pending;
    assert.equal(reads, 2);
    assert.equal(warms, stage === 'warm' ? 1 : 0);
    assert.deepEqual(applied, [fresh]);
    assert.equal(context.modUpdateLoadingKey, '');
    assert.equal(context.modUpdatePendingRefreshKey, '');
  });
}

for (const change of ['directory', 'instance', 'mc', 'loader', 'sequence']) {
  test(`Mod 完成事件已排队后切换 ${change}，旧请求不重读或覆盖新页面`, async () => {
    const { context, applied } = modCacheContext();
    const blocked = deferred();
    const started = deferred();
    let reads = 0;
    context.waitForTauri = async () => ({ core: { invoke: async command => {
      assert.equal(command, 'get_mod_update_cache');
      reads++;
      started.resolve();
      return blocked.promise;
    } } });
    const pending = context.loadModUpdateCache();
    await started.promise;
    await context.loadModUpdateCache({ fromEvent: true });
    if (change === 'directory') context.localStorage.setItem('gameDir', 'directory-b');
    if (change === 'instance') context.currentDetailInstance = '另一整合包';
    if (change === 'mc') context.currentDetailInfo.mc_version = '1.20.1';
    if (change === 'loader') context.currentDetailInfo.loader_type = 'forge';
    if (change === 'sequence') context.modUpdateSeq++;
    blocked.resolve({ stale: true });
    await pending;
    assert.equal(reads, 1);
    assert.deepEqual(applied, []);
    assert.equal(context.modUpdateLoadingKey, '');
    assert.equal(context.modUpdatePendingRefreshKey, '');
  });
}

test('Mod 首次监听尚未就绪时不读取缓存，等待期间仍保留原请求参数', async () => {
  const { context, applied } = modCacheContext();
  const registered = deferred();
  const started = deferred();
  let invokedArgs;
  Object.assign(context, { modUpdateCacheEventBound: false, modUpdateCacheEventBinding: null });
  loadFunctions(context, 'js/pages/instance-detail.js', ['bindModUpdateCacheEvents']);
  context.waitForTauri = async () => ({
    event: { listen: async () => { started.resolve(); await registered.promise; } },
    core: { invoke: async (_, args) => { invokedArgs = args; return {}; } },
  });
  const pending = context.loadModUpdateCache();
  await started.promise;
  assert.equal(invokedArgs, undefined);
  context.localStorage.setItem('gameDir', 'directory-b');
  context.currentDetailInstance = '另一整合包';
  registered.resolve();
  await pending;
  assert.equal(invokedArgs.gameDir, 'directory-a');
  assert.equal(invokedArgs.name, '同名整合包');
  assert.deepEqual(applied, []);
});

test('没有待更新或缓存未就绪时仍可进入回档清理，实际更新与忙碌状态仍受保护', async () => {
  const context = createContext();
  const bulkButton = {};
  const startButton = { classList: { toggle() {} } };
  const modal = {
    dataset: { running: 'false', activeTab: 'updates' },
    querySelector: selector => selector === '#modBulkUpdateStart' ? startButton : null,
    querySelectorAll: () => [],
  };
  Object.assign(context, {
    document: { getElementById: id => id === 'modBulkUpdateBtn' ? bulkButton : null },
    currentDetailInstance: '整合包', currentModUpdateList: [], currentModRollbackRecords: [{}], currentOldModBackups: [{}],
    modUpdateReady: false, modBulkUpdateModal: modal, currentModBulkTab: 'updates',
    selectedModUpdateFileNames: () => ['缓存中的旧条目.jar'],
    waitForTauri: () => assert.fail('更新不就绪或忙碌时不得执行后台操作'),
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['renderModUpdateList', 'syncModBulkTabState', 'setModBulkOperationRunning',
    'runSelectedModUpdates', 'isModBulkInstanceCurrent']);
  context.renderModUpdateList([]);
  assert.equal(bulkButton.disabled, false);
  context.syncModBulkTabState(modal);
  assert.equal(startButton.disabled, true);
  await context.runSelectedModUpdates(modal);
  context.modUpdateReady = true;
  context.currentModUpdateList = [{}];
  context.setModBulkOperationRunning(modal, true);
  assert.equal(bulkButton.disabled, false);
  await context.runSelectedModUpdates(modal);
  context.setModBulkOperationRunning(modal, false);
  assert.equal(bulkButton.disabled, false);
  context.currentDetailInstance = null;
  context.renderModUpdateList([]);
  assert.equal(bulkButton.disabled, true);
});

function modCacheViewContext() {
  const { context } = modCacheContext();
  const classList = () => {
    const values = new Set();
    return {
      contains: value => values.has(value),
      add: value => values.add(value),
      remove: value => values.delete(value),
      toggle: (value, enabled) => enabled ? values.add(value) : values.delete(value),
    };
  };
  const nodes = new Map();
  for (const id of ['modUpdateStatus', 'modUpdateList', 'modUpdateCount', 'modUpdateRetryBtn', 'modBulkUpdateBtn', 'modBulkUpdateStatus',
    'modBulkUpdateStart', 'modBulkUpdateSelectAll', 'modBulkUpdateSummary', 'modBulkUpdateTabCount',
    'modBulkRollbackTabCount', 'modBulkOldTabCount', 'modBulkRollback', 'modBulkDeleteOld', 'modBulkRollbackList', 'modBulkOldList']) {
    nodes.set(id, { classList: classList(), dataset: {}, textContent: '', innerHTML: '' });
  }
  let checks = [];
  nodes.set('modBulkUpdateList', {
    set innerHTML(html) {
      checks = Array.from(html.matchAll(/<input class="mod-bulk-update-check"[^>]*value="([^"]*)"([^>]*)>/g), match => ({
        value: match[1], checked: /\bchecked\b/.test(match[2]),
      }));
    },
  });
  const modal = {
    dataset: { running: 'false', instanceName: '同名整合包', gameDir: 'directory-a', activeTab: 'updates',
      detailContext: '1', session: '1', instanceIdentity: 'instance-identity' },
    classList: classList(),
    querySelector: selector => nodes.get(selector.replace(/^#/, '')) || null,
    querySelectorAll: selector => selector === '.mod-bulk-update-check' ? checks
      : selector === '.mod-bulk-update-check:checked' ? checks.filter(input => input.checked) : [],
  };
  Object.assign(context, {
    document: { getElementById: id => nodes.get(id) || null, querySelectorAll: () => [] },
    modBulkUpdateModal: modal, currentModBulkTab: 'updates', instanceDetailContextSeq: 1,
    currentDetailInfo: { ...context.currentDetailInfo, instanceIdentity: 'instance-identity' },
    currentModUpdateList: [], currentModSourceLinks: [], currentModRollbackRecords: [], currentOldModBackups: [],
    modUpdateReady: false, modUpdateCheckedKey: '',
    applyModSourceLinks() {}, escapeHtml: String, renderModIcon: () => '',
    getInstalledModIcon() {}, getInstalledModIconUrls() {},
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['applyModUpdateCacheView', 'formatModUpdateTime',
    'renderModUpdateList', 'renderModBulkUpdateChoices', 'isModBulkInstanceCurrent', 'selectedModUpdateFileNames',
    'updateModBulkSelectionSummary', 'syncModBulkSelectAll', 'syncModBulkTabState', 'switchModTab',
    'captureModBulkContext', 'isCurrentDetailContext']);
  const view = overrides => ({ name: '同名整合包', mcVersion: '1.21', loader: 'fabric', stale: false, refreshing: false,
    planGeneration: 'plan-test', updates: [], ...overrides });
  return { context, modal, nodes, checks: () => checks, view };
}

test('维护弹窗打开后检测完成会刷新列表和按钮，并保留已有条目的取消勾选', () => {
  const { context, nodes, checks, view } = modCacheViewContext();
  context.applyModUpdateCacheView(view({ stale: true, refreshing: true,
    updates: [{ fileName: 'a.jar' }, { fileName: 'b.jar' }] }));
  assert.equal(nodes.get('modBulkUpdateStart').disabled, true);
  checks()[0].checked = false;
  context.applyModUpdateCacheView(view({ updates: [{ fileName: 'a.jar' }, { fileName: 'c.jar' }] }));
  assert.deepEqual(checks().map(input => [input.value, input.checked]), [['a.jar', false], ['c.jar', true]]);
  assert.equal(nodes.get('modBulkUpdateStart').disabled, false);
  assert.equal(nodes.get('modBulkUpdateSelectAll').checked, false);
  assert.equal(nodes.get('modBulkUpdateTabCount').textContent, '2');
  assert.equal(nodes.get('modBulkUpdateSummary').textContent, '已选择 1 / 2 个');
  assert.equal(nodes.get('modBulkUpdateStatus').textContent, '');
});

for (const state of ['running', 'hidden', 'directory', 'instance']) {
  test(`检测完成不会重绘 ${state} 的维护弹窗`, () => {
    const { context, modal, nodes, checks, view } = modCacheViewContext();
    context.applyModUpdateCacheView(view({ updates: [{ fileName: 'a.jar' }] }));
    checks()[0].checked = false;
    nodes.get('modBulkUpdateStatus').textContent = '保留操作状态';
    if (state === 'running') modal.dataset.running = 'true';
    if (state === 'hidden') modal.classList.add('hidden');
    if (state === 'directory') modal.dataset.gameDir = 'directory-b';
    if (state === 'instance') modal.dataset.instanceName = '另一个实例';
    context.applyModUpdateCacheView(view({ updates: [{ fileName: 'b.jar' }] }));
    assert.deepEqual(checks().map(input => [input.value, input.checked]), [['a.jar', false]]);
    assert.equal(nodes.get('modBulkUpdateStatus').textContent, '保留操作状态');
  });
}

test('部分 Mod 来源失败可以重试，并保留已找到的更新条目', async () => {
  const { context, nodes, view } = modCacheViewContext();
  const partial = view({ updates: [{ fileName: '已找到.jar' }], refreshWarning: 'CurseForge 暂时不可用' });
  context.applyModUpdateCacheView(partial);
  assert.equal(nodes.get('modUpdateRetryBtn').hidden, false);
  assert.equal(context.modUpdateReady, true);
  const calls = [];
  context.bindModUpdateCacheEvents = async () => {};
  context.waitForTauri = async () => ({ core: { invoke: async (command, args) => {
    calls.push({ command, args });
    if (command === 'get_mod_update_cache') return partial;
    assert.equal(command, 'warm_mod_update_cache');
  } } });
  loadFunctions(context, 'js/pages/instance-detail.js', ['loadModUpdateCache', 'warmModUpdateCache']);
  await context.loadModUpdateCache({ retry: true });
  assert.equal(calls.at(-1).args.forceUpdate, true);
  assert.equal(context.currentModUpdateList[0].fileName, '已找到.jar');
  assert.equal(context.modUpdateReady, false);
  assert.equal(nodes.get('modUpdateRetryBtn').hidden, false);
  assert.equal(nodes.get('modUpdateRetryBtn').dataset.action, 'recheck');
});

test('过期缓存没有后台任务时如实显示待检测，再点可更新会发起重试', async () => {
  const { context, nodes, view } = modCacheViewContext();
  context.applyModUpdateCacheView(view({ stale: true }));
  assert.match(nodes.get('modUpdateStatus').textContent, /缓存已过期.*重新检测/);
  assert.equal(nodes.get('modUpdateRetryBtn').hidden, false);
  assert.doesNotMatch(nodes.get('modUpdateStatus').textContent, /正在|检测中/);
  assert.equal(context.modUpdateCheckedKey, '');
  let retryOptions;
  context.loadModUpdateCache = options => { retryOptions = options; };
  context.switchModTab('updates');
  assert.equal(retryOptions.warm, true);
});

test('漏收 Mod 检测终态可在当前页重读结果，不重复启动后台检测', async () => {
  const { context, nodes, view } = modCacheViewContext();
  const button = nodes.get('modUpdateRetryBtn');
  button.addEventListener = (_, callback) => { button.click = callback; };
  context.applyModUpdateCacheView(view({ stale: true, refreshing: true }));
  assert.equal(button.textContent, '刷新结果');
  assert.equal(button.hidden, false);

  const calls = [];
  context.bindModUpdateCacheEvents = async () => {};
  context.waitForTauri = async () => ({ core: { invoke: async command => {
    calls.push(command);
    return view({ updates: [{ fileName: '已完成.jar' }] });
  } } });
  loadFunctions(context, 'js/pages/instance-detail.js', ['loadModUpdateCache', 'warmModUpdateCache']);
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/instance-detail.js'), 'utf8');
  const start = source.indexOf("  document.getElementById('modUpdateRetryBtn')?.addEventListener");
  const end = source.indexOf("  document.getElementById('modBulkUpdateBtn')?.addEventListener", start);
  assert.ok(start >= 0 && end > start);
  vm.runInContext(source.slice(start, end), context);
  await button.click({ currentTarget: button });
  assert.deepEqual(calls, ['get_mod_update_cache']);
  assert.equal(context.currentModUpdateList[0].fileName, '已完成.jar');
  assert.equal(button.hidden, true);
});

test('Mod 更新漏收终态时，重进可更新会读取已经完成的结果', async () => {
  const { context, nodes, view } = modCacheViewContext();
  const reads = [];
  Object.assign(context, { modUpdateCacheEventBound: false, modUpdateCacheEventBinding: null,
    console: { warn() {} } });
  loadFunctions(context, 'js/pages/instance-detail.js', ['loadModUpdateCache', 'bindModUpdateCacheEvents']);
  context.waitForTauri = async () => ({
    event: { listen: async () => { throw new Error('模拟订阅失败'); } },
    core: { invoke: async command => {
      assert.equal(command, 'get_mod_update_cache', '重读已检测结果不需启动新任务');
      reads.push(command);
      return view({ updates: [{ fileName: '已完成.jar' }] });
    } },
  });
  context.applyModUpdateCacheView(view({ stale: true, refreshing: true }));
  context.switchModTab('updates');
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(reads.length, 1);
  assert.equal(context.currentModUpdateList[0].fileName, '已完成.jar');
  assert.match(nodes.get('modUpdateStatus').textContent, /发现 1 个/);
});

for (const stage of ['get', 'warm']) {
  test(`Mod 失败事件在${stage === 'get' ? '读取' : '预热'}期间到达后保留错误，结束检测且不自动重试`, async () => {
    const { context, nodes, view } = modCacheViewContext();
    const blocked = deferred();
    const started = deferred();
    let listener;
    let reads = 0;
    let warms = 0;
    const forceUpdates = [];
    Object.assign(context, { modUpdateCacheEventBound: false, modUpdateCacheEventBinding: null });
    loadFunctions(context, 'js/pages/instance-detail.js', ['bindModUpdateCacheEvents']);
    context.waitForTauri = async () => ({
      event: { listen: async (_, callback) => { listener = callback; } },
      core: { invoke: async (command, args) => {
        assert.equal(args.gameDir, 'directory-a');
        if (command === 'get_mod_update_cache') {
          reads++;
          if (reads > 1) return view({ updates: [{ fileName: '缓存.jar' }] });
          if (stage === 'get') { started.resolve(); await blocked.promise; }
          return view({ stale: true });
        }
        assert.equal(command, 'warm_mod_update_cache');
        warms++;
        forceUpdates.push(args.forceUpdate);
        started.resolve();
        await blocked.promise;
      } },
    });
    const pending = context.loadModUpdateCache({ warm: true });
    await started.promise;
    listener({ payload: { gameDir: 'directory-a', name: '同名整合包', instanceIdentity: 'instance-identity', mcVersion: '1.21', loader: 'fabric',
      status: 'failed', message: '远程服务暂不可用', view: view({ updates: [{ fileName: '不得直接使用事件.jar' }] }) } });
    blocked.resolve();
    await pending;
    assert.equal(reads, 2);
    assert.equal(warms, stage === 'warm' ? 1 : 0);
    assert.equal(context.modUpdateReady, false);
    assert.equal(context.modUpdateCheckedKey, '');
    assert.match(nodes.get('modUpdateStatus').textContent, /检测失败：远程服务暂不可用.*重试/);
    assert.doesNotMatch(nodes.get('modUpdateStatus').textContent, /正在|检测中/);
    assert.match(nodes.get('modBulkUpdateStatus').textContent, /远程服务暂不可用/);
    assert.equal(nodes.get('modBulkUpdateStart').disabled, true);
    assert.equal(context.currentModUpdateList[0].fileName, '缓存.jar');
    assert.equal(context.modUpdatePendingRefreshKey, '');
    let retry;
    const load = context.loadModUpdateCache;
    context.loadModUpdateCache = options => { retry = load(options); return retry; };
    context.switchModTab('updates');
    await retry;
    assert.equal(warms, stage === 'warm' ? 2 : 1);
    assert.equal(forceUpdates.at(-1), true);
    assert.equal(context.modUpdateFailure, null);
    assert.match(nodes.get('modUpdateStatus').textContent, /后台刷新中/);
  });
}

test('另一游戏目录的同名实例失败事件不会污染当前状态或触发重读', async () => {
  const { context } = modCacheContext();
  let listener;
  let reads = 0;
  Object.assign(context, { modUpdateCacheEventBound: false, modUpdateCacheEventBinding: null });
  loadFunctions(context, 'js/pages/instance-detail.js', ['bindModUpdateCacheEvents']);
  context.waitForTauri = async () => ({ event: { listen: async (_, callback) => { listener = callback; } } });
  context.loadModUpdateCache = () => { reads++; return Promise.resolve(); };
  await context.bindModUpdateCacheEvents();
  listener({ payload: { gameDir: 'directory-b', name: '同名整合包', instanceIdentity: 'instance-identity', mcVersion: '1.21', loader: 'fabric', status: 'failed', message: '其他目录失败' } });
  assert.equal(reads, 0);
  assert.equal(context.modUpdateFailure, null);
});

function modListScanContext(paint = Promise.resolve(), listenError = null) {
  const context = createContext();
  const scans = [];
  const starts = [];
  const fallback = deferred();
  const fallbackStarted = deferred();
  const warnings = [];
  let listener;
  const tauri = {
    event: { listen: async (_, callback) => {
      if (listenError) throw listenError;
      listener = callback;
    } },
    core: { invoke: (command, args) => {
      if (command === 'list_mods') { fallbackStarted.resolve(args); return fallback.promise; }
      assert.equal(command, 'stream_mods');
      const scan = { args, ...deferred() };
      const index = scans.push(scan) - 1;
      (starts[index] ||= deferred()).resolve(scan);
      return scan.promise;
    } },
  };
  Object.assign(context, {
    currentDetailInstance: '整合包', currentDetailInfo: { instanceIdentity: 'instance-a' }, instanceDetailContextSeq: 1,
    currentModList: [], modListLoadSeq: 0, modListRenderSeq: 0, modListStreamRequestId: '', modListStreamGameDir: '',
    modListStreamContextSeq: 0, modListStreamEventBound: false, modListStreamEventBinding: null,
    modListScanRequests: new Map(), document: { getElementById: () => null }, console: { warn() {} },
    afterNextPaint: () => paint, waitForTauri: async () => tauri,
    updateLocalModCounts() {}, renderModList() {}, applyModIconPatches() {},
    showToast: message => warnings.push(message),
  });
  context.localStorage.setItem('gameDir', 'directory-a');
  loadFunctions(context, 'js/pages/instance-detail.js', ['isCurrentDetailContext', 'loadModList',
    'loadModListFallback', 'bindModListStreamEvents']);
  return {
    context, scans, fallback, fallbackStarted, warnings,
    started: index => (starts[index] ||= deferred()).promise,
    emit: (index, fileName) => listener({ payload: { request_id: scans[index].args.requestId,
      name: scans[index].args.name, status: 'batch', mods: [{ file_name: fileName }] } }),
  };
}

test('Mod 列表改用普通读取时同时显示文件与告警，并使用原来的实例身份', async () => {
  const { context, scans, fallback, fallbackStarted, warnings } = modListScanContext(
    Promise.resolve(), new Error('模拟事件监听失败'),
  );
  const loading = context.loadModList();
  const args = await fallbackStarted.promise;
  assert.equal(args.expectedInstanceIdentity, 'instance-a');
  fallback.resolve({ mods: [{ file_name: '正常.jar', fileIdentity: 'file-a' }], warning: '部分 Mod 无法读取' });
  await loading;
  assert.equal(scans.length, 0);
  assert.equal(context.currentModList[0].file_name, '正常.jar');
  assert.equal(context.currentModList[0].fileIdentity, 'file-a');
  assert.deepEqual(warnings, ['部分 Mod 无法读取']);
  assert.equal(context.modListComplete, true);
});

test('图标查询未结束时合并变更刷新，调用方等待新扫描且旧事件不污染新列表', { timeout: 1000 }, async () => {
  const { context, scans, started, emit } = modListScanContext();
  const initial = context.loadModList();
  await started(0);
  emit(0, '旧版本.jar');
  const duplicate = context.loadModList();
  const refreshed = context.loadModList('整合包', { force: true });
  const merged = context.loadModList('整合包', { force: true });
  let finished = false;
  refreshed.then(() => { finished = true; });
  assert.equal(scans.length, 1);
  scans[0].resolve();
  await started(1);
  assert.equal(finished, false);
  emit(0, '过期事件.jar');
  emit(1, '下载后的新版本.jar');
  scans[1].resolve();
  await Promise.all([initial, duplicate, refreshed, merged]);
  assert.equal(scans.length, 2);
  assert.deepEqual(Array.from(context.currentModList, item => item.file_name), ['下载后的新版本.jar']);
  assert.equal(context.modListScanRequests.size, 0);
});

test('普通并发读取复用在途扫描且不额外扫描', { timeout: 1000 }, async () => {
  const { context, scans, started } = modListScanContext();
  const initial = context.loadModList();
  await started(0);
  const duplicate = context.loadModList();
  scans[0].resolve();
  await Promise.all([initial, duplicate]);
  assert.equal(scans.length, 1);
});

test('扫描刚结束时到达的变更不会排进已经退出的队列', { timeout: 1000 }, async () => {
  const { context, scans, started } = modListScanContext();
  const initial = context.loadModList();
  await started(0);
  scans[0].resolve();
  // 推进 invoke 与扫描循环的微任务，停在调用方收到完成通知之前。
  await Promise.resolve();
  await Promise.resolve();
  const refresh = context.loadModList('整合包', { force: true });
  await started(1);
  scans[1].resolve();
  await Promise.all([initial, refresh]);
  assert.equal(scans.length, 2);
});

test('扫描尚未发出时的多个变更由同一次扫描覆盖', { timeout: 1000 }, async () => {
  const paint = deferred();
  const { context, scans, started } = modListScanContext(paint.promise);
  const initial = context.loadModList();
  const refresh = context.loadModList('整合包', { force: true });
  const duplicate = context.loadModList();
  paint.resolve();
  await started(0);
  scans[0].resolve();
  await Promise.all([initial, refresh, duplicate]);
  assert.equal(scans.length, 1);
});

test('补扫开始后再次发生文件变更，仍会补上下一次扫描', { timeout: 1000 }, async () => {
  const { context, scans, started } = modListScanContext();
  const initial = context.loadModList();
  await started(0);
  const firstRefresh = context.loadModList('整合包', { force: true });
  scans[0].resolve();
  await started(1);
  const secondRefresh = context.loadModList('整合包', { force: true });
  scans[1].resolve();
  await started(2);
  scans[2].resolve();
  await Promise.all([initial, firstRefresh, secondRefresh]);
  assert.equal(scans.length, 3);
});

for (const change of ['directory', 'instance', 'page']) {
  test(`切换 ${change} 后作废待刷新和旧流事件`, { timeout: 1000 }, async () => {
    const { context, scans, started, emit } = modListScanContext();
    const initial = context.loadModList();
    await started(0);
    const refreshed = context.loadModList('整合包', { force: true });
    if (change === 'directory') context.localStorage.setItem('gameDir', 'directory-b');
    else if (change === 'instance') context.currentDetailInstance = '其他整合包';
    else context.instanceDetailContextSeq++;
    context.currentModList = [{ file_name: '当前页面.jar' }];
    emit(0, '旧页面.jar');
    scans[0].resolve();
    await Promise.all([initial, refreshed]);
    assert.equal(scans.length, 1);
    assert.deepEqual(Array.from(context.currentModList, item => item.file_name), ['当前页面.jar']);
    assert.equal(context.modListScanRequests.size, 0);
  });
}

test('重新进入同实例时多个等待者只发起一次新扫描', { timeout: 1000 }, async () => {
  const { context, scans, started, emit } = modListScanContext();
  const previous = context.loadModList();
  await started(0);
  context.instanceDetailContextSeq++;
  const current = context.loadModList();
  const duplicate = context.loadModList();
  scans[0].resolve();
  await started(1);
  emit(1, '重进页面.jar');
  scans[1].resolve();
  await Promise.all([previous, current, duplicate]);
  assert.equal(scans.length, 2);
  assert.deepEqual(Array.from(context.currentModList, item => item.file_name), ['重进页面.jar']);
});

test('回退扫描晚到时不得覆盖重新进入的同实例页面', { timeout: 1000 }, async () => {
  const { context, scans, started, fallback, fallbackStarted } = modListScanContext();
  const previous = context.loadModList();
  await started(0);
  scans[0].reject(new Error('模拟流式扫描失败'));
  await fallbackStarted.promise;
  context.instanceDetailContextSeq++;
  context.currentModList = [{ file_name: '新页面.jar' }];
  fallback.resolve({ mods: [{ file_name: '过期快照.jar' }] });
  await previous;
  assert.deepEqual(Array.from(context.currentModList, item => item.file_name), ['新页面.jar']);
});

function modRollbackContext(result = { succeeded: [{ id: 'a' }], failed: [] }) {
  const fixture = modCacheViewContext();
  const { context, modal, view } = fixture;
  const calls = [];
  const alerts = [];
  context.applyModUpdateCacheView(view({ updates: [{ fileName: '回档前.jar' }] }));
  Object.assign(context, {
    instanceDetailContextSeq: 1, modRollbackListSeq: 0, oldModBackupListSeq: 0,
    currentModRollbackRecords: [{ id: 'a' }, { id: 'b' }],
    resolveModOperationJavaPath: async () => 'selected-java21',
    loadModList: async (name, options) => { calls.push({ command: 'list_mods', args: { name, ...options } }); },
    showAlert: async (message, options) => { alerts.push({ message, ...options }); },
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['rollbackModUpdates', 'resetModUpdateState',
    'isCurrentDetailContext', 'setModBulkOperationRunning', 'refreshOldModBackups', 'renderOldModBackups',
    'refreshModRollbackRecords', 'renderModRollbackRecords']);
  const invoke = async (command, args) => {
    calls.push({ command, args });
    if (command === 'rollback_mod_updates') return result;
    if (command === 'get_mod_update_cache') return view({ updates: [{ fileName: '回档后.jar' }] });
    if (command === 'warm_mod_update_cache') return;
    if (command === 'list_old_mod_backups') return [];
    if (command === 'list_mod_update_rollbacks') return result.failed.map(item => ({ id: item.id }));
    assert.fail(`未预期的命令 ${command}`);
  };
  context.waitForTauri = async () => ({ core: { invoke } });
  return { ...fixture, calls, alerts, invoke };
}

for (const partialFailure of [false, true]) {
  test(`Mod ${partialFailure ? '部分' : '全部'}回档成功后刷新可更新列表和维护窗口，并保留结果提示`, async () => {
    const failed = partialFailure ? [{ id: 'b', displayName: '乙', error: '文件被占用' }] : [];
    const { context, modal, nodes, checks, calls, alerts } = modRollbackContext({ succeeded: [{ id: 'a' }], failed });
    const previousSeq = context.modUpdateSeq;
    await context.rollbackModUpdates(modal);
    assert.equal(calls.find(call => call.command === 'rollback_mod_updates').args.javaPath, 'selected-java21');
    assert.equal(context.modUpdateSeq, previousSeq + 1);
    assert.equal(calls.filter(call => call.command === 'get_mod_update_cache').length, 1);
    assert.equal(calls.find(call => call.command === 'list_mods').args.force, true);
    assert.equal(context.currentModUpdateList[0].fileName, '回档后.jar');
    assert.deepEqual(checks().map(input => input.value), ['回档后.jar']);
    assert.equal(nodes.get('modBulkUpdateStart').disabled, false);
    assert.equal(modal.dataset.running, 'false');
    assert.equal(nodes.get('modBulkUpdateStatus').textContent, partialFailure ? '已回档 1 个，失败 1 个' : '已回档 1 个 Mod');
    assert.deepEqual(Array.from(context.currentModRollbackRecords, item => item.id), partialFailure ? ['b'] : []);
    assert.deepEqual(alerts.map(alert => alert.title), partialFailure ? ['部分回档失败'] : []);
  });
}

test('退出回档弹窗后仍同步原实例的本地 Mod 文件', { timeout: 1000 }, async () => {
  const { context, modal, calls, invoke } = modRollbackContext();
  const cachePending = deferred();
  const cacheStarted = deferred();
  context.waitForTauri = async () => ({ core: { invoke: async (command, args) => {
    if (command === 'get_mod_update_cache') {
      cacheStarted.resolve();
      await cachePending.promise;
    }
    return invoke(command, args);
  } } });
  const rollback = context.rollbackModUpdates(modal);
  await cacheStarted.promise;
  assert.equal(modal.dataset.committing, 'false');
  modal.classList.add('hidden');
  cachePending.resolve();
  await rollback;
  assert.equal(calls.find(call => call.command === 'list_mods').args.force, true);
  assert.equal(calls.some(call => call.command === 'list_mod_update_rollbacks'), false);
});

test('Mod 回档全部失败时保留现有检测缓存并展示失败原因', async () => {
  const { context, modal, nodes, checks, calls, alerts } = modRollbackContext({ succeeded: [], failed: [{ id: 'a', error: '文件被占用' }] });
  const previousSeq = context.modUpdateSeq;
  const previousKey = context.modUpdateCheckedKey;
  await context.rollbackModUpdates(modal);
  assert.equal(context.modUpdateSeq, previousSeq);
  assert.equal(context.modUpdateCheckedKey, previousKey);
  assert.equal(calls.filter(call => /mod_update_cache$/.test(call.command)).length, 0);
  assert.equal(calls.find(call => call.command === 'list_mods').args.force, false);
  assert.deepEqual(checks().map(input => input.value), ['回档前.jar']);
  assert.match(nodes.get('modBulkUpdateStatus').textContent, /已回档 0 个，失败 1 个/);
  assert.equal(alerts[0].title, '回档失败');
  assert.match(alerts[0].message, /文件被占用/);
});

test('Mod 回档后缓存过期会预热，忙碌期间到达的完成事件在结束后同步维护窗口', async () => {
  const { context, modal, nodes, checks, calls, invoke, view } = modRollbackContext();
  const warmed = deferred();
  const warmStarted = deferred();
  let reads = 0;
  let listener;
  Object.assign(context, { modUpdateCacheEventBound: false, modUpdateCacheEventBinding: null });
  loadFunctions(context, 'js/pages/instance-detail.js', ['bindModUpdateCacheEvents']);
  context.waitForTauri = async () => ({
    event: { listen: async (_, callback) => { listener = callback; } },
    core: { invoke: async (command, args) => {
      if (command === 'get_mod_update_cache' && ++reads === 1) return view({ stale: true });
      if (command === 'warm_mod_update_cache') {
        calls.push({ command, args });
        warmStarted.resolve();
        await warmed.promise;
        return;
      }
      return invoke(command, args);
    } },
  });
  const pending = context.rollbackModUpdates(modal);
  await warmStarted.promise;
  assert.equal(modal.dataset.running, 'true');
  listener({ payload: { gameDir: 'directory-a', name: '同名整合包', instanceIdentity: 'instance-identity', mcVersion: '1.21', loader: 'fabric' } });
  warmed.resolve();
  await pending;
  assert.equal(reads, 2);
  assert.equal(calls.filter(call => call.command === 'warm_mod_update_cache').length, 1);
  assert.equal(context.modUpdateLoadingKey, '');
  assert.equal(context.modUpdatePendingRefreshKey, '');
  assert.deepEqual(checks().map(input => input.value), ['回档后.jar']);
  assert.equal(nodes.get('modBulkUpdateStart').disabled, false);
  assert.equal(nodes.get('modBulkUpdateStatus').textContent, '已回档 1 个 Mod');
});

test('回档前已经发出的缓存读取晚到时，不覆盖回档后的列表或加载标记', async () => {
  const { context, modal, checks, invoke, view } = modRollbackContext();
  const oldRead = deferred();
  const started = deferred();
  let reads = 0;
  context.waitForTauri = async () => ({ core: { invoke: async (command, args) => {
    if (command === 'get_mod_update_cache' && ++reads === 1) {
      started.resolve();
      return oldRead.promise;
    }
    return invoke(command, args);
  } } });
  const previous = context.loadModUpdateCache();
  await started.promise;
  await context.loadModUpdateCache({ fromEvent: true });
  await context.rollbackModUpdates(modal);
  oldRead.resolve(view({ updates: [{ fileName: '过期结果.jar' }] }));
  await previous;
  assert.equal(reads, 2);
  assert.equal(context.currentModUpdateList[0].fileName, '回档后.jar');
  assert.deepEqual(checks().map(input => input.value), ['回档后.jar']);
  assert.equal(context.modUpdateLoadingKey, '');
  assert.equal(context.modUpdatePendingRefreshKey, '');
});

for (const change of ['directory', 'instance', 'sequence']) {
  for (const stage of ['rollback_mod_updates', 'get_mod_update_cache']) {
    test(`Mod 回档在 ${stage} 等待期间切换 ${change}，旧操作不会刷新当前列表`, async () => {
      const { context, modal, nodes, checks, calls, invoke, view } = modRollbackContext();
      const blocked = deferred();
      const started = deferred();
      context.waitForTauri = async () => ({ core: { invoke: async (command, args) => {
        if (command === stage) {
          started.resolve();
          await blocked.promise;
        }
        return invoke(command, args);
      } } });
      const pending = context.rollbackModUpdates(modal);
      await started.promise;
      if (change === 'directory') context.localStorage.setItem('gameDir', 'directory-b');
      if (change === 'instance') context.currentDetailInstance = '另一实例';
      context.instanceDetailContextSeq++;
      context.resetModUpdateState('新页面');
      context.applyModUpdateCacheView(view({ name: context.currentDetailInstance, updates: [{ fileName: '新页面.jar' }] }));
      nodes.get('modBulkUpdateStatus').textContent = '保留新页面状态';
      const previousSeq = context.modUpdateSeq;
      blocked.resolve();
      await pending;
      assert.equal(context.modUpdateSeq, previousSeq);
      assert.equal(context.currentModUpdateList[0].fileName, '新页面.jar');
      assert.deepEqual(checks().map(input => input.value), ['回档前.jar']);
      assert.equal(nodes.get('modBulkUpdateStatus').textContent, '保留新页面状态');
      assert.equal(calls.some(call => call.command === 'list_mods'), false);
      assert.equal(calls.filter(call => call.command === 'get_mod_update_cache').length, stage === 'get_mod_update_cache' ? 1 : 0);
    });
  }
}

test('已切换目录的维护窗口不会启动旧目录回档', async () => {
  const { context, modal, calls } = modRollbackContext();
  context.localStorage.setItem('gameDir', 'directory-b');
  await context.rollbackModUpdates(modal);
  assert.deepEqual(calls, []);
});

test('删除旧版 Mod 使用弹窗加载的实例和备份文件身份', async () => {
  const { context, modal, calls, invoke } = modRollbackContext();
  context.currentOldModBackups = [{ fileName: '备份.jar', fileIdentity: 'listed-backup' }];
  context.showConfirm = async (message, options) => {
    assert.match(message, /1 个旧版 Mod 备份.*无法使用这些备份回档/);
    assert.equal(options.kind, 'danger');
    assert.equal(calls.length, 0);
    return true;
  };
  context.waitForTauri = async () => ({ core: { invoke: async (command, args) => {
    if (command !== 'delete_old_mod_backups') return invoke(command, args);
    calls.push({ command, args });
    return [];
  } } });
  loadFunctions(context, 'js/pages/instance-detail.js', ['deleteOldModBackups']);

  await context.deleteOldModBackups(modal);
  assert.equal(calls[0].args.expectedInstanceIdentity, 'instance-identity');
  assert.deepEqual(Array.from(calls[0].args.expectedFiles, ({ fileName, fileIdentity }) => [fileName, fileIdentity]),
    [['备份.jar', 'listed-backup']]);
});

test('取消或刷新列表后，旧版 Mod 删除确认不会提交原备份', async () => {
  const { context, modal, calls } = modRollbackContext();
  context.currentOldModBackups = [{ fileName: '备份.jar', fileIdentity: 'listed-backup' }];
  loadFunctions(context, 'js/pages/instance-detail.js', ['deleteOldModBackups']);
  context.showConfirm = async () => false;
  await context.deleteOldModBackups(modal);
  assert.equal(modal.dataset.running, 'false');

  const confirmation = deferred();
  context.showConfirm = () => confirmation.promise;
  const pending = context.deleteOldModBackups(modal);
  await context.refreshOldModBackups(modal);
  confirmation.resolve(true);
  await pending;
  assert.deepEqual(calls.map(call => call.command), ['list_old_mod_backups']);
  assert.equal(modal.dataset.running, 'false');
});

test('部分旧备份删除后重读备份和回档记录，重试使用新文件列表', async () => {
  const { context, modal } = modRollbackContext();
  context.currentOldModBackups = [{ fileName: 'a.jar', fileIdentity: 'a' }, { fileName: 'b.jar', fileIdentity: 'b' }];
  context.showConfirm = async () => true;
  const removals = [];
  const reads = [];
  context.refreshOldModBackups = async () => {
    reads.push('backups');
    context.currentOldModBackups = [{ fileName: 'b.jar', fileIdentity: 'current-b' }];
  };
  context.refreshModRollbackRecords = async () => { reads.push('rollbacks'); };
  context.waitForTauri = async () => ({ core: { invoke: async (_, args) => {
    removals.push(Array.from(args.expectedFiles, file => file.fileIdentity));
    if (removals.length === 1) throw new Error('已删除 1/2 个旧版 Mod');
    return [];
  } } });
  loadFunctions(context, 'js/pages/instance-detail.js', ['deleteOldModBackups']);
  await context.deleteOldModBackups(modal);
  assert.deepEqual(reads, ['backups', 'rollbacks']);
  await context.deleteOldModBackups(modal);
  assert.deepEqual(removals, [['a', 'b'], ['current-b']]);
});

for (const config of [
  { key: 'currentModRollbackRecords', tab: 'rollback', counter: 'modBulkRollbackTabCount', button: 'modBulkRollback',
    list: 'modBulkRollbackList', refresh: 'refreshModRollbackRecords', operate: 'rollbackModUpdates',
    command: 'list_mod_update_rollbacks', item: { id: 'new', newFileName: '新.jar' } },
  { key: 'currentOldModBackups', tab: 'old', counter: 'modBulkOldTabCount', button: 'modBulkDeleteOld',
    list: 'modBulkOldList', refresh: 'refreshOldModBackups', operate: 'deleteOldModBackups',
    command: 'list_old_mod_backups', item: { fileName: '新.jar', size: 1, fileIdentity: 'backup-identity' } },
]) {
  test(`Mod ${config.tab} 重新读取时禁用操作，忽略旧会话的返回`, async () => {
    const { context, modal, nodes } = modRollbackContext();
    loadFunctions(context, 'js/pages/instance-detail.js', ['deleteOldModBackups', 'switchModBulkTab']);
    context.formatFileSize = String;
    const firstReply = deferred();
    const firstStarted = deferred();
    const nextReply = deferred();
    const sent = [];
    context[config.key] = [{ id: 'old', fileName: '旧.jar' }];
    context.waitForTauri = async () => ({ core: { invoke: (command, args) => {
      sent.push([command, args.gameDir, args.name, args.expectedInstanceIdentity]);
      assert.equal(command, config.command);
      if (sent.length === 1) { firstStarted.resolve(); return firstReply.promise; }
      return nextReply.promise;
    } } });
    const firstRead = context[config.refresh](modal);
    await firstStarted.promise;
    context.switchModBulkTab(modal, config.tab);
    assert.equal(context[config.key].length, 0);
    assert.equal(nodes.get(config.counter).textContent, '0');
    assert.equal(nodes.get(config.button).disabled, true);
    assert.match(nodes.get(config.list).innerHTML, /正在读取/);
    await context[config.operate](modal);
    assert.equal(sent.length, 1);

    modal.dataset.session = '2';
    const nextRead = context[config.refresh](modal);
    firstReply.resolve([{ id: 'outdated', fileName: '过期.jar' }]);
    await firstRead;
    assert.equal(context[config.key].length, 0);
    assert.equal(nodes.get(config.button).disabled, true);
    nextReply.resolve([config.item]);
    await nextRead;
    assert.deepEqual(sent, [
      [config.command, 'directory-a', '同名整合包', 'instance-identity'],
      [config.command, 'directory-a', '同名整合包', 'instance-identity'],
    ]);
    assert.equal(nodes.get(config.counter).textContent, '1');
    assert.equal(nodes.get(config.button).disabled, false);
    assert.match(nodes.get(config.list).innerHTML, /新\.jar/);
  });
}

test('实例跟随全局时忽略旧 Java 路径，指定模式仍保留实例选择', () => {
  const context = createContext();
  context.localStorage.setItem('selectedJavaPath', 'global-java21');
  context.localStorage.setItem('game/instance/javaPath', 'instance-java8');
  loadFunctions(context, 'js/pages/home.js', ['resolveManualJavaPath']);
  assert.equal(context.resolveManualJavaPath('instance', 'game', 'global'), 'global-java21');
  assert.equal(context.resolveManualJavaPath('instance', 'game', 'manual'), 'instance-java8');
});

for (const scenario of [
  { name: '实例手动 Java', instanceMode: 'manual', globalMode: 'auto', expected: 'instance-java8' },
  { name: '跟随全局手动 Java', instanceMode: 'global', globalMode: 'manual', expected: 'global-java17' },
  { name: '自动 Java 未安装', instanceMode: 'auto', globalMode: 'manual', expected: null },
  { name: '自动 Java 已安装', instanceMode: 'auto', globalMode: 'manual', installed: 'installed-java21', expected: 'installed-java21' },
]) {
  test(`MOD 检测传递${scenario.name}的实际路径，未知时不代入推荐版本`, async () => {
    const context = createContext();
    const button = { textContent: 'MOD检测', disabled: false };
    const detailPage = recoveryUiNode();
    detailPage.classList.add('active');
    const commands = [];
    const alerts = [];
    let analyzeArgs;
    context.localStorage.setItem('gameDir', 'game');
    context.localStorage.setItem('game/整合包/javaMode', scenario.instanceMode);
    context.localStorage.setItem('game/整合包/javaPath', 'instance-java8');
    context.localStorage.setItem('javaMode', scenario.globalMode);
    context.localStorage.setItem('selectedJavaPath', 'global-java17');
    Object.assign(context, {
      currentDetailInstance: '整合包',
      currentDetailInfo: { mc_version: '1.21', loader_type: 'fabric', instanceIdentity: 'analysis-instance' },
      modAnalyzeSeq: 0,
      document: { getElementById: id => id === 'pageInstanceDetail' ? detailPage : button },
      console: { warn() {} },
      saveCachedJavaList() {},
      waitForTauri: async () => ({ core: { invoke: async (command, args) => {
        commands.push(command);
        if (command === 'find_automatic_java') {
          assert.equal(args.gameDir, 'game');
          assert.equal(args.expectedMajor, 21);
          return scenario.installed ? { major: 21, path: scenario.installed, is_64_bit: true } : null;
        }
        assert.equal(command, 'analyze_instance_mods');
        analyzeArgs = args;
        return {};
      } } }),
      showAlert: async message => alerts.push(message), formatInstanceAnalyzeResult: () => '检测结果',
    });
    loadFunctions(context, 'js/pages/home.js', ['resolveInstanceJavaSelection', 'resolveManualJavaPath', 'getRequiredJavaMajor', 'findInstalledJava']);
    loadFunctions(context, 'js/pages/instance-detail.js', ['analyzeCurrentInstanceMods', 'isCurrentDetailContext',
      'resolveModOperationJavaPath']);
    await context.analyzeCurrentInstanceMods();
    assert.equal(analyzeArgs.expectedInstanceIdentity, 'analysis-instance');
    assert.equal(analyzeArgs.javaPath, scenario.expected);
    assert.deepEqual(alerts, ['检测结果']);
    assert.equal(commands.includes('find_automatic_java'), scenario.instanceMode === 'auto');
    assert.equal(button.disabled, false);
  });
}

for (const mode of [null, 'auto', 'manual']) {
  test(`在线整合包安装显式传递 ${mode || '默认 auto'} 模式，保留路径供后端校验`, async () => {
    const context = createContext();
    const accountRequired = mode === 'manual';
    let installedArgs;
    const button = { dataset: { index: '0', url: 'https://example.invalid/pack.zip', filename: 'pack.zip' },
      addEventListener: (_, callback) => { button.click = callback; } };
    const list = { insertAdjacentHTML() {}, querySelectorAll: () => [button] };
    Object.assign(context, {
      document: { getElementById: id => id === 'modpackVersionList' ? list : null },
      modpackVersionState: { versions: [], offset: 0, rowIndexes: new Map(), seenVersionKeys: new Set() },
      escapeHtml: String, formatFileSize: () => '',
      acquireInstallEventName: () => true, releaseInstallEventName() {}, createUiTaskId: () => 'install-test',
      createInstallCancelController: () => ({ settle() {} }),
      showToast: message => assert.fail(message), console: { warn() {} },
      waitForTauri: async () => ({ event: { listen: async () => () => {} }, core: { invoke: async (command, args) => {
        if (command === 'game_download_requires_account') return accountRequired;
        assert.equal(command, 'install_modpack_direct');
        installedArgs = args;
      } } }),
    });
    context.localStorage.setItem('gameDir', 'game');
    context.localStorage.setItem('selectedJavaPath', 'java8-path');
    context.localStorage.setItem('loginMode', 'offline');
    if (mode) {
      context.localStorage.setItem('javaMode', mode);
      context.localStorage.setItem('msAccounts', JSON.stringify([
        { uuid: 'old', access_token: 'unused' },
        { uuid: 'active', access_token: 'minecraft-access' },
      ]));
      context.localStorage.setItem('activeAccountIdx', '1');
    }
    if (!accountRequired) forbidDownloadAccountAccess(context);
    loadFunctions(context, 'js/pages/modpack.js', ['getModpackVersionArtifacts', 'appendModpackVersions', 'renderModpackVersionRow', 'bindModpackVersionInstallButtons']);
    context.appendModpackVersions([{ version_id: 'version-one', download_url: button.dataset.url, file_name: 'pack.zip' }]);
    await button.click();
    assert.equal(installedArgs.javaMode, mode || 'auto');
    assert.equal(installedArgs.javaPath, 'java8-path');
    assert.equal(installedArgs.gameDir, 'game');
    assert.equal(installedArgs.onlineAccountAccessToken, accountRequired ? 'minecraft-access' : undefined);
    assert.equal(installedArgs.onlineAccountUuid, accountRequired ? 'active' : undefined);
    assert.equal(Object.hasOwn(installedArgs, 'onlineAccountAccessToken'), accountRequired);
    assert.equal(Object.hasOwn(installedArgs, 'onlineAccountUuid'), accountRequired);
  });
}

test('在线整合包按任务标识对账并忽略旧终态，已停止时刷新列表和释放同名锁', async () => {
  const context = createContext();
  let listener;
  let submitted;
  let released = 0;
  let cancellationOptions;
  const timers = new Map();
  const reconciliations = [];
  const warnings = [];
  const terminalStages = [];
  let running = true;
  const queries = [];
  const button = { dataset: { index: '0', url: 'https://example.invalid/pack.zip', filename: 'pack.zip' },
    addEventListener: (_, callback) => { button.click = callback; } };
  const list = { insertAdjacentHTML() {}, querySelectorAll: () => [button] };
  Object.assign(context, {
    document: { getElementById: id => id === 'modpackVersionList' ? list : null },
    modpackVersionState: { versions: [], offset: 0, rowIndexes: new Map(), seenVersionKeys: new Set() },
    escapeHtml: String, formatFileSize: () => '', createUiTaskId: () => 'online-current',
    acquireInstallEventName: () => true, releaseInstallEventName: () => released++,
    createInstallCancelController: options => {
      cancellationOptions = options;
      return { settle() {}, markBackendReady() {} };
    },
    renderInstallTerminal: ({ stage }) => terminalStages.push(stage),
    loadInstalledVersions: options => reconciliations.push(options),
    showToast: message => warnings.push(message), console: { warn() {} },
    setTimeout(callback, delay) { const id = {}; timers.set(id, { callback, delay }); return id; },
    clearTimeout: id => timers.delete(id),
    waitForTauri: async () => ({ event: { listen: async (_, handler) => { listener = handler; return () => {}; } },
      core: { invoke: async (command, args) => {
        if (command === 'game_download_requires_account') return false;
        if (command === 'install_modpack_direct') { submitted = args; return; }
        assert.equal(command, 'is_install_task_running');
        queries.push(args);
        return running;
      } } }),
  });
  forbidDownloadAccountAccess(context);
  context.localStorage.setItem('gameDir', 'directory-a');
  loadFunctions(context, 'js/pages/modpack.js', ['getModpackVersionArtifacts', 'appendModpackVersions', 'renderModpackVersionRow', 'bindModpackVersionInstallButtons']);
  context.appendModpackVersions([{ version_id: 'one', download_url: button.dataset.url, file_name: 'pack.zip' }]);
  await button.click();
  for (const task_id of [undefined, 'directory-b-pack', 'previous-pack']) {
    listener({ payload: { task_id, name: 'pack.zip', stage: 'done' } });
  }
  assert.equal(released, 0);
  assert.equal(submitted.progressId, 'online-current');
  assert.equal(cancellationOptions.progressId, submitted.progressId);
  assert.equal(cancellationOptions.requireBackendReady, true);
  const fireWatchdog = async () => {
    const entry = [...timers].find(([, timer]) => timer.delay === 60000);
    assert.ok(entry);
    timers.delete(entry[0]);
    await entry[1].callback();
  };
  await fireWatchdog();
  assert.equal(released, 0, '后台仍在安装时继续监听');
  context.localStorage.setItem('gameDir', 'directory-b');
  running = false;
  await fireWatchdog();
  assert.deepEqual(queries.map(args => [args.gameDir, args.fileName, args.progressId]), [
    ['directory-a', 'pack.zip', submitted.progressId], ['directory-a', 'pack.zip', submitted.progressId],
  ]);
  assert.equal(released, 1);
  assert.deepEqual(terminalStages, ['unknown']);
  assert.equal(reconciliations[0].fresh, true);
  assert.match(warnings[0], /pack\.zip.*未收到安装结果/);
  listener({ payload: { task_id: submitted.progressId, name: 'pack.zip', stage: 'done' } });
  assert.equal(released, 1);
  assert.deepEqual(terminalStages, ['unknown']);
});

for (const cancelWhileRefreshing of [false, true]) {
  test(`整合包过期时刷新首轮账号${cancelWhileRefreshing ? '，期间可取消' : '，重试隔离旧任务'}`, async () => {
    const context = createContext();
    const accountA = { uuid: 'a', access_token: 'expired', refresh_token: 'refresh-a' };
    const accountB = { uuid: 'b', access_token: 'current-b', refresh_token: 'refresh-b' };
    const store = account => context.localStorage.setItem('msAccounts', JSON.stringify([account, accountB]));
    store(accountA);
    const refreshing = deferred();
    const invocations = [];
    const terminals = [];
    const refreshUuids = [];
    const button = { setAttribute() {} };
    const status = {};
    context.createUiTaskId = () => 'retry';
    context.refreshMsAccountForLaunch = async uuid => {
      refreshUuids.push(uuid);
      await refreshing.promise;
      store({ ...accountA, access_token: 'fresh-a' });
    };
    loadFunctions(context, 'js/pages/settings.js', ['readStoredMsAccounts']);
    loadFunctions(context, 'js/utils.js', ['createInstallCancelController']);
    const flow = context.createModpackInstallFlow({
      tauri: { core: { invoke: () => assert.fail('前端刷新期间没有活动的后端取消目标') } },
      fileName: 'pack.zip', gameDir: 'directory', progressId: 'initial', accountUuid: 'a',
      getCancelButton: () => button, getStatusElement: () => status,
      install: async (id, credentials) => { invocations.push([id, credentials.onlineAccountUuid, credentials.onlineAccountAccessToken]); },
      onProgress() {}, onTerminal: stage => terminals.push(stage),
    });
    const expired = task_id => flow.receive({ task_id, stage: 'error', kind: 'game-download-account-expired', detail: '过期' });
    await flow.start();
    context.localStorage.setItem('activeAccountIdx', '1');
    expired('initial');
    assert.deepEqual(refreshUuids, ['a']);
    assert.equal(button.disabled, false);
    assert.match(status.textContent, /刷新正版账号/);
    assert.deepEqual(terminals, []);
    if (cancelWhileRefreshing) await flow.requestCancel();
    refreshing.resolve();
    await new Promise(resolve => setImmediate(resolve));
    flow.receive({ task_id: 'initial', stage: 'done' });
    if (cancelWhileRefreshing) {
      assert.deepEqual(invocations, [['initial', 'a', 'expired']]);
      assert.deepEqual(terminals, ['cancelled']);
    } else {
      assert.deepEqual(invocations, [['initial', 'a', 'expired'], ['retry', 'a', 'fresh-a']]);
      assert.deepEqual(terminals, []);
      expired('retry');
      assert.deepEqual(terminals, ['error']);
      assert.deepEqual(refreshUuids, ['a']);
    }
  });
}

test('整合包等候期间只重读原账号，已移除或未选择账号仍允许复用已下载的本体', async () => {
  for (const scenario of ['refreshed', 'removed', 'no-account']) {
    const context = createContext();
    context.createInstallCancelController = () => ({ settle() {} });
    const account = { uuid: 'a', access_token: 'old-a' };
    const other = { uuid: 'b', access_token: 'token-b' };
    context.localStorage.setItem('msAccounts', JSON.stringify([account, other]));
    let credentials;
    const flow = context.createModpackInstallFlow({
      tauri: {}, fileName: 'pack.zip', gameDir: 'game', progressId: 'initial',
      accountUuid: scenario === 'no-account' ? null : 'a',
      getCancelButton: () => null, getStatusElement: () => null,
      install: async (_, value) => { credentials = value; return { stage: 'done' }; },
      onProgress() {}, onTerminal() {},
    });
    context.localStorage.setItem('msAccounts', JSON.stringify(scenario === 'removed'
      ? [other] : [other, { ...account, access_token: 'fresh-a' }]));
    await flow.start();
    assert.equal(credentials.onlineAccountUuid, scenario === 'refreshed' ? 'a' : undefined);
    assert.equal(credentials.onlineAccountAccessToken, scenario === 'refreshed' ? 'fresh-a' : undefined);
  }
});

test('整合包仅保存刷新凭据时等到后端需要本体才刷新原账号', async () => {
  const context = createContext();
  loadFunctions(context, 'js/utils.js', ['createInstallCancelController']);
  const account = { uuid: 'a', refresh_token: 'refresh-a' };
  const store = value => context.localStorage.setItem('msAccounts', JSON.stringify([value]));
  store(account);
  const calls = [];
  context.createUiTaskId = () => 'retry';
  context.refreshMsAccountForLaunch = async uuid => {
    calls.push(['refresh', uuid]);
    store({ ...account, access_token: 'new' });
  };
  const flow = context.createModpackInstallFlow({
    tauri: {}, fileName: 'pack.zip', gameDir: 'game', progressId: 'first', accountUuid: 'a',
    getCancelButton: () => null, getStatusElement: () => null,
    install: async (id, credentials) => { calls.push([id, credentials.onlineAccountAccessToken]); },
    onProgress() {}, onTerminal() {},
  });
  await flow.start();
  assert.deepEqual(calls, [['first', undefined]]);
  flow.receive({ task_id: 'first', stage: 'error', kind: 'game-download-account-required', detail: '本体需要下载' });
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(calls, [['first', undefined], ['refresh', 'a'], ['retry', 'new']]);
  flow.settle();
});

test('整合包取消后清理失败，保留目录随错误写入可复制的下载历史', async () => {
  const context = createContext();
  const node = () => ({
    children: [], dataset: {},
    setAttribute(key, value) { this[key] = value; },
    addEventListener() {},
    append(...children) { this.children.push(...children); },
    appendChild(child) { this.children.push(child); },
    querySelectorAll() { return this.children; },
  });
  const history = node();
  const toasts = [];
  const retainedPath = 'D:/游戏目录/已保留的安装';
  Object.assign(context, {
    document: { getElementById: () => history, createElement: node },
    createInstallCancelController: () => ({ settle() {} }),
    showToast: message => toasts.push(message),
  });
  const flow = context.createModpackInstallFlow({
    tauri: {}, fileName: 'pack.zip', gameDir: 'game', progressId: 'install',
    getCancelButton: () => null, getStatusElement: () => null,
    install: async () => {},
    onProgress() {},
    onTerminal: (stage, detail, path) => {
      assert.equal(stage, 'error');
      context.reportDownloadFailure('install', '安装失败', detail, path);
    },
  });
  await flow.start();
  flow.receive({ task_id: 'install', stage: 'error', detail: '取消后清理失败 E:/其他路径',
    retained_path: retainedPath });
  const detail = history.children[0].children[1];
  assert.equal(detail['data-copyable-text'], '');
  assert.match(detail.textContent, /取消后清理失败 \[本地路径\]/);
  assert.ok(detail.textContent.includes(retainedPath));
  assert.ok(!toasts[0].includes(retainedPath));
});

test('拖入整合包的排队任务保留入队时 Java 模式、路径和目录，后续设置更改不串任务', async () => {
  const context = createContext();
  const listeners = new Map();
  const invoked = [];
  const firstStarted = deferred();
  const secondStarted = deferred();
  const node = () => ({ style: {}, dataset: {}, classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    setAttribute() {}, addEventListener() {}, querySelector: () => null, appendChild() {} });
  const overlay = node();
  const pill = node();
  const tauri = {
    event: { listen: async (name, handler) => { listeners.set(name, handler); return () => listeners.delete(name); } },
    core: { invoke: async (command, args) => {
      if (command === 'game_download_requires_account') return true;
      assert.equal(command, 'import_modpack');
      invoked.push(args);
      (invoked.length === 1 ? firstStarted : secondStarted).resolve();
    } },
  };
  Object.assign(context, {
    document: { getElementById: id => id === 'modpackDropOverlay' ? overlay : id === 'modpackDropPill' ? pill : null,
      addEventListener() {}, createElement: node },
    waitForTauri: async () => tauri, setTimeout() {}, clearTimeout() {}, console: { warn() {}, error: error => assert.fail(String(error)) },
    escapeHtml: String, acquireInstallEventName: () => true, releaseInstallEventName() {}, createUiTaskId: () => `drop-${invoked.length}`,
    createInstallCancelController: () => ({ settle() {}, markBackendReady() {} }), renderInstallTerminal() {},
    showToast: message => assert.fail(message),
  });
  context.localStorage.setItem('gameDir', 'directory-a');
  context.localStorage.setItem('javaMode', 'auto');
  context.localStorage.setItem('selectedJavaPath', 'residual-java8');
  loadFunctions(context, 'js/pages/modpack_drop.js', ['initModpackDrop']);
  await context.initModpackDrop();
  listeners.get('modpack-drop')({ payload: { path: 'packs/first.zip' } });
  await firstStarted.promise;
  context.localStorage.setItem('javaMode', 'manual');
  context.localStorage.setItem('selectedJavaPath', 'selected-java17');
  context.localStorage.setItem('msAccounts', JSON.stringify([{ uuid: 'a', access_token: 'queued-access' }]));
  listeners.get('modpack-drop')({ payload: { path: 'packs/second.zip' } });
  context.localStorage.setItem('gameDir', 'directory-b');
  context.localStorage.setItem('javaMode', 'auto');
  context.localStorage.setItem('selectedJavaPath', 'changed-java21');
  context.localStorage.setItem('msAccounts', JSON.stringify([{ uuid: 'a', access_token: 'new-access' }]));
  assert.equal(invoked.length, 1);
  listeners.get('install-progress')({ payload: { task_id: invoked[0].progressId, name: 'first.zip', stage: 'done' } });
  await secondStarted.promise;
  assert.deepEqual(invoked.map(args => [args.gameDir, args.javaMode, args.javaPath]), [
    ['directory-a', 'auto', 'residual-java8'], ['directory-a', 'manual', 'selected-java17'],
  ]);
  assert.equal(invoked[0].onlineAccountAccessToken, undefined);
  assert.equal(invoked[1].onlineAccountAccessToken, 'new-access');
  assert.equal(invoked[1].onlineAccountUuid, 'a');
  listeners.get('install-progress')({ payload: { task_id: invoked[1].progressId, name: 'second.zip', stage: 'done' } });
});

test('Java 后台推荐及主动扫描保留手选路径，手动路径为空时主动查找可补选', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/settings.js', ['selectJavaSearchPath']);
  context.localStorage.setItem('javaMode', 'manual');
  context.localStorage.setItem('selectedJavaPath', 'custom-java');
  const results = [{ major: 8, path: 'java8', is_64_bit: true }, { major: 21, path: 'java21', is_64_bit: true }];
  assert.equal(context.selectJavaSearchPath(results, 21, true, 'custom-java', 'manual'), 'custom-java');
  assert.equal(context.selectJavaSearchPath(results, 21, false, 'custom-java', 'manual'), 'custom-java');
  context.localStorage.setItem('javaMode', 'auto');
  assert.equal(context.selectJavaSearchPath(results, 21, true, '', 'auto'), 'java21');
  assert.equal(context.localStorage.getItem('recommendedJavaPath'), 'java21');
  assert.equal(context.localStorage.getItem('selectedJavaPath'), 'custom-java');
  assert.equal(context.selectJavaSearchPath([], 21, true, 'java21', 'auto'), '');
  assert.equal(context.localStorage.getItem('recommendedJavaPath'), null);
  context.localStorage.setItem('javaMode', 'manual');
  assert.equal(context.selectJavaSearchPath(results, 8, true, 'custom-java', 'manual'), 'custom-java');
  assert.equal(context.localStorage.getItem('selectedJavaPath'), 'custom-java');
  context.localStorage.removeItem('selectedJavaPath');
  assert.equal(context.selectJavaSearchPath(results.slice(0, 1), 21, false, '', 'manual'), '');
  assert.equal(context.localStorage.getItem('selectedJavaPath'), null);
  assert.equal(context.selectJavaSearchPath(results, 21, false, '', 'manual'), 'java21');
});

test('扫描完成不会覆盖扫描期间选择的新路径或新模式', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/settings.js', ['selectJavaSearchPath']);
  context.localStorage.setItem('recommendedJavaPath', 'new-recommendation');
  context.localStorage.setItem('selectedJavaPath', 'manual-choice');
  assert.equal(context.selectJavaSearchPath([{ major: 21, path: 'java21' }], 21, false, 'old-recommendation', 'auto'), 'new-recommendation');
  context.localStorage.setItem('javaMode', 'manual');
  assert.equal(context.selectJavaSearchPath([{ major: 21, path: 'java21' }], 21, false, 'new-recommendation', 'auto'), 'manual-choice');
});

test('离开实例详情后 MOD 检测迟到的结果不再弹窗', { timeout: 1000 }, async () => {
  const context = createContext();
  const button = { textContent: 'MOD检测', disabled: false };
  const detailPage = recoveryUiNode();
  detailPage.classList.add('active');
  const response = deferred();
  const started = deferred();
  context.localStorage.setItem('gameDir', 'game');
  Object.assign(context, {
    currentDetailInstance: '实例', currentDetailInfo: { instanceIdentity: 'analysis-instance' }, modAnalyzeSeq: 0,
    document: { getElementById: id => id === 'pageInstanceDetail' ? detailPage : button },
    resolveModOperationJavaPath: async () => null,
    waitForTauri: async () => ({ core: { invoke: () => { started.resolve(); return response.promise; } } }),
    showAlert: async () => assert.fail('详情页已经离开'), formatInstanceAnalyzeResult: () => '检测结果',
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['analyzeCurrentInstanceMods', 'isCurrentDetailContext']);
  const pending = context.analyzeCurrentInstanceMods();
  await started.promise;
  detailPage.classList.remove('active');
  response.resolve({});
  await pending;
  assert.equal(button.disabled, false);
});

for (const outcome of ['success', 'error']) {
  test(`后台导出${outcome}后关闭没有操作绑定的新弹窗`, () => {
    const context = createContext();
    const task = { key: 'game/pack', name: 'pack', running: true, inFlight: true, result: outcome === 'success' ? {} : null };
    let removed = false;
    const modal = { dataset: { exportTaskKey: task.key }, querySelector: () => ({ onclick: null }), remove: () => { removed = true; } };
    context.document = { getElementById: () => modal };
    context.modpackExportTasks = new Map([[task.key, task]]);
    context.activeModpackExportTaskKeys = new Map([[task.name, task.key]]);
    loadFunctions(context, 'js/pages/instance-detail.js', ['isModpackExportTaskActive', 'releaseModpackExportTask', 'finishModpackExportTask']);
    context.finishModpackExportTask(task);
    assert.equal(removed, true);
    assert.equal(task.inFlight, false);
    assert.equal(context.modpackExportTasks.size, 0);
    assert.equal(context.activeModpackExportTaskKeys.size, 0);
  });
}

test('一个实例导出结束不会关闭另一个实例的弹窗', () => {
  const context = createContext();
  const task = { key: 'game/a', name: 'a', running: true, inFlight: true, result: {} };
  context.document = { getElementById: () => ({ dataset: { exportTaskKey: 'game/b' }, remove: () => assert.fail('误关其他实例') }) };
  context.modpackExportTasks = new Map([[task.key, task]]);
  context.activeModpackExportTaskKeys = new Map([[task.name, task.key]]);
  loadFunctions(context, 'js/pages/instance-detail.js', ['isModpackExportTaskActive', 'releaseModpackExportTask', 'finishModpackExportTask']);
  context.finishModpackExportTask(task);
  assert.equal(context.modpackExportTasks.size, 0);
});

for (const updated of [0, 1]) {
  test(`Mod 更新 ${updated} 个文件时正确选择是否强制补扫并保留实际结果`, async () => {
    const { context, modal, nodes, calls } = modRollbackContext();
    context.waitForTauri = async () => ({ event: { listen: async () => () => {} }, core: { invoke: async command => {
      assert.equal(command, 'update_mods_from_cache');
      return { updated, failed: [], warnings: [], oldBackups: [], rollbackRecords: [] };
    } } });
    loadFunctions(context, 'js/pages/instance-detail.js', ['runSelectedModUpdates']);
    await context.runSelectedModUpdates(modal);
    assert.equal(calls.find(call => call.command === 'list_mods').args.force, updated > 0);
    assert.equal(nodes.get('modBulkUpdateStatus').textContent, `已更新 ${updated} 个 Mod`);
    assert.equal(modal.dataset.running, 'false');
  });
}

for (const outcome of [
  { name: '部分失败', updated: 1, failed: ['乙更新失败'], warnings: [], status: '已更新 1 个，失败 1 个', titles: ['部分更新失败'] },
  { name: '全部失败', updated: 0, failed: ['甲更新失败'], warnings: [], status: '已更新 0 个，失败 1 个', titles: ['部分更新失败'] },
  { name: '完成但有提示', updated: 1, failed: [], warnings: ['备份未清理'], status: '已更新 1 个 Mod，有 1 条提示', titles: ['更新完成，但有提示'] },
  { name: '零更新且有提示', updated: 0, failed: [], warnings: ['文件已是最新版'], status: '已更新 0 个 Mod，有 1 条提示', titles: ['更新完成，但有提示'] },
]) {
  test(`Mod 更新${outcome.name}后，列表重绘保留数量、结果和提示`, async () => {
    const { context, modal, nodes, checks, alerts, view } = modRollbackContext();
    context.applyModUpdateCacheView(view({ updates: [{ fileName: '甲.jar' }, { fileName: '乙.jar' }] }));
    context.waitForTauri = async () => ({ event: { listen: async () => () => {} }, core: { invoke: async command => {
      assert.equal(command, 'update_mods_from_cache');
      return { ...outcome, oldBackups: [], rollbackRecords: [], view: view({ updates: [{ fileName: '乙.jar' }] }) };
    } } });
    loadFunctions(context, 'js/pages/instance-detail.js', ['runSelectedModUpdates']);
    await context.runSelectedModUpdates(modal);
    assert.deepEqual(checks().map(input => input.value), ['乙.jar']);
    assert.equal(nodes.get('modBulkUpdateStatus').textContent, outcome.status);
    assert.deepEqual(alerts.map(alert => alert.title), outcome.titles);
    assert.equal(nodes.get('modBulkUpdateStart').disabled, false);
  });
}

test('Mod 更新结束前到达的缓存会补绘最新列表，并保留本次更新结果', async () => {
  const { context, modal, nodes, checks, view } = modRollbackContext();
  const backups = deferred();
  const backupStarted = deferred();
  context.waitForTauri = async () => ({ event: { listen: async () => () => {} }, core: { invoke: async command => {
    if (command === 'update_mods_from_cache') return { updated: 1, failed: [], warnings: [], rollbackRecords: [], view: view({ updates: [] }) };
    assert.equal(command, 'list_old_mod_backups');
    backupStarted.resolve();
    return backups.promise;
  } } });
  loadFunctions(context, 'js/pages/instance-detail.js', ['runSelectedModUpdates']);
  const pending = context.runSelectedModUpdates(modal);
  await backupStarted.promise;
  context.applyModUpdateCacheView(view({ updates: [{ fileName: '稍后发现.jar' }] }), { fromEvent: true });
  assert.equal(modal.dataset.running, 'true');
  backups.resolve([]);
  await pending;
  assert.deepEqual(checks().map(input => input.value), ['稍后发现.jar']);
  assert.equal(nodes.get('modBulkUpdateStatus').textContent, '已更新 1 个 Mod');
  assert.equal(nodes.get('modBulkUpdateStart').disabled, false);
  assert.equal(modal.dataset.running, 'false');
});

test('Mod 更新提交绑定已展示的计划和制品，后端拒绝过期计划后重读', async () => {
  const { context, modal, alerts, view } = modRollbackContext();
  const old = { fileName: '甲.jar', source: 'modrinth', projectId: 'mod', latestVersionId: 'old', latestFileName: '甲旧.jar' };
  const next = { ...old, latestVersionId: 'next', latestFileName: '甲新.jar' };
  const command = deferred();
  const entered = deferred();
  let submitted;
  let reloads = 0;
  context.applyModUpdateCacheView(view({ planGeneration: 'old-plan', updates: [old] }));
  context.waitForTauri = async () => ({ event: { listen: async () => () => {} }, core: { invoke: async (_, args) => {
    submitted = args;
    entered.resolve();
    return command.promise;
  } } });
  context.loadModUpdateCache = async () => {
    reloads++;
    context.applyModUpdateCacheView(view({ planGeneration: 'next-plan', updates: [next] }));
  };
  loadFunctions(context, 'js/pages/instance-detail.js', ['runSelectedModUpdates']);
  const pending = context.runSelectedModUpdates(modal);
  await entered.promise;
  context.applyModUpdateCacheView(view({ planGeneration: 'next-plan', updates: [next] }));
  command.reject('Mod 更新计划已变化，请刷新后重新选择');
  await pending;
  assert.equal(submitted.expectedPlanGeneration, 'old-plan');
  assert.deepEqual(Array.from(submitted.selectedFileNames), [old.fileName]);
  assert.deepEqual(Array.from(submitted.selectedArtifacts, artifact => ({ ...artifact })), [old]);
  assert.equal(reloads, 1);
  assert.equal(context.modUpdatePlanGeneration, 'next-plan');
  assert.match(alerts[0].message, /请刷新后重新选择/);
});

test('Mod 更新按任务 ID 切换提交保护，已隐藏的任务只提示结果且不能重复提交', async () => {
  const { context, modal, nodes } = modRollbackContext();
  const started = deferred();
  const command = deferred();
  const toasts = [];
  const cancelBtn = {};
  nodes.set('modBulkUpdateCancel', cancelBtn);
  let progress, progressId;
  let removed = false;
  let calls = 0;
  context.showToast = (message, type) => toasts.push([message, type]);
  context.waitForTauri = async () => ({
    event: { listen: async (channel, listener) => {
      assert.equal(channel, 'mod-update-execution');
      progress = payload => listener({ payload });
      return () => { removed = true; };
    } },
    core: { invoke: async (name, args) => {
      assert.equal(name, 'update_mods_from_cache');
      progressId = args.progressId;
      calls++;
      started.resolve();
      return command.promise;
    } },
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['runSelectedModUpdates']);
  const updating = context.runSelectedModUpdates(modal);
  await started.promise;
  assert.equal(cancelBtn.disabled, false);
  progress({ progressId: 'other', stage: 'committing' });
  assert.equal(cancelBtn.disabled, false);
  progress({ progressId, stage: 'ready' });
  assert.match(nodes.get('modBulkUpdateStatus').textContent, /正在下载和校验/);
  modal.classList.add('hidden');
  await context.runSelectedModUpdates(modal);
  assert.equal(calls, 1);
  progress({ progressId, stage: 'committing' });
  assert.equal(cancelBtn.disabled, true);
  command.resolve({ updated: 1 });
  await updating;
  assert.equal(removed, true);
  assert.equal(cancelBtn.disabled, false);
  assert.equal(modal.dataset.running, 'false');
  assert.deepEqual(toasts, [['同名整合包：已更新 1 个 Mod', 'success']]);
});

test('Mod 更新调用失败后，结束重绘不会清空失败原因', async () => {
  const { context, modal, nodes, alerts } = modRollbackContext();
  context.waitForTauri = async () => ({ event: { listen: async () => () => {} }, core: { invoke: async () => { throw new Error('模拟下载失败'); } } });
  loadFunctions(context, 'js/pages/instance-detail.js', ['runSelectedModUpdates']);
  await context.runSelectedModUpdates(modal);
  assert.equal(nodes.get('modBulkUpdateStatus').textContent, '更新失败：Error: 模拟下载失败');
  assert.equal(alerts[0].title, '更新失败');
  assert.equal(modal.dataset.running, 'false');
});

for (const target of ['example.jar', 'example.jar.disabled']) {
  test(`删除 ${target} 只移除对应文件、更新和来源记录`, () => {
    const context = createContext();
    const names = ['example.jar', 'example.jar.disabled', 'other.jar'];
    let rendered;
    let bulkRenders = 0;
    Object.assign(context, {
      currentModList: names.map(file_name => ({ file_name })),
      currentModUpdateList: names.map(fileName => ({ fileName })),
      currentModSourceLinks: [{ fileName: names[0] }, { file_name: names[1] }, { fileName: names[2] }],
      modBulkUpdateModal: { classList: { contains: () => false } },
      renderModList: (mods, options) => { rendered = Array.from(mods, item => item.file_name); assert.equal(options.final, false); },
      renderModUpdateList() {}, renderModBulkUpdateChoices: () => { bulkRenders++; },
    });
    loadFunctions(context, 'js/pages/instance-detail.js', ['sameLocalModFileName', 'applyLocalModDelete']);
    context.applyLocalModDelete(target);
    const expected = names.filter(name => name !== target);
    assert.deepEqual(rendered, expected);
    assert.deepEqual(Array.from(context.currentModUpdateList, item => item.fileName), expected);
    assert.deepEqual(Array.from(context.currentModSourceLinks, item => item.fileName || item.file_name), expected);
    assert.equal(bulkRenders, 1);
  });
}

test('删除切换过启用状态的文件时清理已无实际文件的缓存别名', () => {
  const context = createContext();
  Object.assign(context, {
    currentModList: [{ file_name: 'example.jar.DISABLED' }, { file_name: 'other.jar' }],
    currentModUpdateList: [{ fileName: 'example.jar' }, { fileName: 'other.jar' }],
    currentModSourceLinks: [{ file_name: 'example.jar' }, { fileName: 'other.jar' }],
    modBulkUpdateModal: null, renderModList() {}, renderModUpdateList() {},
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['sameLocalModFileName', 'applyLocalModDelete']);
  context.applyLocalModDelete('example.jar.DISABLED');
  assert.deepEqual(Array.from(context.currentModList, item => item.file_name), ['other.jar']);
  assert.deepEqual(Array.from(context.currentModUpdateList, item => item.fileName), ['other.jar']);
  assert.deepEqual(Array.from(context.currentModSourceLinks, item => item.fileName), ['other.jar']);
});

function textInteractionContext() {
  const context = createContext();
  const documentEvents = new Map();
  const bodyEvents = new Map();
  const copied = [];
  const commands = [];
  const buttons = ['copy', 'paste', 'cut'].map(action => ({ dataset: { action }, style: {}, disabled: false }));
  const menu = {
    style: {}, addEventListener() {}, querySelectorAll: () => buttons,
    getBoundingClientRect: () => ({ width: 100, height: 100 }),
  };
  let selection = null;
  let drags = 0;
  const appWindow = { startDragging: async () => { drags++; }, listen() {} };
  Object.assign(context, {
    console: { log() {}, warn() {} },
    location: { hostname: 'localhost', port: '1420' },
    window: {
      __TAURI__: { window: { getCurrentWindow: () => appWindow } },
      addEventListener() {}, getSelection: () => selection, innerWidth: 800, innerHeight: 600,
    },
    document: {
      addEventListener: (name, callback) => documentEvents.set(name, callback),
      getElementById: () => null,
      createElement: tag => tag === 'div' ? menu : {},
      head: { appendChild() {} },
      body: { appendChild() {}, addEventListener: (name, callback) => bodyEvents.set(name, callback) },
      execCommand: command => commands.push(command),
    },
    navigator: { clipboard: { writeText: async value => copied.push(value) } },
  });
  vm.runInContext(fs.readFileSync(path.join(__dirname, '..', 'js/tauri.js'), 'utf8'), context, { filename: 'js/tauri.js' });
  const page = { closest: () => null, focus() {} };
  const log = { closest: selector => selector.includes('.oaoi-toast-msg') ? log : null, focus() {} };
  const diagnostic = { closest: selector => selector.includes('[data-copyable-text]') ? diagnostic : null, focus() {} };
  const input = { closest: selector => selector.includes('input') ? input : null, focus() {} };
  function selectLog(endTarget = log, startTarget = log) {
    const range = {
      startContainer: { parentElement: startTarget }, endContainer: { parentElement: endTarget },
      cloneRange() { return this; },
    };
    selection = {
      rangeCount: 1, isCollapsed: false, getRangeAt: () => range, toString: () => '中文错误日志\n第二行',
      removeAllRanges() { this.rangeCount = 0; this.isCollapsed = true; },
      addRange(restoredRange) { this.rangeCount = 1; this.isCollapsed = false; this.getRangeAt = () => restoredRange; },
    };
  }
  function dispatch(name, target, extra = {}) {
    const event = { target, prevented: false, preventDefault() { this.prevented = true; }, ...extra };
    documentEvents.get(name)(event);
    return event;
  }
  return { context, buttons, copied, commands, page, log, diagnostic, input, menu, selectLog, dispatch, bodyEvents,
    drags: () => drags, clearSelection: () => { selection = null; } };
}

test('只读日志可选择和复制，页面其他文字及日志剪切仍被限制', () => {
  const ui = textInteractionContext();
  assert.equal(ui.dispatch('selectstart', ui.log).prevented, false);
  assert.equal(ui.dispatch('selectstart', ui.page).prevented, true);
  assert.equal(ui.dispatch('selectstart', ui.input).prevented, false);
  assert.equal(ui.dispatch('copy', ui.page).prevented, true);
  ui.selectLog();
  assert.equal(ui.dispatch('copy', ui.page).prevented, false);
  assert.equal(ui.dispatch('keydown', ui.page, { key: 'c', ctrlKey: true }).prevented, false);
  assert.equal(ui.dispatch('keydown', ui.page, { key: 'c', metaKey: true }).prevented, false);
  assert.equal(ui.dispatch('cut', ui.log).prevented, true);
  assert.equal(ui.dispatch('keydown', ui.log, { key: 'x', ctrlKey: true }).prevented, true);
  ui.selectLog(ui.page);
  assert.equal(ui.dispatch('copy', ui.page).prevented, true);
  assert.equal(ui.dispatch('keydown', ui.page, { key: 'c', ctrlKey: true }).prevented, true);
  assert.equal(ui.dispatch('copy', ui.input).prevented, false);
  assert.equal(ui.dispatch('cut', ui.input).prevented, false);
});

test('诊断正文标记允许选择与复制，跨不同正文区域的选区仍禁止复制', () => {
  const ui = textInteractionContext();
  const html = fs.readFileSync(path.join(__dirname, '..', 'index.html'), 'utf8');
  assert.match(html, /id="crashModalBody" data-copyable-text/);
  assert.equal(ui.dispatch('selectstart', ui.diagnostic).prevented, false);
  ui.selectLog(ui.diagnostic, ui.diagnostic);
  assert.equal(ui.dispatch('copy', ui.diagnostic).prevented, false);
  ui.selectLog(ui.log, ui.diagnostic);
  assert.equal(ui.dispatch('copy', ui.diagnostic).prevented, true);
});

test('已保留的安装路径独立渲染为可选择文本并转义内容', () => {
  const context = createContext();
  const overlay = { className: '', innerHTML: '', querySelector: () => ({ addEventListener() {} }),
    addEventListener() {}, setAttribute() {}, showModal() {} };
  const pathText = 'D:/游戏 目录/保留&旧文件';
  Object.assign(context, {
    document: { createElement: () => overlay, body: { appendChild() {} }, addEventListener() {} },
    openAppModals: new Set(), deferredToasts: [], toastDismissals: new Set(),
    requestAnimationFrame() {},
    escapeHtml: value => String(value).replaceAll('&', '&amp;'),
  });
  loadFunctions(context, 'js/utils.js', ['showAlert', 'showAppModal', 'openAppModal']);
  context.showAlert('文件已保留', { copyableText: pathText });
  assert.match(overlay.innerHTML, /文件已保留<span data-copyable-text tabindex="0">D:\/游戏 目录\/保留&amp;旧文件<\/span>/);
  context.showAlert('普通提示');
  assert.doesNotMatch(overlay.innerHTML, /data-copyable-text/);
});

test('嵌套原生弹窗全部关闭后才显示和播报新提示，并恢复已有提示的计时', () => {
  const markup = fs.readFileSync(path.join(__dirname, '..', 'index.html'), 'utf8');
  assert.match(markup, /id="oaoiToastAnnouncement" role="status"/);
  const context = createContext();
  const announcement = { textContent: '' };
  const nodes = new Map([['oaoiToastAnnouncement', announcement]]);
  const timers = new Map();
  const node = () => ({
    children: [], handlers: new Map(),
    scrollHeight: 20, clientHeight: 20, scrollTop: 0,
    setAttribute() {},
    showModal() { this.open = true; },
    addEventListener(type, callback) { this.handlers.set(type, callback); },
    removeEventListener(type) { this.handlers.delete(type); },
    close() { this.open = false; this.handlers.get('close')?.(); },
    appendChild(child) { this.children.push(child); },
    querySelector: () => ({ addEventListener() {}, scrollHeight: 20, clientHeight: 20 }),
  });
  Object.assign(context, {
    openAppModals: new Set(), deferredToasts: [], toastDismissals: new Set(),
    escapeHtml: String,
    document: { getElementById: id => nodes.get(id), createElement: node,
      body: { appendChild(element) { if (element.id) nodes.set(element.id, element); } } },
    setTimeout(callback, duration) { const id = {}; timers.set(id, { callback, duration }); return id; },
    clearTimeout(id) { timers.delete(id); },
  });
  loadFunctions(context, 'js/utils.js', ['showToast', 'showAppModal', 'openAppModal']);
  context.showToast('已有提示', 'info', 1000);
  assert.equal(announcement.textContent, '已有提示');
  const container = nodes.get('toastContainer');
  assert.equal(container.children.length, 1);
  assert.equal(timers.size, 1);
  const first = node();
  const second = node();
  context.showAppModal(first, '第一个弹窗', () => first.close());
  context.showAppModal(second, '第二个弹窗', () => second.close());
  context.showToast('后台错误', 'error', 2000);
  assert.equal(announcement.textContent, '已有提示');
  assert.equal(timers.size, 0);
  assert.equal(container.children.length, 1);
  second.close();
  assert.equal(timers.size, 0);
  assert.equal(container.children.length, 1);
  const queuedClose = first.handlers.get('close');
  first.open = false;
  context.openAppModal(first);
  queuedClose();
  assert.equal(timers.size, 0);
  first.close();
  assert.equal(container.children.length, 2);
  assert.equal(announcement.textContent, '后台错误');
  assert.deepEqual([...timers.values()].map(timer => timer.duration), [1000, 2000]);
});

test('日志右键仅复制已选文本，菜单转移焦点后保留中文内容，输入框仍提供编辑菜单', async () => {
  const ui = textInteractionContext();
  ui.selectLog();
  ui.dispatch('contextmenu', ui.log, { clientX: 20, clientY: 30 });
  assert.deepEqual(ui.buttons.map(button => button.style.display), ['', 'none', 'none']);
  assert.equal(ui.buttons[0].disabled, false);
  ui.clearSelection();
  await ui.context.runTextContextAction('copy', ui.log);
  await ui.context.runTextContextAction('paste', ui.log);
  await ui.context.runTextContextAction('cut', ui.log);
  assert.deepEqual(ui.copied, ['中文错误日志\n第二行']);
  assert.deepEqual(ui.commands, []);
  ui.dispatch('contextmenu', ui.log, { clientX: 20, clientY: 30 });
  assert.equal(ui.buttons[0].disabled, true);
  ui.dispatch('contextmenu', ui.input, { clientX: 20, clientY: 30 });
  assert.deepEqual(ui.buttons.map(button => button.style.display), ['', '', '']);
  assert.ok(ui.buttons.every(button => !button.disabled));
});

test('日志剪贴板接口不可用时恢复原选区执行复制，日志鼠标操作不拖动窗口', async () => {
  const ui = textInteractionContext();
  ui.selectLog();
  ui.dispatch('contextmenu', ui.log, { clientX: 20, clientY: 30 });
  ui.context.navigator.clipboard.writeText = async () => { throw new Error('模拟剪贴板接口不可用'); };
  ui.selectLog(ui.page);
  await ui.context.runTextContextAction('copy', ui.log);
  assert.deepEqual(ui.commands, ['copy']);
  assert.equal(ui.context.getReadonlyLogSelection().text, '中文错误日志\n第二行');
  await ui.context.initWindowControls();
  await ui.bodyEvents.get('mousedown')({ target: ui.log, button: 0 });
  assert.equal(ui.drags(), 0);
  await ui.bodyEvents.get('mousedown')({ target: ui.page, button: 0 });
  assert.equal(ui.drags(), 1);
});


function modListActionContext(action, invokeResult) {
  const context = createContext();
  const alerts = [];
  const calls = [];
  const timers = new Map();
  const classes = new Set();
  let current = true;
  let onClick;
  const button = {
    dataset: { file: '测试模组.jar', fileIdentity: 'original-file' }, disabled: false, textContent: action === 'delete' ? '🗑' : '启用',
    classList: { add: value => classes.add(value), remove: value => classes.delete(value) },
    closest: selector => selector === (action === 'delete' ? '.mod-delete-btn' : '.mod-toggle') ? button : null,
  };
  const list = { dataset: {}, contains: target => target === button, addEventListener: (_, listener) => { onClick = listener; } };
  Object.assign(context, {
    console: { warn() {} }, currentDetailInstance: '测试实例', instanceDetailContextSeq: 1,
    currentDetailInfo: { instanceIdentity: 'original-instance' },
    currentModList: [{ file_name: '测试模组.jar', fileIdentity: 'original-file' }],
    document: { getElementById: id => id === 'modList' ? list : null },
    isCurrentDetailContext: () => current,
    setTimeout: callback => { const id = timers.size + 1; timers.set(id, callback); return id; },
    clearTimeout: id => timers.delete(id),
    showAlert: async (message, options) => alerts.push({ message, ...options }),
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      calls.push({ command, args });
      return invokeResult();
    } } }),
    resetModUpdateState() {}, applyLocalModToggle() {}, applyLocalModDelete() {}, loadModUpdateCache() {},
  });
  context.localStorage.setItem('gameDir', '游戏目录');
  loadFunctions(context, 'js/pages/instance-detail.js', ['bindModListEvents']);
  context.bindModListEvents();
  return {
    button, alerts, calls, timers, classes, changeContext: () => { current = false; },
    click: () => onClick({ target: button, stopPropagation() {} }),
  };
}

for (const action of ['toggle', 'delete']) {
  test('Mod ' + action + ' 失败展示后端原因并恢复按钮，删除重试需重新确认', async () => {
    const ui = modListActionContext(action, () => { throw new Error('实例正在执行其他 Mod 操作'); });
    if (action === 'delete') await ui.click();
    await ui.click();
    assert.equal(ui.calls.length, 1);
    assert.equal(ui.calls[0].args.expectedInstanceIdentity, 'original-instance');
    assert.equal(ui.calls[0].args.expectedFileIdentity, 'original-file');
    assert.equal(ui.alerts.length, 1);
    assert.match(ui.alerts[0].message, /实例正在执行其他 Mod 操作/);
    assert.equal(ui.button.disabled, false);
    if (action === 'delete') {
      assert.equal(ui.button.dataset.confirming, undefined);
      assert.equal(ui.button.dataset.timerId, undefined);
      assert.equal(ui.button.textContent, '🗑');
      assert.equal(ui.classes.has('confirming'), false);
      assert.equal(ui.timers.size, 0);
      await ui.click();
      assert.equal(ui.calls.length, 1);
      assert.equal(ui.button.dataset.confirming, 'true');
    }
  });

  test('Mod ' + action + ' 请求期间防止重复提交，切换实例后不弹过期错误', async () => {
    const pending = deferred();
    const ui = modListActionContext(action, () => pending.promise);
    if (action === 'delete') await ui.click();
    const request = ui.click();
    await Promise.resolve();
    await ui.click();
    assert.equal(ui.calls.length, 1);
    assert.equal(ui.button.disabled, true);
    ui.changeContext();
    pending.reject(new Error('旧实例操作失败'));
    await request;
    assert.equal(ui.alerts.length, 0);
    assert.equal(ui.button.disabled, false);
  });
}

for (const type of ['number', 'email', 'text', 'textarea']) {
  test(type + ' 输入框粘贴保留支持的选区并提交设置', async () => {
    const ui = textInteractionContext();
    const events = [];
    class Input {
      constructor() {
        this.value = type === 'number' ? '4096' : '原始文字';
        this.selectionStart = ['number', 'email'].includes(type) ? null : 1;
        this.selectionEnd = ['number', 'email'].includes(type) ? null : 3;
      }
      focus() {}
      closest() { return null; }
      setRangeText(text, start, end, mode) {
        assert.equal(typeof this.selectionStart, 'number', '不支持选区的输入框不能调用 setRangeText');
        assert.equal(mode, 'end');
        this.value = this.value.slice(0, start) + text + this.value.slice(end);
      }
      dispatchEvent(event) { events.push(event); }
    }
    class Textarea extends Input {}
    Object.assign(ui.context, { Event, HTMLInputElement: Input, HTMLTextAreaElement: Textarea });
    ui.context.navigator.clipboard.readText = async () => type === 'number' ? '8192' : '中文';
    const input = type === 'textarea' ? new Textarea() : new Input();
    await ui.context.runTextContextAction('paste', input);
    assert.equal(input.value, type === 'number' ? '8192' : type === 'email' ? '中文' : '原中文字');
    assert.deepEqual(events.map(event => event.type), ['input', 'change']);
    assert.ok(events.every(event => event.bubbles));
    assert.deepEqual(ui.commands, []);
  });
}

test('全部版本搜索传递实例兼容上下文，旧缓存和现代 NeoForge 缓存不掩盖 Forge 结果', async () => {
  const context = createContext();
  const calls = [];
  const rendered = [];
  const input = { value: '测试模组' };
  const list = { dataset: {}, innerHTML: '' };
  context.localStorage.setItem('onlineSearchCache_v3', JSON.stringify({
    'all:neoforge:native:mod:测试模组': { _data: ['旧结果'], _ts: Date.now() },
  }));
  Object.assign(context, {
    currentDetailInstance: '现代实例', currentDetailInfo: { loader_type: 'neoforge', mc_version: '1.21.1' },
    currentOnlineCategory: 'mod', _onlineSearchId: 0, console: { warn() {} }, escapeHtml: String,
    document: { getElementById: id => id === 'onlineModSearch' ? input : id === 'onlineModList' ? list : null },
    renderOnlineResults: results => rendered.push(Array.from(results)),
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      calls.push({ command, args });
      assert.equal(args.includePageInfo, true);
      const results = args.compatibilityMcVersion === '1.20.1' ? ['NeoForge 项目', 'Forge 项目'] : ['NeoForge 项目'];
      return { results, sourceErrors: [] };
    } } }),
  });
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/instance-detail.js'), 'utf8');
  vm.runInContext(source.match(/^const CACHE_(?:KEY|TTL) =.*$/gm).join('\n'), context);
  loadFunctions(context, 'js/pages/instance-detail.js', [
    'getOnlineSearchCacheKey', 'isFreshOnlineSearchCacheEntry', 'readOnlineSearchCache',
    '_loadCache', '_saveCache', 'clearInstanceCache', 'clearStaleOnlineSearch', 'searchOnlineMods',
  ]);
  context.onlineSearchCache = context._loadCache();
  assert.equal(Object.keys(context.onlineSearchCache).length, 0);

  await context.searchOnlineMods();
  context.currentDetailInstance = '旧版实例';
  context.currentDetailInfo = { loader_type: 'neoforge', mc_version: '1.20.1' };
  await context.searchOnlineMods();
  await context.searchOnlineMods();
  context.currentDetailInstance = '现代实例';
  context.currentDetailInfo = { loader_type: 'neoforge', mc_version: '1.21.1' };
  await context.searchOnlineMods();

  assert.deepEqual(calls.map(call => [call.command, call.args.mcVersion, call.args.compatibilityMcVersion]), [
    ['search_online_mods', '', '1.21.1'], ['search_online_mods', '', '1.20.1'],
  ]);
  assert.deepEqual(rendered, [['NeoForge 项目'], ['NeoForge 项目', 'Forge 项目'], ['NeoForge 项目', 'Forge 项目'], ['NeoForge 项目']]);
  context.clearInstanceCache('1.20.1', 'neoforge');
  assert.equal(Object.keys(context.onlineSearchCache).length, 0);
});

test('在线 Mod 部分结果显示来源错误，同词重试成功后才持久化', async () => {
  const context = createContext();
  const input = { value: '同一个 Mod' };
  const retry = { addEventListener: (_, callback) => { retry.click = callback; } };
  const list = { dataset: {}, innerHTML: '', insertAdjacentHTML: (_, html) => { list.innerHTML += html; },
    querySelector: selector => selector === '.online-search-retry' ? retry : null };
  let attempts = 0;
  Object.assign(context, {
    currentDetailInstance: '实例', currentDetailInfo: { loader_type: 'fabric', mc_version: '1.21.1' },
    currentOnlineCategory: 'mod', _onlineSearchId: 0, console: { warn() {} }, escapeHtml: String,
    document: { getElementById: id => id === 'onlineModSearch' ? input : list },
    renderOnlineResults: results => { list.innerHTML = results.join(','); },
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      assert.equal(command, 'search_online_mods');
      assert.equal(args.includePageInfo, true);
      assert.equal(args.query, input.value);
      if (++attempts === 1) {
        return { results: ['可用项目'], sourceErrors: [{ source: 'modrinth', message: '暂时不可用' }] };
      }
      return { results: ['完整结果'], sourceErrors: [] };
    } } }),
  });
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/instance-detail.js'), 'utf8');
  vm.runInContext(source.match(/^const CACHE_(?:KEY|TTL) =.*$/gm).join('\n'), context);
  loadFunctions(context, 'js/pages/instance-detail.js',
    ['getOnlineSearchCacheKey', 'isFreshOnlineSearchCacheEntry', 'readOnlineSearchCache',
      '_saveCache', 'clearStaleOnlineSearch', 'searchOnlineMods']);
  context.onlineSearchCache = {};
  await context.searchOnlineMods();
  assert.match(list.innerHTML, /可用项目/);
  assert.match(list.innerHTML, /Modrinth.*暂时不可用/);
  assert.equal(context.localStorage.getItem('onlineSearchCache_v3'), null);
  await retry.click();
  assert.equal(list.innerHTML, '完整结果');
  assert.match(context.localStorage.getItem('onlineSearchCache_v3'), /完整结果/);
  await context.searchOnlineMods();
  assert.equal(attempts, 2);

  const key = context.getOnlineSearchCacheKey(context.currentDetailInfo, 'mod', input.value);
  const createdAt = context.onlineSearchCache[key]._ts;
  const ttl = 3 * 24 * 60 * 60 * 1000;
  context.Date = { now: () => createdAt + ttl + 1 };
  const expiredSearch = context.searchOnlineMods();
  assert.equal(Object.hasOwn(context.onlineSearchCache, key), false);
  assert.equal(Object.hasOwn(JSON.parse(context.localStorage.getItem('onlineSearchCache_v3')), key), false);
  await expiredSearch;
  assert.equal(attempts, 3);
  assert.equal(context.onlineSearchCache[key]._ts, createdAt + ttl + 1);
});

test('在线版本请求携带打开弹窗时的 Minecraft 版本并保留兼容筛选', async () => {
  const context = createContext();
  const calls = [];
  let pick;
  const events = new Map();
  const focus = [];
  const modal = recoveryUiNode();
  const list = { innerHTML: '', querySelectorAll: () => [{ dataset: { index: '0' }, addEventListener: (_, listener) => { pick = listener; } }] };
  const filter = { value: '', focus() { focus.push('filter'); }, addEventListener() {}, removeEventListener() {} };
  const opener = { isConnected: true, focus() { focus.push('opener'); } };
  const cancel = { addEventListener: (name, listener) => events.set(name, listener), removeEventListener() {} };
  const nodes = new Map([
    ['onlineModVersionTitle', {}], ['onlineModVersionList', list],
    ['onlineModVersionFilter', filter], ['onlineModVersionCancel', cancel],
  ]);
  const result = deferred();
  Object.assign(context, {
    document: { getElementById: id => nodes.get(id) }, ensureOnlineModVersionModal: () => modal,
    activeOnlineModVersionModalClose: null, escapeHtml: String, formatFileSize: () => '',
    waitForTauri: async () => ({ core: { invoke: (command, args) => { calls.push({ command, args }); return result.promise; } } }),
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['showOnlineModVersionModal']);
  const operation = { projectType: 'mod', instanceInfo: { loader_type: 'fabric', mc_version: '1.20.1' } };
  const selection = context.showOnlineModVersionModal({ project_id: 'cf:123', title: '测试模组' }, operation, opener);
  assert.equal(modal.hidden, false);
  assert.equal(modal.open, true);
  operation.instanceInfo.mc_version = '1.21.1';
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(calls[0].command, 'get_online_mod_versions');
  assert.equal(calls[0].args.mcVersion, '1.20.1');
  assert.equal(calls[0].args.loader, 'fabric');
  result.resolve([
    { version_id: '错误版本', mc_versions: '1.21.1' },
    { version_id: '兼容版本', mc_versions: '1.20.1' },
  ]);
  await new Promise(resolve => setImmediate(resolve));
  pick();
  assert.equal((await selection).version_id, '兼容版本');
  assert.equal(modal.hidden, true);
  assert.equal(modal.open, false);
  assert.deepEqual(focus, ['filter', 'opener']);
});

test('在线 Mod 原生版本弹窗通过 Escape 完成取消并恢复入口焦点', async () => {
  const context = createContext();
  const modal = recoveryUiNode();
  const list = recoveryUiNode();
  const opener = { isConnected: true, focus() { this.focused = true; } };
  let created = false;
  const document = {
    body: { insertAdjacentHTML(_, html) { assert.match(html, /<dialog[^>]+id="onlineModVersionModal"/); created = true; } },
    getElementById: id => ({ onlineModVersionModal: created ? modal : null, onlineModVersionList: list })[id],
  };
  Object.assign(context, {
    document, activeOnlineModVersionModalClose: null,
    waitForTauri: async () => ({ core: { invoke: async () => [] } }),
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['ensureOnlineModVersionModal', 'showOnlineModVersionModal']);
  const selected = context.showOnlineModVersionModal({ project_id: 'mr:mod', title: '测试' }, {}, opener);
  assert.equal(modal.open, true);
  let stopped = false;
  modal.handlers.get('keydown')({ key: 'Escape', stopPropagation() { stopped = true; } });
  assert.equal(stopped, true);
  let prevented = false;
  modal.handlers.get('cancel')({ preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(await selected, null);
  await Promise.resolve();
  assert.equal(modal.open, false);
  assert.equal(opener.focused, true);
});

function aiSettingsContext(enabled = true) {
  const context = createContext();
  const nodes = new Map();
  const calls = [];
  const errors = [];
  const createNode = () => ({
    value: '', textContent: '', disabled: false, style: {},
    addEventListener(name, listener) { this[name] = listener; },
  });
  for (const id of ['aiApiKey', 'aiApiUrl', 'aiModel', 'aiTestBtn', 'aiTestResult']) nodes.set(id, createNode());
  nodes.get('aiTestBtn').parentNode = { insertBefore: node => nodes.set(node.id, node) };
  Object.assign(context, {
    AbortController,
    console: { error: (...args) => errors.push(args) },
    document: { getElementById: id => nodes.get(id) || null, createElement: createNode },
    callAiApi: (...args) => {
      const pending = deferred();
      calls.push({ ...pending, key: args[0], url: args[1], model: args[2], signal: args[4] });
      return pending.promise;
    },
  });
  context.localStorage.setItem('ai_api_key', '测试密钥');
  context.localStorage.setItem('ai_api_url', 'https://example.invalid/v1');
  context.localStorage.setItem('ai_enabled', String(enabled));
  loadFunctions(context, 'js/pages/settings.js', ['initAiSettings']);
  context.initAiSettings();
  return { context, nodes, calls, errors };
}

for (const outcome of ['success', 'failure']) {
  test('AI 断开后忽略旧连接测试的 ' + outcome + '，保持停用和断开提示', async () => {
    const ui = aiSettingsContext();
    const pending = ui.nodes.get('aiTestBtn').click();
    assert.equal(ui.nodes.get('aiTestBtn').disabled, true);
    ui.nodes.get('aiDisconnectBtn').onclick();
    const disconnectedMessage = ui.nodes.get('aiTestResult').textContent;
    const disconnectedColor = ui.nodes.get('aiTestResult').style.color;
    assert.equal(ui.calls[0].signal.aborted, true);
    assert.equal(ui.nodes.get('aiTestBtn').disabled, false);
    if (outcome === 'success') ui.calls[0].resolve('旧连接成功');
    else ui.calls[0].reject(new Error('旧连接失败'));
    await pending;
    assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'false');
    assert.equal(ui.nodes.get('aiTestResult').textContent, disconnectedMessage);
    assert.equal(ui.nodes.get('aiTestResult').style.color, disconnectedColor);
    assert.equal(ui.nodes.get('aiDisconnectBtn').style.display, 'none');
    assert.equal(ui.errors.length, 0);
  });

  test('AI 重新测试期间旧请求的 ' + outcome + ' 不能解除新请求禁用或覆盖结果', async () => {
    const ui = aiSettingsContext();
    const oldRequest = ui.nodes.get('aiTestBtn').click();
    ui.nodes.get('aiDisconnectBtn').onclick();
    const newRequest = ui.nodes.get('aiTestBtn').click();
    if (outcome === 'success') ui.calls[0].resolve('旧连接成功');
    else ui.calls[0].reject(new Error('旧连接失败'));
    await oldRequest;
    assert.equal(ui.nodes.get('aiTestBtn').disabled, true);
    assert.equal(ui.nodes.get('aiTestResult').textContent, '测试中...');
    assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'false');
    assert.equal(ui.calls[1].signal.aborted, false);
    ui.calls[1].resolve('新连接成功');
    await newRequest;
    assert.equal(ui.nodes.get('aiTestBtn').disabled, false);
    assert.equal(ui.nodes.get('aiTestResult').textContent, '连接成功：新连接成功');
    assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'true');
    assert.equal(ui.nodes.get('aiDisconnectBtn').style.display, '');
    assert.equal(ui.errors.length, 0);
  });
}

test('AI 主动重新连接成功后启用分析并显示断开按钮', async () => {
  const ui = aiSettingsContext(false);
  const pending = ui.nodes.get('aiTestBtn').click();
  ui.calls[0].resolve('连接成功');
  await pending;
  assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'true');
  assert.equal(ui.nodes.get('aiTestResult').textContent, '连接成功：连接成功');
  assert.equal(ui.nodes.get('aiDisconnectBtn').style.display, '');
  assert.equal(ui.nodes.get('aiTestBtn').disabled, false);
});

test('AI 当前连接测试失败时保留停用状态并恢复按钮', async () => {
  const ui = aiSettingsContext(false);
  const pending = ui.nodes.get('aiTestBtn').click();
  ui.calls[0].reject(new Error('当前连接失败'));
  await pending;
  assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'false');
  assert.equal(ui.nodes.get('aiTestResult').textContent, '当前连接失败');
  assert.equal(ui.nodes.get('aiTestBtn').disabled, false);
  assert.equal(ui.errors.length, 1);
});

for (const [field, storageKey, value] of [
  ['aiApiKey', 'ai_api_key', '新的测试密钥'],
  ['aiApiUrl', 'ai_api_url', 'https://new.example.invalid/v1'],
  ['aiModel', 'ai_model', '新的测试模型'],
]) {
  for (const outcome of ['success', 'failure']) {
    test('AI 测试期间修改 ' + field + ' 后忽略旧配置的 ' + outcome, async () => {
      const ui = aiSettingsContext(false);
      const pending = ui.nodes.get('aiTestBtn').click();
      const input = ui.nodes.get(field);
      input.value = ' ' + value + ' ';
      input.input();
      const message = ui.nodes.get('aiTestResult').textContent;
      const color = ui.nodes.get('aiTestResult').style.color;
      assert.match(message, /配置已更改.*重新启用/);
      assert.equal(ui.context.localStorage.getItem(storageKey), value);
      assert.equal(ui.calls[0].signal.aborted, true);
      assert.equal(ui.nodes.get('aiTestBtn').disabled, false);
      if (outcome === 'success') ui.calls[0].resolve('旧配置连接成功');
      else ui.calls[0].reject(new Error('旧配置连接失败'));
      await pending;
      assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'false');
      assert.equal(ui.nodes.get('aiTestResult').textContent, message);
      assert.equal(ui.nodes.get('aiTestResult').style.color, color);
      assert.equal(ui.nodes.get('aiDisconnectBtn').style.display, 'none');
      assert.equal(ui.errors.length, 0);
    });
  }

  test('AI 已连接后修改 ' + field + ' 清除旧成功状态并停用分析', async () => {
    const ui = aiSettingsContext(false);
    const pending = ui.nodes.get('aiTestBtn').click();
    ui.calls[0].resolve('旧配置连接成功');
    await pending;
    assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'true');
    const input = ui.nodes.get(field);
    input.value = value;
    input.input();
    assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'false');
    assert.match(ui.nodes.get('aiTestResult').textContent, /配置已更改.*重新启用/);
    assert.equal(ui.nodes.get('aiDisconnectBtn').style.display, 'none');
    assert.equal(ui.nodes.get('aiTestBtn').disabled, false);
  });
}

for (const outcome of ['success', 'failure']) {
  test('AI 配置变化后重测时旧请求的 ' + outcome + ' 不覆盖新请求状态', async () => {
    const ui = aiSettingsContext(false);
    const oldRequest = ui.nodes.get('aiTestBtn').click();
    ui.nodes.get('aiApiKey').value = '新配置密钥';
    ui.nodes.get('aiApiKey').input();
    const newRequest = ui.nodes.get('aiTestBtn').click();
    assert.equal(ui.calls[1].key, '新配置密钥');
    if (outcome === 'success') ui.calls[0].resolve('旧连接成功');
    else ui.calls[0].reject(new Error('旧连接失败'));
    await oldRequest;
    assert.equal(ui.nodes.get('aiTestBtn').disabled, true);
    assert.equal(ui.nodes.get('aiTestResult').textContent, '测试中...');
    assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'false');
    assert.equal(ui.calls[1].signal.aborted, false);
    ui.calls[1].resolve('新配置连接成功');
    await newRequest;
    assert.equal(ui.nodes.get('aiTestBtn').disabled, false);
    assert.equal(ui.nodes.get('aiTestResult').textContent, '连接成功：新配置连接成功');
    assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'true');
    assert.equal(ui.nodes.get('aiDisconnectBtn').style.display, '');
    assert.equal(ui.errors.length, 0);
  });
}

test('AI 仅修改配置首尾空白不会取消测试或清除有效连接状态', async () => {
  const ui = aiSettingsContext();
  const pending = ui.nodes.get('aiTestBtn').click();
  for (const id of ['aiApiKey', 'aiApiUrl', 'aiModel']) {
    const input = ui.nodes.get(id);
    input.value = ' ' + input.value + ' ';
    input.input();
  }
  assert.equal(ui.calls[0].signal.aborted, false);
  assert.equal(ui.nodes.get('aiTestBtn').disabled, true);
  assert.equal(ui.nodes.get('aiTestResult').textContent, '测试中...');
  ui.calls[0].resolve('连接仍然有效');
  await pending;
  for (const id of ['aiApiKey', 'aiApiUrl', 'aiModel']) {
    const input = ui.nodes.get(id);
    input.value = input.value.trim();
    input.input();
  }
  assert.equal(ui.context.localStorage.getItem('ai_enabled'), 'true');
  assert.equal(ui.nodes.get('aiTestResult').textContent, '连接成功：连接仍然有效');
  assert.equal(ui.nodes.get('aiDisconnectBtn').style.display, '');
  assert.equal(ui.nodes.get('aiTestBtn').disabled, false);
});

test('启动修复从共享词表读取中文阶段名，支持计数和资源字节进度', () => {
  const context = createContext();
  const nodes = new Map(['launchRepairTitle', 'launchRepairSubtitle', 'launchRepairPercent', 'launchRepairBar', 'launchRepairDetail']
    .map(id => [id, { textContent: '', style: {}, classList: { remove() {} } }]));
  Object.assign(context, {
    window: {}, launchRepairModalTimer: null,
    document: { getElementById: id => nodes.get(id) },
    ensureLaunchRepairModal: () => ({ classList: { remove() {} } }),
  });
  const utils = fs.readFileSync(path.join(__dirname, '..', 'js/utils.js'), 'utf8');
  const labels = utils.match(/^const STAGE_LABELS = \{[\s\S]*?^\};/m);
  assert.ok(labels);
  vm.runInContext(labels[0], context, { filename: 'js/utils.js' });
  assert.equal(context.window.STAGE_LABELS, undefined);
  loadFunctions(context, 'js/utils.js', ['formatProgressSize', 'formatStageProgress']);
  loadFunctions(context, 'js/pages/home.js', ['updateLaunchRepairModal']);
  context.updateLaunchRepairModal('测试实例', { stage: 'libraries', current: 1, total: 10 });
  assert.equal(nodes.get('launchRepairDetail').textContent, '依赖库 1/10');
  assert.equal(nodes.get('launchRepairPercent').textContent, '10%');
  assert.equal(nodes.get('launchRepairBar').style.width, '10%');
  context.updateLaunchRepairModal('测试实例', { stage: 'assets', current: 1048576, total: 2097152 });
  assert.equal(nodes.get('launchRepairDetail').textContent, '资源文件 1.0MB / 2.0MB');
  context.updateLaunchRepairModal('测试实例', { stage: 'future-stage' });
  assert.equal(nodes.get('launchRepairDetail').textContent, 'future-stage');
});

test('连续收到启动收尾事件只保留最新关闭计时器，重新修复时取消它', () => {
  const context = createContext();
  const timers = new Map();
  let next = 0;
  const modal = recoveryUiNode();
  Object.assign(context, {
    launchRepairModalTimer: null,
    ensureLaunchRepairModal: () => modal,
    document: { getElementById: id => id === 'launchRepairModal' ? modal : null },
    STAGE_LABELS: { assets: '资源文件' },
    setTimeout: callback => { const id = ++next; timers.set(id, callback); return id; },
    clearTimeout: id => { timers.delete(id); },
  });
  loadFunctions(context, 'js/pages/home.js', ['updateLaunchRepairModal', 'finishLaunchRepairModal']);
  context.finishLaunchRepairModal(true, '等待游戏窗口');
  context.finishLaunchRepairModal(true, '已出现窗口');
  assert.deepEqual(Array.from(timers.keys()), [2]);
  context.updateLaunchRepairModal('新实例', { stage: 'assets' });
  assert.equal(timers.size, 0);
  assert.equal(modal.classList.contains('hidden'), false);
});

test('Mod 和整合包后端生成的全部备用图标地址均符合实际 img-src 策略', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/modpack.js', ['handleModpackIconError']);
  const config = JSON.parse(fs.readFileSync(path.join(__dirname, '..', 'src-tauri/tauri.conf.json'), 'utf8'));
  const imageSources = config.app.security.csp.split(';').map(value => value.trim())
    .find(value => value.startsWith('img-src ')).split(/\s+/).slice(1);
  for (const relativePath of ['src-tauri/src/mod_manager.rs', 'src-tauri/src/modpack_search.rs']) {
    const backend = fs.readFileSync(path.join(__dirname, '..', relativePath), 'utf8');
    const factory = backend.match(/fn push_curseforge_icon_urls\([\s\S]*?^}/m);
    assert.ok(factory);
    const hosts = [...factory[0].matchAll(/"([\w.-]+\.forgecdn\.net)"/g)].map(match => match[1]);
    assert.equal(hosts.length, 3);
    const urls = hosts.map(host => 'https://' + host + '/avatars/test.png');
    const image = { src: urls[0], dataset: { iconIndex: '0', iconUrls: JSON.stringify(urls) } };
    for (let index = 0; index < urls.length; index++) {
      assert.equal(image.src, urls[index]);
      assert.ok(imageSources.includes(new URL(image.src).origin), relativePath + ' 的图标候选被 CSP 拒绝：' + image.src);
      if (index + 1 < urls.length) context.handleModpackIconError(image);
    }
    assert.equal(imageSources.includes('https:'), false);
    assert.equal(imageSources.includes('*'), false);
  }
});

test('AI 崩溃日志发送前脱敏令牌、服务器地址和 Windows 用户路径', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/home.js', ['sanitizeCrashLog']);
  const source = 'Authorization: Bearer abc.def\naccess_token=secret-token\nserverAddress=192.168.1.5:25565\nC:\\Users\\Alice\\AppData\\Roaming\\.minecraft\\logs\\latest.log';
  const sanitized = context.sanitizeCrashLog(source);
  assert.doesNotMatch(sanitized, /abc\.def|secret-token|192\.168\.1\.5|Alice/);
  assert.match(sanitized, /\[已脱敏\]|\[服务器地址\]|\[用户路径\]/);
});

test('AI 崩溃日志对逗号分隔和引号包裹的令牌参数脱敏', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/home.js', ['sanitizeCrashLog']);
  const sanitized = context.sanitizeCrashLog([
    '[--accessToken, fixture-access, --version, 1.21.1]',
    '["--refreshToken", "fixture-refresh", "--demo"]',
    "['--clientToken', 'fixture-client']",
  ].join('\n'));
  assert.doesNotMatch(sanitized, /fixture-/);
  assert.equal((sanitized.match(/\[已脱敏\]/g) || []).length, 3);
  assert.match(sanitized, /--version, 1.21.1/);
});

test('AI 崩溃日志移除多种 IPv6 写法和无横线 UUID，同时保留时间戳', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/home.js', ['sanitizeCrashLog']);
  const input = [
    '[12:25:03] 玩家连接 [fe80::ade0%eth0]:25565',
    '连接目的地 2001:db8::8. 下一个地址 ::ffff:192.0.2.1',
    '连接目的地 2001:db8:1234:5678:afff:eeff:ffff:1',
    'UUID 5a5b5c5d01004aaa99887b7c7d7e7f80',
  ].join('\n');
  assert.equal(context.sanitizeCrashLog(input), [
    '[12:25:03] 玩家连接 [服务器地址]',
    '连接目的地 [服务器地址]. 下一个地址 [服务器地址]',
    '连接目的地 [服务器地址]',
    'UUID [UUID]',
  ].join('\n'));
});

test('在线 Mod 下载任务切换类别后不能更新新类别按钮', () => {
  const context = createContext();
  const button = { dataset: { project: 'same-project' }, textContent: '下载', disabled: false,
    classList: { toggle() {} } };
  Object.assign(context, {
    currentOnlineCategory: 'resourcepack',
    currentDetailInstance: '实例',
    currentDetailInfo: {},
    document: { querySelectorAll: () => [button] },
    isCurrentDetailContext: () => true,
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['updateOnlineModDownloadButtons']);
  context.updateOnlineModDownloadButtons({ gameDir: 'game', instanceName: '实例', projectType: 'mod', projectId: 'same-project' }, '失败');
  assert.equal(button.textContent, '下载');
  context.currentOnlineCategory = 'mod';
  context.updateOnlineModDownloadButtons({ gameDir: 'game', instanceName: '实例', projectType: 'mod', projectId: 'same-project' }, '取消');
  assert.equal(button.textContent, '取消');
});

test('Fabric Loader 升级后已展示的在线卡片使用新版本发起请求', async () => {
  const context = createContext();
  const opens = [];
  const button = recoveryUiNode({ project: 'example' });
  const list = { querySelectorAll: selector => selector === '.online-mod-dl-btn' ? [button] : [] };
  Object.assign(context, {
    currentDetailInstance: '实例', currentDetailInfo: { mc_version: '1.21.1', loader_type: 'fabric',
      loader_version: '0.15.0', instanceIdentity: 'original' },
    instanceDetailContextSeq: 1, currentOnlineCategory: 'mod', activeOnlineModDownloads: new Map(),
    document: { getElementById: () => list }, escapeHtml: String,
    formatDownloads: String, getSourceInfo: () => ({}),
    showOnlineModVersionModal: async (_, request) => { opens.push(request.instanceInfo.loader_version); return null; },
  });
  context.localStorage.setItem('gameDir', 'game');
  loadFunctions(context, 'js/pages/instance-detail.js', ['isCurrentDetailContext', 'onlineModDownloadKey',
    'isOnlineModOperationContextCurrent', 'getActiveOnlineModDownload', 'renderOnlineResults']);
  context.renderOnlineResults([{ project_id: 'example', title: 'Mod' }], '');
  context.currentDetailInfo.loader_version = '0.16.0';
  await button.handlers.get('click')({ stopPropagation() {}, preventDefault() {} });
  assert.deepEqual(opens, ['0.16.0']);
  context.currentDetailInfo.instanceIdentity = 'replacement';
  await button.handlers.get('click')({ stopPropagation() {}, preventDefault() {} });
  assert.deepEqual(opens, ['0.16.0']);
});

test('在线 Mod 等待事件注册时 Loader 改变会恢复原按钮', async () => {
  const context = createContext();
  const binding = deferred();
  const reachedListener = deferred();
  let cleanupCount = 0;
  const button = { dataset: { project: 'example' }, textContent: '下载', disabled: false,
    addEventListener: (_, handler) => { button.click = handler; } };
  const list = { querySelectorAll: selector => selector === '.online-mod-dl-btn' ? [button] : [] };
  Object.assign(context, {
    currentDetailInstance: '实例', currentDetailInfo: { mc_version: '1.21.1', loader_type: 'fabric', loader_version: '0.15.0', instanceIdentity: 'old-instance' },
    instanceDetailContextSeq: 1, currentOnlineCategory: 'mod', activeOnlineModDownloads: new Map(),
    document: { getElementById: () => list }, escapeHtml: String,
    formatDownloads: String, getSourceInfo: () => ({}),
    showOnlineModVersionModal: async () => ({ version_id: 'file' }),
    resolveModOperationJavaPath: async () => null,
    waitForTauri: async () => ({
      event: { listen: () => { reachedListener.resolve(); return binding.promise; } },
      core: { invoke: () => assert.fail('Loader 已更改，不能提交旧版本下载') },
    }),
  });
  context.localStorage.setItem('gameDir', 'game');
  loadFunctions(context, 'js/pages/instance-detail.js', ['isCurrentDetailContext', 'onlineModDownloadKey',
    'isOnlineModOperationContextCurrent', 'getActiveOnlineModDownload', 'renderOnlineResults']);
  context.renderOnlineResults([{ project_id: 'example', title: 'Mod' }], '');
  const pending = button.click({ stopPropagation() {}, preventDefault() {} });
  await reachedListener.promise;
  assert.equal(button.disabled, true);
  context.currentDetailInfo.loader_version = '0.16.0';
  binding.resolve(() => cleanupCount++);
  await pending;
  assert.equal(cleanupCount, 1);
  assert.equal(button.disabled, false);
  assert.equal(button.textContent, '下载');
});

for (const kind of ['cancelled', 'rollback-failed']) {
  test(`在线 Mod 取消后的结构化终态 ${kind} 准确决定提示和失败历史`, async () => {
    const context = createContext();
    const downloading = deferred();
    const response = deferred();
    const failureReports = [];
    const button = recoveryUiNode({ project: 'example', title: '测试 Mod' });
    button.textContent = '下载';
    const list = { querySelectorAll: selector => selector === '.online-mod-dl-btn' ? [button] : [] };
    Object.assign(context, {
      currentDetailInstance: '测试实例', currentDetailInfo: { mc_version: '1.21.1', loader_type: 'fabric', instanceIdentity: 'test-instance' },
      instanceDetailContextSeq: 1, currentOnlineCategory: 'mod', activeOnlineModDownloads: new Map(),
      document: { getElementById: () => list, querySelectorAll: () => [button] },
      escapeHtml: String, formatDownloads: String, getSourceInfo: () => ({}), console: { warn() {} },
      showOnlineModVersionModal: async () => ({ version_id: 'file' }),
      resolveModOperationJavaPath: async () => 'selected-java21',
      reportDownloadFailure: (...args) => failureReports.push(args),
      waitForTauri: async () => ({
        event: { listen: async () => () => {} },
        core: { invoke: async (command, args) => {
          if (command === 'cancel_modpack_install') return;
          assert.equal(command, 'download_online_mod');
          assert.equal(args.javaPath, 'selected-java21');
          downloading.resolve();
          return response.promise;
        } },
      }),
    });
    context.localStorage.setItem('gameDir', 'game');
    loadFunctions(context, 'js/pages/instance-detail.js', ['isCurrentDetailContext', 'onlineModDownloadKey',
      'isOnlineModOperationContextCurrent', 'getActiveOnlineModDownload', 'updateOnlineModDownloadButtons', 'renderOnlineResults']);
    context.renderOnlineResults([{ project_id: 'example', title: '测试 Mod' }], '');
    const click = () => button.handlers.get('click')({ stopPropagation() {}, preventDefault() {} });
    const pending = click();
    await downloading.promise;
    await click();
    assert.equal(button.textContent, '取消中...');
    response.reject({ kind, message: kind === 'cancelled' ? '已取消下载' : '用户取消后回滚失败' });
    await pending;
    assert.equal(button.textContent, kind === 'cancelled' ? '已取消' : '失败');
    assert.equal(context.activeOnlineModDownloads.size, 0);
    assert.equal(failureReports.length, kind === 'cancelled' ? 0 : 1);
    if (kind === 'rollback-failed') assert.match(failureReports[0][2].message, /回滚失败/);
  });
}

test('整合包预检只列出勾选的冲突文件，切换 ZIP 后按原选择导出', async () => {
  const context = createContext();
  const ids = ['modpackExportModal', 'modpackExportItems', 'modpackExportSummary', 'modpackExportStart',
    'modpackExportClose', 'modpackExportCancel', 'modpackExportName', 'modpackExportVersion',
    'modpackExportPreviewWarning',
    'modpackExportFormatWarning', 'modpackExportFormatWarningText', 'modpackExportFormatWarningPaths',
    'modpackExportSwitchToZip', 'modpackExportDefault', 'modpackExportAll'];
  const nodes = new Map(ids.map(id => [id, recoveryUiNode()]));
  const modal = nodes.get('modpackExportModal');
  const list = nodes.get('modpackExportItems');
  const warning = nodes.get('modpackExportFormatWarning');
  const main = { path: 'mods', label: '模组', defaultChecked: true, mrpackBlockedPaths: ['mods/来源受限.jar'] };
  const optional = { path: 'extra', label: '可选项', defaultChecked: false, mrpackBlockedPaths: ['extra/另一文件.jar'] };
  const boxes = [main, optional].map(item =>
    Object.assign(recoveryUiNode(), { value: item.path, checked: item.defaultChecked }));
  list.querySelectorAll = selector => selector.endsWith(':checked') ? boxes.filter(input => input.checked) : boxes;
  let format = 'modrinth';
  const cards = ['modrinth', 'curseforge'].map(value => {
    const input = { value, get checked() { return format === value; }, set checked(checked) { if (checked) format = value; },
      focus() {} };
    return Object.assign(recoveryUiNode(), { querySelector: () => input });
  });
  modal.querySelectorAll = () => cards;
  modal.querySelector = selector => selector.includes(':checked')
    ? cards.map(card => card.querySelector()).find(input => input.checked) : nodes.get(selector.slice(1));
  modal.remove = () => nodes.delete('modpackExportModal');
  let scan;
  let previewArgs;
  let exportArgs;
  Object.assign(context, {
    currentDetailInstance: '测试实例', currentDetailInfo: { name: '测试实例', instanceIdentity: 'export-instance' },
    modpackExportTasks: new Map(), activeModpackExportTaskKeys: new Map(),
    ensureModpackExportModal: () => modal, ensureModpackExportProgressListener: async () => {},
    document: { getElementById: id => nodes.get(id) || null }, setTimeout: callback => { scan = callback; },
    escapeHtml: String, formatFileSize: String, showToast() {},
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      if (command === 'get_modpack_export_items') {
        previewArgs = args;
        return { items: [main, optional], warnings: ['光影目录暂时无法导出'] };
      }
      assert.equal(command, 'export_modpack');
      exportArgs = args;
      return { path: '测试.zip' };
    } } }),
  });
  context.localStorage.setItem('gameDir', '游戏目录');
  loadFunctions(context, 'js/pages/instance-detail.js', ['isCurrentDetailContext', 'modpackExportTaskKey',
    'isModpackExportTaskActive', 'releaseModpackExportTask', 'finishModpackExportTask', 'getModpackExportTask',
    'cleanModpackArchiveName', 'renderModpackExportTaskState', 'showModpackExportModal']);
  context.showModpackExportModal();
  assert.equal(modal.open, true);
  assert.equal(context.openAppModals.has(modal), true);
  await scan();
  assert.equal(previewArgs.expectedInstanceIdentity, 'export-instance');
  assert.equal(nodes.get('modpackExportPreviewWarning').hidden, false);
  assert.equal(nodes.get('modpackExportPreviewWarning').textContent, '光影目录暂时无法导出');
  assert.equal(warning.hidden, false);
  assert.equal(nodes.get('modpackExportFormatWarningPaths').textContent, main.mrpackBlockedPaths[0]);
  assert.equal(nodes.get('modpackExportStart').disabled, false, '可继续在线核对来源');
  boxes[0].checked = false;
  boxes[0].handlers.get('change')();
  assert.equal(warning.hidden, true);
  boxes[1].checked = true;
  boxes[1].handlers.get('change')();
  assert.equal(nodes.get('modpackExportFormatWarningPaths').textContent, optional.mrpackBlockedPaths[0]);
  nodes.get('modpackExportSwitchToZip').onclick();
  assert.equal(format, 'curseforge');
  assert.equal(warning.hidden, true);
  assert.equal(nodes.get('modpackExportSummary').textContent, '已选 1/2');
  await nodes.get('modpackExportStart').onclick();
  assert.equal(exportArgs.format, 'curseforge');
  assert.equal(exportArgs.expectedInstanceIdentity, previewArgs.expectedInstanceIdentity);
  assert.deepEqual(Array.from(exportArgs.includePaths), ['extra']);
  assert.equal(modal.open, false);
  assert.equal(context.openAppModals.has(modal), false);
});

test('实例参数与 Mod 批量更新使用原生模态层，准备阶段可返回且提交阶段拒绝 Escape', () => {
  const context = createContext();
  const body = recoveryUiNode();
  Object.assign(context, {
    document: { body, createElement: tag => { assert.equal(tag, 'dialog'); return recoveryUiNode(); } },
    instanceSettingsModal: null, modBulkUpdateModal: null, instanceSettingsContext: null,
    instanceJvmPresetDraft: null, currentDetailInstance: '实例', currentDetailInfo: { instanceIdentity: 'id' },
    instanceDetailContextSeq: 1, loadInstanceSettings() {}, refreshModRollbackRecords() {},
    refreshOldModBackups() {}, switchModBulkTab() {}, renderModBulkUpdateChoices() {},
    updateInstanceJavaPathState() {}, saveInstanceSettings() {}, resetInstanceSettings() {},
    runSelectedModUpdates() {}, deleteOldModBackups() {}, rollbackModUpdates() {},
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['closeInstanceSettingsModal', 'ensureInstanceSettingsModal',
    'showInstanceSettingsModal', 'ensureModBulkUpdateModal', 'showModBulkUpdateModal',
    'isCurrentDetailContext', 'isModBulkInstanceCurrent']);
  context.showInstanceSettingsModal();
  const settings = context.instanceSettingsModal;
  settings.remove = () => {};
  assert.equal(settings.open, true);
  const hint = { closest: () => settings };
  context.reportInstanceDialogIssue(hint, '内存分配无效');
  assert.equal(hint.textContent, '内存分配无效');
  settings.handlers.get('cancel')({ preventDefault() {} });
  assert.equal(settings.open, false);
  assert.equal(context.openAppModals.size, 0);
  context.showModBulkUpdateModal();
  const bulk = context.modBulkUpdateModal;
  assert.equal(bulk.open, true);
  bulk.dataset.running = 'true';
  const session = bulk.dataset.session;
  bulk.handlers.get('cancel')({ preventDefault() {} });
  assert.equal(bulk.open, false);
  context.showModBulkUpdateModal();
  assert.equal(bulk.open, true);
  assert.equal(bulk.dataset.session, session);
  bulk.dataset.committing = 'true';
  bulk.handlers.get('cancel')({ preventDefault() {} });
  assert.equal(bulk.open, true);
  bulk.dataset.running = 'false';
  bulk.dataset.committing = 'false';
  bulk.handlers.get('cancel')({ preventDefault() {} });
  assert.equal(bulk.open, false);
  assert.equal(context.openAppModals.size, 0);
});

test('实例内存拒绝小数等无效值，保存数字控件实际解析的整数，留空恢复全局值', () => {
  const context = createContext();
  const mem = {
    value: '1024.5', validity: { badInput: false },
    get valueAsNumber() { return this.value ? Number(this.value) : NaN; },
  };
  const warnings = [];
  const writes = [];
  Object.assign(context, {
    document: { getElementById: id => ({ instanceMemInput: mem, memValue: { max: 8192 } }[id] || null) },
    getCurrentInstanceSettingsContext: () => ({ instanceName: '测试实例', gameDir: '游戏目录' }),
    instanceJvmPresetDraft: 'global', updateInstanceSettingsSummary() {},
    writeInstanceSetting: (...args) => { if (args[0] === 'mem') writes.push(args[3]); },
    showToast: text => warnings.push(text),
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['saveInstanceSettings']);
  context.saveInstanceSettings();
  mem.value = '';
  mem.validity.badInput = true;
  context.saveInstanceSettings();
  assert.equal(warnings.length, 2);
  assert.deepEqual(writes, []);
  mem.validity.badInput = false;
  mem.value = '2e3';
  context.saveInstanceSettings();
  mem.value = '';
  context.saveInstanceSettings();
  assert.deepEqual(writes, ['2000', null]);
});

test('实例只保存探测成功的 Java 路径，切换后丢弃旧探测结果', async () => {
  const context = createContext();
  const nodes = new Map(['instanceJavaMode', 'instanceJavaPathInput', 'instanceSettingsSave']
    .map(id => [id, recoveryUiNode()]));
  nodes.get('instanceJavaMode').value = 'manual';
  const input = nodes.get('instanceJavaPathInput');
  const warnings = [];
  const writes = [];
  const origin = { instanceName: '测试实例', gameDir: '目录', sequence: 1 };
  const probeStarted = deferred();
  const delayedProbe = deferred();
  Object.assign(context, {
    document: { getElementById: id => nodes.get(id) || null },
    instanceSettingsContext: origin, instanceDetailContextSeq: 1, instanceJvmPresetDraft: 'global',
    getCurrentInstanceSettingsContext: () => context.instanceSettingsContext,
    isCurrentDetailContext: () => true, updateInstanceSettingsSummary() {},
    writeInstanceSetting: (kind, name, _, value) => { if (kind === 'javaPath') writes.push({ name, value }); },
    showToast: message => warnings.push(message), showConfirm: async () => true,
    waitForTauri: async () => ({ core: { invoke: async (command, { path }) => {
      assert.equal(command, 'probe_selected_java');
      if (path === '无法使用的路径') throw new Error('文件不存在');
      if (path === '稍后返回的 Java') { probeStarted.resolve(); return delayedProbe.promise; }
      return { path: '已验证的 java.exe', major: 21 };
    } } }),
  });
  loadFunctions(context, 'js/pages/instance-detail.js', ['saveInstanceSettings']);
  input.value = '无法使用的路径';
  await context.saveInstanceSettings();
  assert.deepEqual(writes, []);
  assert.match(warnings[0], /文件不存在/);
  assert.equal(nodes.get('instanceSettingsSave').disabled, false);
  input.value = '可使用的路径';
  await context.saveInstanceSettings();
  assert.deepEqual(writes, [{ name: '测试实例', value: '已验证的 java.exe' }]);
  input.value = '稍后返回的 Java';
  const pending = context.saveInstanceSettings();
  await probeStarted.promise;
  context.instanceDetailContextSeq++;
  context.instanceSettingsContext = { ...origin, sequence: 2, instanceName: '另一实例' };
  delayedProbe.resolve({ path: '过期路径', major: 21 });
  await pending;
  assert.equal(writes.length, 1);
});

test('Mod 分析没有兼容性问题时也显示无法读取或缓存的诊断', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/instance-detail.js', ['formatAnalyzeIssues', 'formatInstanceAnalyzeResult']);
  const result = context.formatInstanceAnalyzeResult({
    issueCount: 0, warnings: [{ file: '测试.jar', message: '无权限访问' }],
  });
  assert.match(result, /测试\.jar.*无权限访问/);
});

test('下载页没有选择游戏目录时禁止继续创建实例', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/download.js', ['hasSelectedGameDirectory']);
  assert.equal(context.hasSelectedGameDirectory(''), false);
  assert.equal(context.hasSelectedGameDirectory('   '), false);
  assert.equal(context.hasSelectedGameDirectory('C:\\Games\\.minecraft'), true);
});

test('关于页较新的更新日志请求覆盖较旧响应', async () => {
  const context = createContext();
  const list = { innerHTML: '' };
  const requests = [deferred(), deferred()];
  let requestIndex = 0;
  Object.assign(context, {
    document: { querySelector: () => list },
    aboutChangelogLastAttempt: 0,
    aboutChangelogRequestSeq: 0,
    waitForTauri: async () => ({ core: { invoke: async () => requests[requestIndex++].promise } }),
    normalizeAboutChangelog: value => value,
    renderAboutLogItem: item => item,
  });
  loadFunctions(context, 'js/pages/about.js', ['loadAboutChangelog']);
  const oldRequest = context.loadAboutChangelog(true);
  const newRequest = context.loadAboutChangelog(true);
  requests[1].resolve(['新日志']);
  await newRequest;
  requests[0].resolve(['旧日志']);
  await oldRequest;
  assert.equal(list.innerHTML, '新日志');
});

test('关于页有标题的更新条目仍保留所属版本', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/about.js', ['normalizeAboutChangelog', 'stringValue', 'renderAboutLogItem']);
  loadFunctions(context, 'js/utils.js', ['escapeHtml']);
  const items = context.normalizeAboutChangelog({ items: [
    { version: '1.2.9', title: '启动修复', desc: '启动时复用本地文件' },
    { version: '1.2.8', title: '启动修复', desc: '旧版修复' },
    { version: '1.2.7' },
    '旧更新记录',
  ] });
  assert.deepEqual(Array.from(items, item => item.version), ['1.2.9', '1.2.8', '1.2.7', undefined]);
  const markup = items.map(context.renderAboutLogItem).join('');
  assert.match(markup, />1\.2\.9 · 启动修复</);
  assert.match(markup, />1\.2\.8 · 启动修复</);
  assert.match(markup, />1\.2\.7</);
  assert.match(markup, />旧更新记录</);
});

test('安装错误隐藏请求头、JSON 令牌、命令行令牌及本机路径，保留错误原因', () => {
  const context = createContext();
  loadFunctions(context, 'js/utils.js', ['sanitizeUiError']);
  const source = [
    '下载失败 (HTTP 403)',
    'Authorization: Bearer secret-auth',
    'Proxy-Authorization: Basic secret-basic',
    '{"access_token":"secret-access","refresh_token": "secret-refresh"}',
    "--clientToken 'secret-client' --session secret-session",
    'https://user:password@example.invalid/file.zip?token=secret-url',
    '"C:\\Users\\Alice Smith\\Downloads\\私人文件.zip"',
    '\\\\private-server\\share\\private.zip',
  ].join('\r\n');
  const sanitized = context.sanitizeUiError(new Error(source));
  assert.match(sanitized, /下载失败 \(HTTP 403\)/);
  assert.doesNotMatch(sanitized, /secret-|password|example\.invalid|Alice|私人文件|private-server|private\.zip|\$1/);
  assert.match(sanitized, /\[已脱敏\]/);
  assert.match(sanitized, /\[本地路径\]/);
  assert.doesNotMatch(sanitized, /\r/);
});

test('安装错误保留普通中文说明，为空时回退并限制超长信息', () => {
  const context = createContext();
  loadFunctions(context, 'js/utils.js', ['sanitizeUiError']);
  assert.equal(context.sanitizeUiError({ message: '  磁盘空间不足，请清理后重试  ' }), '磁盘空间不足，请清理后重试');
  assert.equal(context.sanitizeUiError(null), '未知错误');
  assert.equal(context.sanitizeUiError(''), '未知错误');
  assert.equal(context.sanitizeUiError('下载失败'.repeat(300)).length, 801);
});

test('AI 崩溃日志脱敏 JSON、带引号的启动参数及 Basic 请求头', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/home.js', ['sanitizeCrashLog']);
  const source = [
    '{"access_token":"secret-access","refresh_token": "secret-refresh","session":"secret-session"}',
    "{'clientToken': 'secret-client', 'auth_session': 'secret-auth'}",
    '"Authorization": "Basic secret-header"',
    'Proxy-Authorization: Basic secret-proxy',
    '--accessToken "secret-cli" --refreshToken=\'secret-cli-refresh\'',
    '--clientToken="secret-cli-client" --authSession secret-cli-session',
    JSON.stringify({ access_token: 'secret-escaped"remaining-secret' }),
    '真正的崩溃原因：缺少依赖组件',
  ].join('\r\n');
  const sanitized = context.sanitizeCrashLog(source);
  assert.doesNotMatch(sanitized, /secret|remaining|\r/);
  assert.match(sanitized, /\[已脱敏\]/);
  assert.match(sanitized, /真正的崩溃原因：缺少依赖组件/);
});

test('AI 崩溃日志保留长诊断上下文并继续使用六万字符上限', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/home.js', ['sanitizeCrashLog']);
  const log = '诊断上下文'.repeat(400) + '\n最终原因';
  assert.equal(context.sanitizeCrashLog(log), log);
  assert.equal(context.sanitizeCrashLog('甲'.repeat(60001)), '甲'.repeat(60000) + '\n[日志已截断]');
});

for (const cachedMajor of [8, 21]) {
  for (const cached64Bit of [false, true]) {
    test('自动 Java 不执行历史缓存路径，主版本 ' + cachedMajor + '，64位 ' + cached64Bit, async () => {
      const context = createContext();
      const cachedPath = 'cached-java';
      const scannedPath = 'scanned-java8';
      const commands = [];
      context.localStorage.setItem('javaSearchResults', JSON.stringify([{ major: cachedMajor, path: cachedPath, is_64_bit: cached64Bit }]));
      loadFunctions(context, 'js/pages/home.js', ['findInstalledJava']);
      const tauri = { core: { invoke: async (command, args) => {
        commands.push(command);
        assert.equal(command, 'find_automatic_java');
        assert.equal(args.gameDir, 'game');
        assert.equal(args.expectedMajor, 8);
        assert.equal(args.candidatePaths, undefined);
        return { major: 8, path: scannedPath, is_64_bit: true };
      } } };
      const selected = await context.findInstalledJava(tauri, 8, 'game');
      assert.equal(selected.path, scannedPath);
      assert.equal(selected.is_64_bit, true);
      assert.deepEqual(commands, ['find_automatic_java']);
    });
  }
}

test('自动 Java 查找只请求目标主版本并保留其他版本及并发写入的缓存', async () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/home.js', ['findInstalledJava']);
  const java17 = { major: 17, path: 'java17', is_64_bit: true };
  const java21 = { major: 21, path: 'java21', is_64_bit: true };
  const java8 = { major: 8, path: 'java8', is_64_bit: true };
  context.localStorage.setItem('gameDir', 'game');
  context.saveCachedJavaList([java17]);
  const tauri = { core: { invoke: async (command, args) => {
    assert.equal(command, 'find_automatic_java', '自动查找不能调用完整扫描命令');
    assert.equal(args.gameDir, 'game');
    assert.equal(args.expectedMajor, 8);
    context.saveCachedJavaList([java17, java21, java8]);
    return java8;
  } } };
  assert.equal((await context.findInstalledJava(tauri, 8, 'game')).path, 'java8');
  assert.deepEqual(JSON.parse(JSON.stringify(context.getCachedJavaList())), [java8, java17, java21]);
});

test('主动深扫发现的候选在用户点选前不被选作运行时', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/settings.js', ['selectJavaSearchPath']);
  const candidate = { major: 8, path: 'deep-scan', is_64_bit: true, requires_confirmation: true };
  for (const mode of ['auto', 'manual']) {
    context.localStorage.setItem('javaMode', mode);
    assert.equal(context.selectJavaSearchPath([candidate], 8, false, '', mode), '');
    assert.equal(context.localStorage.getItem('selectedJavaPath'), null);
  }
});

for (const result of [
  null,
  { major: 8, path: 'x86', is_64_bit: false },
  { major: 8, path: 'unknown' },
  { major: 21, path: 'java21', is_64_bit: true },
  { major: 8, path: '', is_64_bit: true },
  { major: 8, path: 'deep-scan', is_64_bit: true, requires_confirmation: true },
]) {
  test(`自动 Java 查找拒绝空结果或不匹配结果 ${JSON.stringify(result)}`, async () => {
    const context = createContext();
    const previous = JSON.stringify([{ major: 17, path: 'java17', is_64_bit: true }]);
    context.localStorage.setItem('javaSearchResults', previous);
    loadFunctions(context, 'js/pages/home.js', ['findInstalledJava']);
    const tauri = { core: { invoke: async (command, args) => {
      assert.equal(command, 'find_automatic_java');
      assert.equal(args.expectedMajor, 8);
      return result;
    } } };
    if (result === null) assert.equal(await context.findInstalledJava(tauri, 8, 'game'), null);
    else await assert.rejects(context.findInstalledJava(tauri, 8, 'game'), /未验证或不匹配的 Java/);
    assert.equal(context.localStorage.getItem('javaSearchResults'), previous);
  });
}

test('Java 自动推荐只选确认64位结果，手动查找仍可选择32位', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/settings.js', ['selectJavaSearchPath']);
  const javas = [{ major: 8, path: 'x86', is_64_bit: false }, { major: 8, path: 'x64', is_64_bit: true }];
  assert.equal(context.selectJavaSearchPath(javas, 8, false, '', 'auto'), 'x64');
  assert.equal(context.selectJavaSearchPath(javas, 21, false, 'x64', 'auto'), '');
  assert.equal(context.selectJavaSearchPath(javas.slice(0, 1), 8, false, '', 'auto'), '');
  assert.equal(context.localStorage.getItem('selectedJavaPath'), null);
  context.localStorage.setItem('javaMode', 'manual');
  assert.equal(context.selectJavaSearchPath(javas, 8, false, '', 'manual'), 'x86');
});

async function javaDownloadPollingContext() {
  const state = launchCredentialsContext();
  const { context, eventListeners } = state;
  loadFunctions(context, 'js/pages/home.js', ['findInstalledJava']);
  const tauri = await context.waitForTauri();
  const invoke = tauri.core.invoke;
  const timers = new Map();
  const intervals = new Map();
  const commands = [];
  const statusResponses = [];
  const finishes = [];
  let actualMajor = 17;
  let actual64Bit = true;
  const managedPath = 'validated-managed-runtime';
  let timerId = 0;
  tauri.core.invoke = async (command, args) => {
    commands.push({ command, args });
    if (command === 'find_automatic_java') return null;
    if (command === 'download_java') return 'downloading';
    if (command === 'probe_managed_java') {
      if (statusResponses.length) return statusResponses.shift();
      return args.major === actualMajor && actual64Bit ? managedPath : null;
    }
    if (command === 'cancel_java_download') return;
    return invoke(command, args);
  };
  Object.assign(context, {
    showJavaDownloadModal: () => ({ id: context.createUiTaskId('java-download') }), settleJavaDownloadUiTask() {}, enableJavaDownloadCancel() {},
    finishJavaDownloadModal: (success, message) => finishes.push({ success, message }),
    updateJavaDownloadModal() {}, normalizeInstanceGameDir: String,
    setTimeout(callback, delay) { const id = ++timerId; timers.set(id, { callback, delay }); return id; },
    clearTimeout: id => timers.delete(id),
    setInterval(callback) { const id = ++timerId; intervals.set(id, callback); return id; },
    clearInterval: id => intervals.delete(id),
  });
  const start = async () => {
    const pending = context.window.launchMinecraftInstance();
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(intervals.size, 1, '下载过程中应保留安装状态轮询');
    return { pending };
  };
  const poll = () => {
    assert.equal(intervals.size, 1);
    return [...intervals.values()][0]();
  };
  const fireWatchdog = (delay = 180000) => {
    const entry = [...timers].find(([, timer]) => timer.delay === delay);
    assert.ok(entry, '下载过程中应保留超时检查');
    timers.delete(entry[0]);
    return entry[1].callback();
  };
  const taskId = () => commands.findLast(item => item.command === 'download_java')?.args.taskId;
  const emit = (name, payload) => eventListeners.get(name)?.({ payload: { major: 21, gameDir: 'game', taskId: taskId(), ...payload } });
  return { ...state, commands, statusResponses, finishes, intervals, start, poll, fireWatchdog, emit, taskId, managedPath,
    setActualMajor: major => { actualMajor = major; }, setActual64Bit: value => { actual64Bit = value; } };
}

test('Java 缓存写入失败仍返回后端确认的运行时', async () => {
  const context = createContext();
  context.localStorage.setItem('gameDir', 'game');
  context.localStorage.setItem = () => { throw new Error('QuotaExceededError'); };
  const warnings = [];
  context.console = { warn: message => warnings.push(message) };
  const runtime = { major: 21, path: '已验证的 Java', is_64_bit: true };
  const tauri = { core: { invoke: async () => runtime } };
  loadFunctions(context, 'js/pages/home.js', ['findInstalledJava']);
  assert.equal(await context.findInstalledJava(tauri, 21, 'game'), runtime);
  assert.equal(warnings.length, 1);
});

test('Java 下载轮询拒绝目标目录中的旧主版本，仅正确版本安装后继续启动', async () => {
  const state = await javaDownloadPollingContext();
  const { pending } = await state.start();
  const lookups = state.commands.filter(item => item.command === 'find_automatic_java');
  assert.deepEqual(lookups.map(item => Boolean(item.args.deepScan)), [false, true]);
  assert.equal(lookups[1].args.searchId, lookups[0].args.searchId);
  assert.ok(state.commands.indexOf(lookups[1]) < state.commands.findIndex(item => item.command === 'download_java'));
  await state.poll();
  const probe = state.commands.find(item => item.command === 'probe_managed_java');
  assert.equal(probe.args.gameDir, 'game');
  assert.equal(probe.args.major, 21);
  assert.equal(probe.args.taskId, state.taskId());
  assert.equal(state.launches.length, 0);
  assert.deepEqual(state.finishes, []);
  assert.equal(state.intervals.size, 1);
  state.setActualMajor(21);
  await state.poll();
  await pending;
  assert.equal(state.launches.length, 1);
  assert.equal(state.launches[0].java_path, state.managedPath);
  assert.deepEqual(state.finishes.map(item => item.success), [true]);
  assert.equal(state.intervals.size, 0);
});

test('Java 下载轮询拒绝同主版本的32位残留，64位安装完成后才启动', async () => {
  const state = await javaDownloadPollingContext();
  state.setActualMajor(21);
  state.setActual64Bit(false);
  const { pending } = await state.start();
  await state.poll();
  assert.equal(state.launches.length, 0);
  assert.equal(state.intervals.size, 1);
  state.setActual64Bit(true);
  await state.poll();
  await pending;
  assert.equal(state.launches.length, 1);
  assert.deepEqual(state.finishes.map(item => item.success), [true]);
});

test('Java 超时查询晚于取消终态返回时，不会取消随后启动的新下载', async () => {
  const state = await javaDownloadPollingContext();
  const first = await state.start();
  const status = deferred();
  state.statusResponses.push(status.promise);
  const watchdog = state.fireWatchdog();
  state.emit('java-download-done', { cancelled: true });
  await first.pending;
  const second = await state.start();
  status.resolve(null);
  await watchdog;
  assert.equal(state.commands.filter(item => item.command === 'cancel_java_download').length, 0);
  assert.deepEqual(state.finishes.map(item => item.success), [false]);
  assert.equal(state.launches.length, 0);
  state.setActualMajor(21);
  await state.poll();
  await second.pending;
  assert.deepEqual(state.finishes.map(item => item.success), [false, true]);
  assert.equal(state.launches.length, 1);
});

for (const stage of ['waiting', 'downloading']) {
  test(`Java 超时查询期间收到 ${stage} 进度后不按旧超时取消`, async () => {
    const state = await javaDownloadPollingContext();
    const { pending } = await state.start();
    const status = deferred();
    state.statusResponses.push(status.promise);
    const watchdog = state.fireWatchdog();
    state.emit('java-download-progress', { stage });
    status.resolve(null);
    await watchdog;
    assert.equal(state.commands.filter(item => item.command === 'cancel_java_download').length, 0);
    assert.deepEqual(state.finishes, []);
    state.setActualMajor(21);
    await state.poll();
    await pending;
    assert.equal(state.launches.length, 1);
  });
}

test('Java 超时检查复用进行中的轮询，探测未结束时不会提前取消', async () => {
  const state = await javaDownloadPollingContext();
  const { pending } = await state.start();
  const status = deferred();
  state.statusResponses.push(status.promise);
  const polling = state.poll();
  const watchdog = state.fireWatchdog();
  assert.equal(state.commands.filter(item => item.command === 'probe_managed_java').length, 1);
  assert.equal(state.commands.filter(item => item.command === 'cancel_java_download').length, 0);
  status.resolve(state.managedPath);
  await Promise.all([polling, watchdog, pending]);
  assert.equal(state.commands.filter(item => item.command === 'cancel_java_download').length, 0);
  assert.deepEqual(state.finishes.map(item => item.success), [true]);
  assert.equal(state.launches.length, 1);
});

test('原生或 DOM 拖放结束时关闭悬停遮罩，保留有效接收后的短时反馈', async () => {
  const context = createContext();
  const overlay = recoveryUiNode();
  const pill = recoveryUiNode();
  const nodes = new Map([['modpackDropOverlay', overlay], ['modpackDropPill', pill]]);
  const handlers = new Map();
  const listeners = new Map();
  const timers = new Map();
  const imports = [];
  const warnings = [];
  const node = () => Object.assign(recoveryUiNode(), { setAttribute() {} });
  pill.setAttribute = () => {};
  const getNode = id => {
    if (!nodes.has(id)) nodes.set(id, node());
    return nodes.get(id);
  };
  Object.assign(context, {
    document: { getElementById: getNode, createElement: node, addEventListener: (event, cb) => handlers.set(event, cb) },
    waitForTauri: async () => ({
      event: { listen: async (event, cb) => { listeners.set(event, cb); return () => listeners.delete(event); } },
      core: { invoke: async (command, args) => {
        if (command === 'game_download_requires_account') return false;
        assert.equal(command, 'import_modpack');
        imports.push(args);
        return { stage: 'done' };
      } },
    }),
    setTimeout(callback, delay) { const id = {}; timers.set(id, { callback, delay }); return id; },
    clearTimeout: id => timers.delete(id),
    showToast: message => warnings.push(message),
    escapeHtml: String, acquireInstallEventName: () => true, releaseInstallEventName() {},
    createInstallCancelController: () => ({ settle() {}, markBackendReady() {} }), renderInstallTerminal() {},
  });
  forbidDownloadAccountAccess(context);
  loadFunctions(context, 'js/pages/modpack_drop.js', ['initModpackDrop']);
  await context.initModpackDrop();
  const fire = delay => {
    const entry = [...timers].find(([, timer]) => timer.delay === delay);
    assert.ok(entry, `缺少 ${delay} 毫秒计时器`);
    timers.delete(entry[0]);
    entry[1].callback();
  };

  listeners.get('modpack-drag-enter')();
  assert.equal(overlay.classList.contains('is-visible'), true);
  assert.equal(overlay.classList.contains('is-received'), false, '没有游戏目录的悬停不能伪装成已接收');
  listeners.get('modpack-drag-leave')();
  fire(220);
  fire(0);
  assert.equal(overlay.classList.contains('is-visible'), false);
  assert.equal(warnings.length, 0);

  context.localStorage.setItem('gameDir', 'C:/游戏');
  listeners.get('modpack-drag-enter')();
  const event = { dataTransfer: { types: ['Files'] }, preventDefault: () => { event.prevented = true; } };
  handlers.get('drop')(event);
  assert.equal(event.prevented, true);
  fire(0);
  fire(0);
  assert.equal(overlay.classList.contains('is-visible'), false);

  listeners.get('modpack-drop')({ payload: { path: 'C:/整合包.zip' } });
  listeners.get('modpack-drag-leave')();
  fire(220);
  assert.equal(overlay.classList.contains('is-received'), true);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(imports.length, 1);
  assert.equal(Object.hasOwn(imports[0], 'onlineAccountAccessToken'), false);
  assert.equal(Object.hasOwn(imports[0], 'onlineAccountUuid'), false);
  fire(900);
  assert.equal(overlay.classList.contains('is-visible'), false);
});

async function modpackDropWatchdogContext({ accountRequired = false } = {}) {
  const context = createContext();
  const listeners = new Map();
  const timers = new Map();
  const nodes = new Map();
  const commands = [];
  const released = [];
  const terminals = [];
  const statusResponses = [];
  const refreshed = [];
  const warnings = [];
  const closedDetails = [];
  let timerId = 0;
  let taskId = 0;
  const node = () => ({
    style: {}, dataset: {}, disabled: true, handlers: new Map(),
    classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    setAttribute() {}, querySelector: () => null, appendChild() {},
    addEventListener(event, handler) { this.handlers.set(event, handler); },
  });
  const getNode = id => {
    if (!nodes.has(id)) nodes.set(id, node());
    return nodes.get(id);
  };
  const tauri = {
    event: { listen: async (name, handler) => {
      listeners.set(name, handler);
      return () => { if (listeners.get(name) === handler) listeners.delete(name); };
    } },
    core: { invoke: async (command, args) => {
      commands.push({ command, args });
      if (command === 'game_download_requires_account') return accountRequired;
      if (command === 'import_modpack') return 'importing';
      if (command === 'cancel_modpack_install') return;
      assert.equal(command, 'is_install_task_running');
      assert.equal(args.fileName, 'first.zip');
      assert.equal(args.gameDir, 'C:\\Games');
      const response = statusResponses.shift();
      if (response instanceof Error) throw response;
      return response;
    } },
  };
  Object.assign(context, {
    document: { getElementById: getNode, addEventListener() {}, createElement: node },
    waitForTauri: async () => tauri,
    setTimeout(callback, delay) { const id = ++timerId; timers.set(id, { callback, delay }); return id; },
    clearTimeout: id => timers.delete(id),
    console: { warn() {}, error: error => assert.fail(String(error)) },
    escapeHtml: String, acquireInstallEventName: () => true,
    releaseInstallEventName: name => released.push(name), createUiTaskId: () => `drop-${++taskId}`,
    renderInstallProgress() {}, renderInstallTerminal: value => terminals.push(value),
    reportDownloadFailure() {},
    closeDownloadDetail: id => closedDetails.push(id),
    loadInstalledVersions(options) { refreshed.push(options); },
    showToast: message => warnings.push(message),
  });
  context.localStorage.setItem('gameDir', 'C:\\Games');
  loadFunctions(context, 'js/utils.js', ['createInstallCancelController', 'sanitizeUiError']);
  if (!accountRequired) forbidDownloadAccountAccess(context);
  loadFunctions(context, 'js/pages/modpack_drop.js', ['initModpackDrop']);
  await context.initModpackDrop();
  const flush = () => new Promise(resolve => setImmediate(resolve));
  const drop = async path => { listeners.get('modpack-drop')({ payload: { path } }); await flush(); };
  await drop('C:\\Packs\\first.zip');
  await drop('C:\\Packs\\second.zip');
  const installs = () => commands.filter(item => item.command === 'import_modpack');
  const progress = stage => listeners.get('install-progress')?.({ payload: { task_id: installs()[0].args.progressId, name: 'first.zip', stage, current: 0, total: 4 } });
  const fireWatchdog = () => {
    const entry = [...timers].find(([, timer]) => timer.delay === 60000);
    assert.ok(entry, '等待后端终态期间应保留状态检查计时器');
    timers.delete(entry[0]);
    return entry[1].callback();
  };
  return { context, listeners, commands, released, terminals, statusResponses, getNode, installs,
    progress, fireWatchdog, flush, refreshed, warnings, timers, closedDetails };
}

test('拖入整合包忽略其他目录同名包的终态，不提前推进队列', async () => {
  const state = await modpackDropWatchdogContext({ accountRequired: true });
  const listener = state.listeners.get('install-progress');
  for (const task_id of [undefined, 'directory-b-pack', 'previous-pack']) {
    listener({ payload: { task_id, name: 'first.zip', stage: 'done' } });
  }
  await state.flush();
  assert.equal(state.installs().length, 1);
  assert.equal(state.terminals.length, 0);
  assert.equal(state.released.length, 0);
  state.context.localStorage.setItem('msAccounts', JSON.stringify([{ uuid: 'later', access_token: 'later-token' }]));
  state.progress('done');
  await state.flush();
  assert.equal(state.installs().length, 2);
  assert.equal(state.installs()[1].args.onlineAccountUuid, undefined);
  assert.equal(state.installs()[1].args.onlineAccountAccessToken, undefined);
  assert.equal(state.terminals.length, 1);
});

test('下一项拖入开始后，仍按任务编号关闭已经完成的详情', async () => {
  const state = await modpackDropWatchdogContext();
  const firstTaskId = state.installs()[0].args.progressId;
  state.progress('done');
  await state.flush();
  const secondTaskId = state.installs()[1].args.progressId;
  const closeTimer = [...state.timers.values()].find(timer => timer.delay === 2500);
  assert.ok(closeTimer);
  closeTimer.callback();
  assert.deepEqual(state.closedDetails, [firstTaskId]);
  assert.equal(state.getNode('modpackDropPill').dataset.dropId, secondTaskId);
});

test('拖入任务无进度但后台仍运行或取消中时继续等待，状态查询使用原目录', async () => {
  const harness = await modpackDropWatchdogContext();
  const { context, statusResponses, getNode, installs, listeners, fireWatchdog, progress, flush, released, terminals, commands } = harness;
  const firstListener = listeners.get('install-progress');
  const cancelButton = getNode('drop-1-cancel');
  assert.equal(cancelButton.disabled, false, 'importing 已确认任务启动，无进度时也应允许取消');
  context.localStorage.setItem('gameDir', 'D:\\Other');
  statusResponses.push(true);
  await fireWatchdog();
  assert.equal(installs().length, 1);
  assert.equal(listeners.get('install-progress'), firstListener);
  assert.equal(terminals.length, 0);
  await cancelButton.handlers.get('click')({ preventDefault() {}, stopPropagation() {} });
  assert.equal(commands.filter(item => item.command === 'cancel_modpack_install').length, 1);
  statusResponses.push(true);
  await fireWatchdog();
  assert.equal(installs().length, 1);
  assert.equal(cancelButton.disabled, true);
  assert.equal(terminals.length, 0);
  assert.deepEqual(released, []);
  progress('cancelled');
  await flush();
  assert.equal(installs().length, 2);
  assert.deepEqual(released, ['first.zip']);
});

test('拖入任务状态查询失败时保留任务，仅明确停止后才释放等待队列', async () => {
  const { statusResponses, listeners, installs, fireWatchdog, flush, released, terminals, refreshed, warnings } = await modpackDropWatchdogContext();
  const firstListener = listeners.get('install-progress');
  statusResponses.push(new Error('状态暂不可读'));
  await fireWatchdog();
  assert.equal(installs().length, 1);
  assert.equal(listeners.get('install-progress'), firstListener);
  assert.deepEqual(released, []);
  statusResponses.push(undefined);
  await fireWatchdog();
  assert.equal(installs().length, 1, '无效状态不能当作任务已停止');
  assert.deepEqual(released, []);
  statusResponses.push(false);
  await fireWatchdog();
  await flush();
  assert.equal(installs().length, 2);
  assert.notEqual(listeners.get('install-progress'), firstListener);
  assert.deepEqual(released, ['first.zip']);
  assert.equal(terminals.length, 1);
  assert.equal(terminals[0].stage, 'unknown');
  assert.equal(refreshed.length, 1);
  assert.equal(refreshed[0].fresh, true);
  assert.match(warnings[0], /未收到安装结果/);
});

test('拖入任务查询期间收到新进度后，忽略旧查询的停止结果', async () => {
  const { statusResponses, installs, fireWatchdog, progress, flush, released, terminals } = await modpackDropWatchdogContext();
  const status = deferred();
  statusResponses.push(status.promise);
  const pending = fireWatchdog();
  progress('processors');
  status.resolve(false);
  await pending;
  await flush();
  assert.equal(installs().length, 1);
  assert.deepEqual(released, []);
  assert.equal(terminals.length, 0);
  statusResponses.push(true);
  await fireWatchdog();
  assert.equal(installs().length, 1);
});

test('拖入任务终态先到时迟到状态查询不覆盖终态或再次释放任务', async () => {
  const { statusResponses, installs, fireWatchdog, progress, flush, released, terminals } = await modpackDropWatchdogContext();
  const status = deferred();
  statusResponses.push(status.promise);
  const pending = fireWatchdog();
  progress('done');
  await flush();
  assert.equal(installs().length, 2);
  status.resolve(false);
  await pending;
  await flush();
  assert.deepEqual(released, ['first.zip']);
  assert.equal(terminals.length, 1);
  assert.equal(terminals[0].stage, 'done');
});

function recoveryUiNode(dataset = {}) {
  const classes = new Set();
  const properties = new Map();
  return {
    dataset, handlers: new Map(), children: [], innerHTML: '', textContent: '', value: '',
    style: {
      setProperty: (name, value) => properties.set(name, value),
      removeProperty: name => properties.delete(name),
      getPropertyValue: name => properties.get(name) || '',
    },
    classList: {
      add: value => classes.add(value), remove: value => classes.delete(value),
      contains: value => classes.has(value),
      toggle: (value, force) => {
        const enabled = force ?? !classes.has(value);
        if (enabled) classes.add(value);
        else classes.delete(value);
        return enabled;
      },
    },
    addEventListener(type, callback) { this.handlers.set(type, callback); },
    removeEventListener(type, callback) { if (this.handlers.get(type) === callback) this.handlers.delete(type); },
    setAttribute(name, value) { this[name] = value; },
    isConnected: true,
    open: false,
    showModal() { this.open = true; },
    close() { this.open = false; this.handlers.get('close')?.(); },
    appendChild(child) { this.children.push(child); },
    insertAdjacentHTML(_, html) { this.innerHTML += html; },
    querySelectorAll: () => [], querySelector: () => null,
    getAttribute(name) { return name.startsWith('data-') ? this.dataset[name.slice(5)] : null; },
  };
}

test('首次设置重新选择含分号目录时清空旧选择，之后可选择中文目录', async () => {
  const context = createContext();
  const nodes = new Map(['firstLaunchModal', 'firstLaunchDirDisplay', 'firstLaunchDirBtn', 'firstLaunchDirError',
    'firstLaunchConfirmBtn', 'gameDirDisplay'].map(id => [id, recoveryUiNode()]));
  const choices = ['D:\\原游戏目录', 'D:\\游戏;目录', 'D:\\已变成文件', 'D:\\中文 游戏'];
  nodes.get('firstLaunchConfirmBtn').disabled = true;
  Object.assign(context, {
    console, document: { getElementById: id => nodes.get(id) || null },
    waitForTauri: async () => ({ dialog: { open: async () => choices.shift() },
      core: { invoke: async (command, { path }) => {
        assert.equal(command, 'validate_selected_game_directory');
        if (path.includes('已变成文件') && path.endsWith('.minecraft')) throw new Error('游戏目录路径已被文件占用');
        return context.resolveMinecraftGameDir(path);
      } },
    }),
  });
  loadFunctions(context, 'js/utils.js', ['getJavaPathError']);
  loadFunctions(context, 'js/main.js', ['checkFirstLaunch']);
  await context.checkFirstLaunch();
  const dialog = nodes.get('firstLaunchModal');
  assert.equal(dialog.open, true);
  let cancelled = false;
  dialog.handlers.get('cancel')({ preventDefault() { cancelled = true; } });
  assert.equal(cancelled, true);
  assert.equal(dialog.open, true);
  await nodes.get('firstLaunchDirBtn').handlers.get('click')();
  assert.equal(nodes.get('firstLaunchConfirmBtn').disabled, false);
  assert.match(nodes.get('firstLaunchDirDisplay').textContent, /原游戏目录/);
  await nodes.get('firstLaunchDirBtn').handlers.get('click')();
  await nodes.get('firstLaunchConfirmBtn').handlers.get('click')();
  assert.match(nodes.get('firstLaunchDirError').textContent, /分号/);
  assert.equal(nodes.get('firstLaunchDirError').hidden, false);
  assert.equal(nodes.get('firstLaunchConfirmBtn').disabled, true);
  assert.equal(nodes.get('firstLaunchDirDisplay').textContent, '请选择目录');
  assert.equal(context.localStorage.getItem('gameDir'), null);
  await nodes.get('firstLaunchDirBtn').handlers.get('click')();
  await nodes.get('firstLaunchConfirmBtn').handlers.get('click')();
  assert.match(nodes.get('firstLaunchDirError').textContent, /被文件占用/);
  assert.equal(nodes.get('firstLaunchModal').open, true);
  assert.equal(nodes.get('firstLaunchConfirmBtn').disabled, true);
  assert.equal(context.localStorage.getItem('gameDir'), null);
  await nodes.get('firstLaunchDirBtn').handlers.get('click')();
  await nodes.get('firstLaunchConfirmBtn').handlers.get('click')();
  assert.equal(context.localStorage.getItem('gameDir'), 'D:\\中文 游戏\\.minecraft');
  assert.equal(nodes.get('firstLaunchModal').open, false);
});

test('设置页拒绝含分号目录并保留原选择，正常目录仍可切换', async () => {
  const context = createContext();
  const nodes = new Map(['gameDirDisplay', 'gameDirBtn', 'gameDirSummary', 'gameDirToggle', 'gameDirPanel']
    .map(id => [id, recoveryUiNode()]));
  const choices = ['D:\\游戏;目录', 'E:\\文件冲突', 'E:\\新的 游戏\\.MINECRAFT'];
  const warnings = [];
  let refreshes = 0;
  context.localStorage.setItem('gameDir', 'C:\\原目录\\.minecraft');
  Object.assign(context, {
    console: { log() {}, warn() {} }, document: { getElementById: id => nodes.get(id) || null },
    waitForTauri: async () => ({ dialog: { open: async () => choices.shift() },
      core: { invoke: async (command, { path }) => {
        assert.equal(command, 'validate_selected_game_directory');
        if (path.includes('文件冲突')) throw new Error('游戏目录路径已被文件占用');
        return context.resolveMinecraftGameDir(path);
      } },
    }),
    showToast: message => warnings.push(message),
    loadInstalledVersions: async () => { refreshes++; },
  });
  loadFunctions(context, 'js/utils.js', ['getJavaPathError']);
  loadFunctions(context, 'js/pages/settings.js', ['syncGameDirSummary']);
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/settings.js'), 'utf8');
  const start = source.indexOf('  // 游戏目录选择');
  const end = source.indexOf('  // 玩家名', start);
  assert.ok(start >= 0 && end > start);
  vm.runInContext(source.slice(start, end), context, { filename: 'js/pages/settings.js' });
  const toggle = nodes.get('gameDirToggle');
  const panel = nodes.get('gameDirPanel');
  assert.equal(panel.inert, true);
  assert.equal(toggle['aria-expanded'], 'false');
  toggle.handlers.get('click')();
  assert.equal(panel.inert, false);
  assert.equal(toggle['aria-expanded'], 'true');
  await nodes.get('gameDirBtn').handlers.get('click')();
  assert.match(warnings[0], /分号/);
  assert.equal(context.localStorage.getItem('gameDir'), 'C:\\原目录\\.minecraft');
  assert.equal(nodes.get('gameDirDisplay').textContent, 'C:\\原目录\\.minecraft');
  assert.equal(refreshes, 0);
  await nodes.get('gameDirBtn').handlers.get('click')();
  assert.match(warnings.at(-1), /被文件占用/);
  assert.equal(context.localStorage.getItem('gameDir'), 'C:\\原目录\\.minecraft');
  assert.equal(refreshes, 0);
  await nodes.get('gameDirBtn').handlers.get('click')();
  assert.equal(context.localStorage.getItem('gameDir'), 'E:\\新的 游戏\\.MINECRAFT');
  assert.equal(nodes.get('gameDirDisplay').title, 'E:\\新的 游戏\\.MINECRAFT');
  assert.equal(refreshes, 1);
  toggle.handlers.get('click')();
  assert.equal(panel.inert, true);
  assert.equal(toggle['aria-expanded'], 'false');
});

for (const invalidField of ['name', 'directory']) {
  test(`创建实例拒绝含分号的 ${invalidField}，不扫描目录或提交安装`, async () => {
    const context = createContext();
    const nodes = new Map(['newInstanceModal', 'closeModalBtn', 'cancelInstBtn', 'createInstBtn',
      'instNameInput', 'instNameHint', 'instMetaUrl', 'instLoaderVersion'].map(id => [id, recoveryUiNode()]));
    const warnings = [];
    let timer;
    let scans = 0;
    Object.assign(context, {
      window: {}, console: { log() {}, error() {} }, initModpackTab() {}, createUiTaskId: () => 'invalid-path',
      document: { getElementById: id => nodes.get(id) || null, querySelectorAll: () => [],
        querySelector: () => ({ value: 'vanilla' }) },
      setTimeout: handler => { timer = handler; return 1; }, clearTimeout() {},
      showToast: message => warnings.push(message),
      waitForTauri: async () => ({ core: { invoke: async command => {
        if (command === 'game_download_requires_account') return false;
        assert.equal(command, 'instance_name_occupied');
        scans++;
        return false;
      } } }),
    });
    context.localStorage.setItem('gameDir', invalidField === 'directory' ? 'C:\\游戏;目录' : 'C:\\游戏');
    context.localStorage.setItem('msAccounts', JSON.stringify([{ uuid: 'a', access_token: 'test-access' }]));
    nodes.get('instNameInput').value = invalidField === 'name' ? '整合包;测试' : '正常实例';
    loadFunctions(context, 'js/utils.js', ['getJavaPathError']);
    loadFunctions(context, 'js/pages/download.js', ['hasSelectedGameDirectory', 'loadInterruptedInstances', 'initDownloadPage']);
    context.initDownloadPage();
    await nodes.get('createInstBtn').handlers.get('click')();
    const error = invalidField === 'name' ? nodes.get('instNameHint').textContent : warnings[0];
    assert.match(error, /分号/);
    assert.equal(scans, 0);
    if (invalidField === 'name') {
      assert.equal(nodes.get('createInstBtn').disabled, true);
      nodes.get('instNameInput').value = '中文 实例；测试';
      nodes.get('instNameInput').handlers.get('input')();
      timer();
      await new Promise(resolve => setImmediate(resolve));
      assert.equal(nodes.get('createInstBtn').disabled, false);
      assert.equal(scans, 1);
    }
  });
}

async function gameDownloadGateContext(options = {}) {
  const context = createContext();
  const nodes = new Map(['dlList', 'dlSearch', 'newInstanceModal', 'closeModalBtn', 'cancelInstBtn',
    'createInstBtn', 'instNameInput', 'instNameHint', 'instMetaUrl', 'instLoaderVersion',
    'loaderVersionGroup', 'loaderTargetVersion', 'loaderVersionRetryBtn', 'dlActiveList']
    .map(id => [id, recoveryUiNode()]));
  nodes.get('loaderVersionRetryBtn').hidden = true;
  const makeNode = () => {
    const node = recoveryUiNode();
    node.setAttribute = (name, value) => { node[name] = value; };
    node.removeAttribute = name => { delete node[name]; };
    return node;
  };
  const radios = ['vanilla', 'fabric'].map(value => {
    const node = makeNode();
    node.value = value;
    node.checked = value === 'vanilla';
    node.parentElement = makeNode();
    node.closest = () => node.parentElement;
    return node;
  });
  const installButton = makeNode();
  installButton.dataset = { version: '1.21.1', url: 'https://example.test/version.json' };
  nodes.get('dlList').querySelectorAll = () => installButton.dataset.bound ? [] : [installButton];
  nodes.get('newInstanceModal').classList.add('hidden');
  context.localStorage.setItem('gameDir', 'C:\\游戏');
  context.localStorage.setItem('loginMode', options.loginMode || 'offline');
  context.localStorage.setItem('downloadSource', options.downloadSource || 'official');
  context.localStorage.setItem('msAccounts', JSON.stringify(options.accounts ?? [
    { uuid: 'a', name: 'Player', access_token: 'old-access', refresh_token: 'refresh-a' },
  ]));
  const calls = [];
  const warnings = [];
  const terminals = [];
  const progressEvents = [];
  const failureReports = [];
  const reportFailure = context.reportDownloadFailure;
  const refreshed = [];
  const consoleWarnings = [];
  const timers = new Map();
  const eventNames = new Set();
  const cards = [];
  let progressListener;
  let unlistens = 0;
  let taskSequence = 0;
  const tauri = {
    core: { invoke: async (command, args) => {
      const protectedReply = mockAccountProtection(command, args);
      if (protectedReply !== undefined) return protectedReply;
      calls.push({ command, args });
      if (command === 'game_download_requires_account') {
        return options.readAccountRequirement ? options.readAccountRequirement() : (options.accountRequired ?? true);
      }
      if (command === 'instance_name_occupied') return options.occupied ? options.occupied(args) : false;
      if (command === 'refresh_ms_login') return options.refresh ? options.refresh() : {
        uuid: 'a', name: 'Player', access_token: 'new-access', refresh_token: 'new-refresh',
      };
      if (command === 'create_instance') {
        if (options.expire && args.onlineAccountAccessToken === 'old-access') {
          throw { kind: 'game-download-account-expired', message: '登录已过期' };
        }
        return options.create?.(args);
      }
      if (command === 'cancel_modpack_install') return;
      if (command === 'is_install_task_running') return options.status?.(args);
      if (command === 'get_fabric_versions') return options.fabricVersions ? options.fabricVersions() : ['0.16.0'];
      throw new Error(`未模拟命令 ${command}`);
    } },
    event: { listen: async (_, listener) => {
      progressListener = listener;
      if (options.listen) await options.listen();
      return () => {
        unlistens++;
        if (options.cleanupThrows) throw new Error('注销失败');
        return options.cleanup?.();
      };
    } },
  };
  Object.assign(context, {
    window: {}, AbortController, console: { log() {}, warn: (...args) => consoleWarnings.push(args), error() {} },
    msAccountRefreshTasks: new Map(), msAccountRefreshQueue: new Set(), msAccountRefreshFailures: new Map(),
    initModpackTab() {}, escapeHtml: String,
    document: {
      getElementById: id => nodes.get(id) || null,
      querySelectorAll: selector => selector === 'input[name="loader"]' ? radios
        : selector === '.loader-radio-btn' ? radios.map(radio => radio.parentElement) : [],
      querySelector: selector => selector === 'input[name="loader"]:checked'
        ? radios.find(radio => radio.checked) : selector === 'input[value="vanilla"]' ? radios[0] : null,
      createElement: makeNode,
    },
    fetch: async () => ({ ok: true, json: async () => ({ versions: [{
      id: '1.21.1', type: 'release', releaseTime: '2024-08-08T00:00:00Z', url: installButton.dataset.url,
    }] }) }),
    waitForTauri: async () => { if (options.wait) await options.wait(); return tauri; },
    showToast: message => warnings.push(message),
    createUiTaskId: () => { if (options.taskId) options.taskId(); return `gate-${++taskSequence}`; },
    acquireInstallEventName: name => { if (eventNames.has(name)) return false; eventNames.add(name); return true; },
    releaseInstallEventName: name => eventNames.delete(name),
    createInstallProgressCard: (_, id) => {
      cards.push(id);
      for (const suffix of ['cancel', 'summary', 'summary-text', 'stages', 'main-bar']) nodes.set(`${id}-${suffix}`, makeNode());
    },
    removeInstallProgressCard() {}, openDownloadDetail() {},
    STAGE_LABELS: { starting: '准备安装', meta: '元数据', assets: '资源文件', committing: '正在收尾' },
    syncDownloadDetail() {},
    loadInstalledVersions: options => refreshed.push(options),
    renderInstallTerminal: data => {
      terminals.push(data);
      if (data.cancelButton) { data.cancelButton.disabled = true; data.cancelButton.style.display = 'none'; }
    },
    reportDownloadFailure: (...args) => {
      failureReports.push(args);
      reportFailure(...args);
    },
    setTimeout: (callback, delay) => { const id = {}; timers.set(id, { callback, delay }); return id; },
    clearTimeout: id => timers.delete(id),
  });
  loadFunctions(context, 'js/utils.js', ['getJavaPathError', 'sanitizeUiError', 'createInstallCancelController',
    'formatStageProgress', 'formatProgressSize', 'renderInstallProgress']);
  const renderProgress = context.renderInstallProgress;
  context.renderInstallProgress = data => { progressEvents.push(data); renderProgress(data); };
  loadFunctions(context, 'js/pages/settings.js', ['readStoredMsAccounts', 'refreshMsAccountForLaunch']);
  if (options.accountRequired === false) forbidDownloadAccountAccess(context);
  loadFunctions(context, 'js/pages/download.js', ['hasSelectedGameDirectory', 'loadInterruptedInstances', 'initDownloadPage']);
  context.initDownloadPage();
  const flush = () => new Promise(resolve => setImmediate(resolve));
  await flush();
  const open = async () => { installButton.handlers.get('click')(); await flush(); };
  const submit = () => nodes.get('createInstBtn').handlers.get('click')();
  const close = () => nodes.get('closeModalBtn').handlers.get('click')();
  const setAccounts = accounts => context.localStorage.setItem('msAccounts', JSON.stringify(accounts));
  const installs = () => calls.filter(call => call.command === 'create_instance');
  const fireWatchdog = async () => {
    const entry = [...timers].find(([, timer]) => timer.delay === 60000);
    assert.ok(entry);
    timers.delete(entry[0]);
    await entry[1].callback();
  };
  return { context, nodes, calls, warnings, terminals, progressEvents, failureReports, refreshed, consoleWarnings, eventNames, cards, radios,
    open, submit, close, setAccounts, installs, flush, fireWatchdog,
    get unlistens() { return unlistens; }, emit: payload => progressListener({ payload }) };
}

test('中断安装列表忽略旧目录响应，换目录后待确认的保留操作不提交', async () => {
  const context = createContext();
  const oldScan = deferred();
  const confirm = deferred();
  const section = { hidden: true };
  const list = { innerHTML: '', querySelectorAll: () => [] };
  const calls = [];
  Object.assign(context, {
    document: { getElementById: id => id === 'interruptedInstallSection' ? section : list },
    escapeHtml: String,
    showConfirm: () => confirm.promise,
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      calls.push([command, args.gameDir]);
      if (command === 'list_interrupted_instances') return args.gameDir === '目录甲' ? oldScan.promise : [
        { name: '未完成实例', can_complete: false }, { name: '可恢复实例', can_complete: true },
      ];
      assert.fail('切换目录后不应提交恢复');
    } } }),
  });
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/download.js'), 'utf8');
  vm.runInContext(source, context, { filename: 'js/pages/download.js' });
  context.localStorage.setItem('gameDir', '目录甲');
  const oldList = context.loadInterruptedInstances();
  await new Promise(resolve => setImmediate(resolve));
  context.localStorage.setItem('gameDir', '目录乙');
  await context.loadInterruptedInstances();
  assert.equal(section.hidden, false);
  assert.match(list.innerHTML, /未完成实例/);
  assert.match(list.innerHTML, /可恢复实例/);
  assert.equal((list.innerHTML.match(/data-action="complete"/g) || []).length, 1);
  assert.equal((list.innerHTML.match(/data-action="keep"/g) || []).length, 2);
  oldScan.resolve([{ name: '旧目录实例', can_complete: false }]);
  await oldList;
  assert.doesNotMatch(list.innerHTML, /旧目录实例/);

  const controls = [{ disabled: false }];
  const recovery = context.recoverInterruptedInstall('目录乙', '未完成实例', 'keep', controls);
  assert.equal(controls[0].disabled, true);
  context.localStorage.setItem('gameDir', '目录甲');
  confirm.resolve(true);
  await recovery;
  assert.equal(controls[0].disabled, false);
  assert.deepEqual(calls, [['list_interrupted_instances', '目录甲'], ['list_interrupted_instances', '目录乙']]);
});

test('损坏的安装标记显示诊断并能打开当前实例目录', async () => {
  const context = createContext();
  const section = { hidden: true };
  const calls = [];
  const confirmations = [];
  let inspect;
  const list = {
    innerHTML: '',
    querySelectorAll: () => [{
      dataset: { interruptedIndex: '0', action: 'inspect' },
      addEventListener: (_type, handler) => { inspect = handler; },
    }],
  };
  Object.assign(context, {
    document: { getElementById: id => id === 'interruptedInstallSection' ? section : list },
    escapeHtml: String,
    showConfirm: async message => { confirmations.push(message); return true; },
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      calls.push({ command, ...args });
      if (command === 'list_interrupted_instances') {
        return [{ name: '中断实例', can_complete: false, diagnostic: '安装标记无法读取' }];
      }
    } } }),
  });
  context.localStorage.setItem('gameDir', '目录甲');
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/download.js'), 'utf8');
  vm.runInContext(source, context, { filename: 'js/pages/download.js' });

  await context.loadInterruptedInstances();
  assert.equal(section.hidden, false);
  assert.match(list.innerHTML, /查看安装问题/);
  assert.doesNotMatch(list.innerHTML, /data-action="(?:complete|keep)"/);
  await inspect();
  assert.deepEqual(confirmations, ['安装标记无法读取']);
  assert.deepEqual(calls[1], {
    command: 'open_folder', gameDir: '目录甲', name: '中断实例', subDir: '', allowInterrupted: true,
  });
});

test('删除残留可复制路径，切换游戏目录后旧确认不提交清理', async () => {
  const context = createContext();
  const section = { hidden: true };
  const confirm = deferred();
  const calls = [];
  const alerts = [];
  const residual = { id: '0'.repeat(32), name: '测试实例', path: '目录甲/删除暂存/测试实例' };
  const buttons = ['path', 'cleanup'].map(action => ({
    disabled: false,
    dataset: { retiredIndex: '0', action },
    addEventListener(_event, handler) { this.click = handler; },
  }));
  const list = { innerHTML: '', querySelectorAll: () => buttons };
  let cleaned = false;
  Object.assign(context, {
    document: { getElementById: id => id === 'retiredInstanceSection' ? section : list },
    escapeHtml: String,
    showAlert: (_message, options) => { alerts.push(options.copyableText); },
    showConfirm: () => confirm.promise,
    showToast: () => {},
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      if (command === 'list_retired_instances') return cleaned ? [] : [residual];
      calls.push({ command, ...args });
      cleaned = true;
    } } }),
  });
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/download.js'), 'utf8');
  vm.runInContext(source, context, { filename: 'js/pages/download.js' });
  context.localStorage.setItem('gameDir', '目录甲');
  await context.loadRetiredInstances();
  assert.equal(section.hidden, false);
  await buttons[0].click();
  assert.deepEqual(alerts, [residual.path]);

  const staleCleanup = buttons[1].click();
  context.localStorage.setItem('gameDir', '目录乙');
  confirm.resolve(true);
  await staleCleanup;
  assert.deepEqual(calls, []);

  context.localStorage.setItem('gameDir', '目录甲');
  await context.loadRetiredInstances();
  await buttons[1].click();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(calls, [{
    command: 'retry_retired_instance_cleanup', gameDir: '目录甲', id: residual.id, name: residual.name,
  }]);
  assert.equal(section.hidden, true);
});

test('保留中断安装显示文件位置，完成安装刷新版本并保留原始实例名', async () => {
  const context = createContext();
  const calls = [];
  const alerts = [];
  const toasts = [];
  const refreshes = [];
  const directory = '目录甲';
  const retained = 'launcher-data/interrupted-installations/保留实例';
  context.localStorage.setItem('gameDir', directory);
  Object.assign(context, {
    document: { getElementById: () => null },
    showConfirm: async () => true,
    showAlert: async (message, options) => alerts.push({ message, options }),
    showToast: message => toasts.push(message),
    loadInstalledVersions: options => refreshes.push(options.fresh),
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      calls.push([command, args.gameDir, args.name, args.action, args.expectedInstallAttempt]);
      return args.action === 'complete'
        ? { completed: true, retained_path: null }
        : { completed: false, retained_path: retained };
    } } }),
  });
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/download.js'), 'utf8');
  vm.runInContext(source, context, { filename: 'js/pages/download.js' });
  await context.recoverInterruptedInstall(directory, 'Pack', 'keep', [{ disabled: false }], 'first-attempt');
  await context.recoverInterruptedInstall(directory, 'pack', 'complete', [{ disabled: false }], 'second-attempt');
  assert.deepEqual(calls, [
    ['recover_interrupted_instance', directory, 'Pack', 'keep', 'first-attempt'],
    ['recover_interrupted_instance', directory, 'pack', 'complete', 'second-attempt'],
  ]);
  assert.match(alerts[0].message, /Pack/);
  assert.equal(alerts[0].options.copyableText, retained);
  assert.deepEqual(refreshes, [true]);
  assert.match(toasts[0], /pack/);
});

for (const scenario of [
  { name: '未登录使用官方源', accounts: [], downloadSource: 'official' },
  { name: '离线模式使用镜像安装 Fabric', accounts: [{ uuid: 'a', access_token: 'saved' }], downloadSource: 'bmcl' },
  { name: '正版模式使用官方源', accounts: [{ uuid: 'a', refresh_token: 'saved-refresh' }], loginMode: 'online', downloadSource: 'official' },
]) {
  test(`游戏下载验证关闭后允许${scenario.name}，且不读取或提交账号`, async () => {
    const state = await gameDownloadGateContext({ ...scenario, accountRequired: false });
    await state.open();
    assert.equal(state.nodes.get('newInstanceModal').open, true);
    const useMirror = scenario.downloadSource === 'bmcl';
    if (useMirror) {
      state.radios[0].checked = false;
      state.radios[1].checked = true;
      await state.radios[1].handlers.get('change')({ target: state.radios[1] });
      state.nodes.get('instLoaderVersion').value = '0.16.0';
      await state.flush();
    }
    await state.submit();
    assert.equal(state.installs().length, 1);
    assert.equal(state.calls.filter(call => call.command === 'game_download_requires_account').length, 1);
    const { args } = state.installs()[0];
    assert.equal(args.mcVersion, '1.21.1');
    assert.equal(args.useMirror, useMirror);
    assert.equal(args.loaderType, useMirror ? 'fabric' : 'vanilla');
    if (useMirror) assert.equal(args.loaderVersion, '0.16.0');
    assert.equal(Object.hasOwn(args, 'onlineAccountAccessToken'), false);
    assert.equal(Object.hasOwn(args, 'onlineAccountUuid'), false);
    assert.match(state.nodes.get(`${args.progressId}-summary-text`).textContent, /准备安装/);
    assert.equal(state.context.localStorage.getItem('loginMode'), scenario.loginMode || 'offline');
    assert.deepEqual(state.warnings, []);
  });
}

test('离开下载页后，即使返回也不会打开迟到的安装弹窗', async () => {
  const policy = deferred();
  const state = await gameDownloadGateContext({ accountRequired: false, readAccountRequirement: () => policy.promise });
  const { context, nodes } = state;
  const downloadPage = recoveryUiNode();
  const homePage = recoveryUiNode();
  downloadPage.classList.add('active');
  nodes.set('pageDownload', downloadPage);
  nodes.set('pageHome', homePage);
  const download = recoveryUiNode({ page: 'download' });
  const home = recoveryUiNode({ page: 'home' });
  context.document.querySelectorAll = selector => selector === '.nav-item' ? [download, home]
    : selector === '.page' ? [downloadPage, homePage]
    : selector === 'input[name="loader"]' ? state.radios : [];
  loadFunctions(context, 'js/navigation.js', ['initNavigation']);
  context.initNavigation();

  await state.open();
  assert.ok(state.calls.some(call => call.command === 'game_download_requires_account'));
  const event = { preventDefault() {} };
  home.handlers.get('click')(event);
  download.handlers.get('click')(event);
  policy.resolve(false);
  await state.flush();
  assert.equal(nodes.get('newInstanceModal').open, false);
  await state.open();
  assert.equal(nodes.get('newInstanceModal').open, true);
});

test('游戏下载验证开启时，未登录账号打开或确认安装都会提示正版登录', async () => {
  const state = await gameDownloadGateContext({ accounts: [] });
  assert.match(state.nodes.get('dlList').innerHTML, /1\.21\.1/);
  await state.open();
  assert.equal(state.nodes.get('newInstanceModal').classList.contains('hidden'), true);
  state.nodes.get('newInstanceModal').classList.remove('hidden');
  await state.submit();
  assert.equal(state.warnings.length, 2);
  state.warnings.forEach(message => assert.match(message, /设置页登录.*正版账号/));
  assert.equal(state.installs().length, 0);
});

test('游戏下载仅在后端确认过期后刷新，同次重试保持任务与安装快照', async () => {
  let fail = true;
  const state = await gameDownloadGateContext({ expire: true, refresh: async () => {
    if (fail) throw new Error('刷新连接失败');
    return { uuid: 'a', name: 'Player', access_token: 'fresh-access', refresh_token: 'fresh-refresh' };
  } });
  await state.open();
  await state.submit();
  assert.deepEqual(state.installs().map(call => call.args.onlineAccountAccessToken), ['old-access']);
  assert.match(state.warnings.at(-1), /刷新失败/);
  assert.equal(state.nodes.get('createInstBtn').disabled, false);
  assert.equal(state.nodes.get('newInstanceModal').classList.contains('hidden'), false);
  fail = false;
  await state.submit();
  const [first, retried] = state.installs().slice(1).map(call => ({ ...call.args }));
  assert.notEqual(retried.progressId, first.progressId);
  assert.equal(state.cards.at(-1), first.progressId);
  assert.deepEqual(retried, { ...first, progressId: retried.progressId, onlineAccountAccessToken: 'fresh-access' });
  assert.equal(retried.onlineAccountUuid, 'a');
  assert.equal(state.context.localStorage.getItem('loginMode'), 'offline');
});

test('打开下一次安装的草稿时，已提交任务仍使用原参数重试凭据', async () => {
  const firstResponse = deferred();
  const state = await gameDownloadGateContext({
    create: args => args.onlineAccountAccessToken === 'old-access' ? firstResponse.promise : undefined,
  });
  await state.open();
  const pending = state.submit();
  await state.flush();
  assert.equal(state.installs().length, 1);
  await state.open();
  state.nodes.get('instNameInput').value = '下一任务';
  state.nodes.get('instMetaUrl').value = 'https://example.test/next.json';
  state.nodes.get('createInstBtn').textContent = '新草稿';
  firstResponse.reject({ kind: 'game-download-account-expired', message: '登录已过期' });
  await pending;
  const [original, retried] = state.installs().map(call => ({ ...call.args }));
  assert.notEqual(retried.progressId, original.progressId);
  assert.deepEqual(retried, { ...original, progressId: retried.progressId, onlineAccountAccessToken: 'new-access' });
  assert.equal(state.nodes.get('createInstBtn').textContent, '新草稿');
  assert.equal(state.nodes.get('newInstanceModal').classList.contains('hidden'), false);
});

for (const closeFirst of [false, true]) {
  test('普通安装只有刷新凭据时先获取访问令牌，关闭弹窗后不提交 ' + closeFirst, async () => {
    const response = deferred();
    const state = await gameDownloadGateContext({
      accounts: [{ uuid: 'a', name: 'Player', refresh_token: 'old-refresh' }],
      refresh: () => response.promise,
    });
    await state.open();
    const install = state.submit();
    await state.flush();
    assert.equal(state.installs().length, 0);
    assert.equal(state.calls.find(call => call.command === 'refresh_ms_login').args.refreshToken, 'old-refresh');
    if (closeFirst) state.close();
    response.resolve({ uuid: 'a', name: 'Player', access_token: 'fresh' });
    await install;
    assert.deepEqual(state.installs().map(call => call.args.onlineAccountAccessToken), closeFirst ? [] : ['fresh']);
  });
}

test('下载先验证现有访问凭据，另有刷新凭据也不提前访问刷新接口', async () => {
  const state = await gameDownloadGateContext({ refresh: () => assert.fail('有效凭据无需刷新') });
  await state.open();
  await state.submit();
  assert.deepEqual(state.installs().map(call => call.args.onlineAccountAccessToken), ['old-access']);
  assert.equal(state.calls.filter(call => call.command === 'refresh_ms_login').length, 0);
});

for (const expired of [false, true]) {
  test('首轮验证可取消，迟到的 401 也不会刷新或开始安装 ' + expired, async () => {
    const response = deferred();
    const state = await gameDownloadGateContext({
      create: () => response.promise,
      refresh: () => assert.fail('取消后不能刷新凭据'),
    });
    await state.open();
    const pending = state.submit();
    await state.flush();
    const { progressId, name, gameDir } = state.installs()[0].args;
    const cancel = state.nodes.get(`${progressId}-cancel`);
    assert.equal(cancel.disabled, true);
    state.emit({ task_id: progressId, stage: 'verifying_account', current: 0, total: 0 });
    assert.equal(cancel.disabled, false);
    await cancel.handlers.get('click')({ preventDefault() {}, stopPropagation() {} });
    const cancelCall = state.calls.find(call => call.command === 'cancel_modpack_install');
    assert.deepEqual({ ...cancelCall.args }, { progressId, fileName: name, gameDir });

    response.reject({ kind: expired ? 'game-download-account-expired' : 'game-install-cancelled' });
    await pending;
    assert.equal(state.installs().length, 1);
    assert.equal(state.terminals.at(-1).stage, 'cancelled');
    assert.equal(state.eventNames.size, 0);
    assert.equal(state.failureReports.length, 0);
  });
}

test('创建实例只校验所选名称，旧的同目录配置损坏不拦新名称', async () => {
  const state = await gameDownloadGateContext({ occupied: ({ name }) => name === '1.21.1' });
  await state.open();
  assert.equal(state.nodes.get('createInstBtn').disabled, true);
  assert.match(state.nodes.get('instNameHint').textContent, /已经存在/);
  state.nodes.get('instNameInput').value = '新的实例';
  await state.submit();
  assert.equal(state.installs()[0].args.name, '新的实例');
  assert.deepEqual(state.calls.filter(call => call.command === 'instance_name_occupied').map(call => call.args.name),
    ['1.21.1', '新的实例']);
  assert.equal(state.calls.some(call => call.command === 'list_installed_versions'), false);
});

test('游戏下载已有访问凭据无需刷新凭据，Loader 组合也传入后端验证', async () => {
  const state = await gameDownloadGateContext({ accounts: [{ uuid: 'a', access_token: 'existing-access' }] });
  await state.open();
  state.radios[0].checked = false;
  state.radios[1].checked = true;
  await state.radios[1].handlers.get('change')({ target: state.radios[1] });
  state.nodes.get('instLoaderVersion').value = '0.16.0';
  await state.flush();
  await state.submit();
  assert.equal(state.calls.some(call => call.command === 'refresh_ms_login'), false);
  assert.equal(state.installs()[0].args.onlineAccountAccessToken, 'existing-access');
  assert.equal(state.installs()[0].args.loaderType, 'fabric');
});

test('Loader 查询失败可以重试并保留编辑过的实例名称', async () => {
  let count = 0;
  const state = await gameDownloadGateContext({
    fabricVersions: () => {
      if (++count === 1) throw new Error('兼容性查询超时');
      return ['0.16.0'];
    },
  });
  await state.open();
  state.radios[0].checked = false;
  state.radios[1].checked = true;
  await state.radios[1].handlers.get('change')({ target: state.radios[1] });
  const retryButton = state.nodes.get('loaderVersionRetryBtn');
  const nameInput = state.nodes.get('instNameInput');
  assert.equal(retryButton.hidden, false);
  assert.equal(state.nodes.get('createInstBtn').disabled, true);
  assert.match(state.nodes.get('loaderTargetVersion').textContent, /获取失败/);
  nameInput.value = '我的 Fabric 实例';
  await retryButton.onclick();
  assert.equal(retryButton.hidden, true);
  assert.equal(nameInput.value, '我的 Fabric 实例');
  assert.equal(state.nodes.get('newInstanceModal').dataset.loaderReady, '1');
  assert.equal(count, 2);
});

test('新建实例切换 Loader 时仅更新自动名称，保留用户输入的名称', async () => {
  const { nodes, radios, open } = await gameDownloadGateContext();
  await open();
  const input = nodes.get('instNameInput');
  const pick = async index => {
    radios.forEach((radio, i) => { radio.checked = i === index; });
    await radios[index].handlers.get('change')();
  };
  assert.equal(input.value, '1.21.1');
  await pick(1);
  assert.equal(input.value, '1.21.1-fabric');
  input.value = '我自己命名的整合包';
  await pick(0);
  await pick(1);
  assert.equal(input.value, '我自己命名的整合包');
  input.value = '';
  await pick(0);
  assert.equal(input.value, '1.21.1');
});

test('新建实例保持原生模态，重复打开不覆盖草稿，Escape 关闭当前弹窗', async () => {
  const { nodes, open } = await gameDownloadGateContext();
  const dialog = nodes.get('newInstanceModal');
  const name = nodes.get('instNameInput');
  await open();
  assert.equal(dialog.open, true);
  name.value = '我的新实例';
  await open();
  assert.equal(name.value, '我的新实例');
  let prevented = false;
  dialog.handlers.get('cancel')({ preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(dialog.open, false);
  assert.equal(dialog.classList.contains('hidden'), true);
});

test('下载进度卡使用独立的原生详情按钮和取消按钮', () => {
  const context = createContext();
  const list = recoveryUiNode();
  context.document = { getElementById: () => null };
  context.escapeHtml = String;
  loadFunctions(context, 'js/utils.js', ['createInstallProgressCard']);
  context.createInstallProgressCard(list, 'download-a', '整合包');
  assert.match(list.innerHTML, /<button[^>]+id="download-a-cancel"[^>]+type="button"/);
  assert.match(list.innerHTML, /<button type="button"[^>]+id="download-a-summary"[^>]+aria-label="查看 整合包 的安装详情"/);
});

test('普通安装取消或进入提交后，迟到阶段只更新明细并等待明确终态', async () => {
  const state = await gameDownloadGateContext();
  await state.open();
  await state.submit();
  const taskId = state.cards[0];
  const status = state.nodes.get(`${taskId}-summary-text`);
  const button = state.nodes.get(`${taskId}-cancel`);
  await button.handlers.get('click')({ preventDefault() {}, stopPropagation() {} });
  const emit = (stage, current = 1) => state.emit({ task_id: taskId, stage, current, total: 2 });
  emit('assets');
  assert.match(status.textContent, /正在取消/);
  assert.equal(state.nodes.get(`${taskId}-main-bar`).style.width, '50%');
  emit('committing');
  emit('assets', 2);
  assert.match(status.textContent, /正在收尾/);
  assert.equal(button.disabled, true);
  assert.equal(state.progressEvents.length, 3);
  emit('done');
  emit('assets');
  assert.equal(state.progressEvents.length, 3);
  assert.equal(state.terminals[0].stage, 'done');
  assert.deepEqual(state.failureReports, []);
});

test('普通安装终态记录可复制的清理保留路径', async () => {
  const state = await gameDownloadGateContext();
  await state.open();
  await state.submit();
  const taskId = state.cards[0];
  const retainedPath = 'C:\\游戏\\versions\\1.21.1';
  state.emit({
    task_id: taskId, stage: 'error', detail: '取消安装后清理目录失败', retained_path: retainedPath,
  });
  assert.deepEqual(state.failureReports, [[taskId, '安装 1.21.1 失败', '取消安装后清理目录失败', retainedPath]]);
});

for (const phase of ['occupied', 'refresh', 'wait', 'listen']) {
  for (const change of ['switch', 'delete']) {
    test(`游戏下载 ${phase} 等待期间账号 ${change} 后不能使用旧账号提交`, async () => {
      const gate = deferred();
      let blocking = false;
      const state = await gameDownloadGateContext({
        expire: phase === 'refresh',
        [phase]: () => blocking ? gate.promise : false,
      });
      await state.open();
      blocking = true;
      const pending = state.submit();
      await state.flush();
      state.setAccounts(change === 'delete' ? [] : [{ uuid: 'b', name: 'Other', access_token: 'other-access' }]);
      gate.resolve(phase === 'refresh' ? { uuid: 'a', name: 'Player', access_token: 'late-access' } : false);
      await pending;
      const initialExpiredAttempt = phase === 'refresh' ? 1 : 0;
      assert.equal(state.installs().length, initialExpiredAttempt);
      assert.equal(state.cards.length, initialExpiredAttempt);
      assert.equal(state.eventNames.size, 0);
      assert.equal(state.nodes.get('createInstBtn').disabled, false);
      if (phase === 'listen') assert.equal(state.unlistens, 1);
    });
  }
}

for (const phase of ['refresh', 'listen']) {
  test(`游戏下载 ${phase} 等待期间关闭并重开弹窗，旧请求不能安装或改写新弹窗`, async () => {
    const gate = deferred();
    const state = await gameDownloadGateContext({ expire: phase === 'refresh', [phase]: () => gate.promise });
    await state.open();
    const pending = state.submit();
    await state.flush();
    state.close();
    await state.open();
    state.nodes.get('createInstBtn').textContent = '新弹窗';
    gate.resolve({ uuid: 'a', name: 'Player', access_token: 'late-access' });
    await pending;
    const initialExpiredAttempt = phase === 'refresh' ? 1 : 0;
    assert.equal(state.installs().length, initialExpiredAttempt);
    assert.equal(state.cards.length, initialExpiredAttempt);
    assert.equal(state.eventNames.size, 0);
    assert.equal(state.nodes.get('createInstBtn').textContent, '新弹窗');
    if (phase === 'listen') assert.equal(state.unlistens, 1);
  });
}

test('游戏下载刷新期间重复点击和名称校验不能解锁提交，关闭后不会迟到安装', async () => {
  const gate = deferred();
  const state = await gameDownloadGateContext({ expire: true, refresh: () => gate.promise });
  await state.open();
  const pending = state.submit();
  await state.flush();
  await state.submit();
  await state.radios[0].handlers.get('change')({ target: state.radios[0] });
  await state.flush();
  assert.equal(state.calls.filter(call => call.command === 'refresh_ms_login').length, 1);
  assert.equal(state.nodes.get('createInstBtn').disabled, true);
  state.close();
  gate.resolve({ uuid: 'a', name: 'Player', access_token: 'late-access' });
  await pending;
  assert.equal(state.installs().length, 1, '只发出已被判定过期的第一次验证');
});

test('等待刷新过期凭据时从进度卡取消，释放任务且不会重新安装', async () => {
  const gate = deferred();
  const state = await gameDownloadGateContext({ expire: true, refresh: () => gate.promise });
  await state.open();
  const pending = state.submit();
  await state.flush();
  const taskId = state.cards[0];
  const cancel = state.nodes.get(`${taskId}-cancel`);
  assert.equal(cancel.disabled, false);
  assert.equal(state.nodes.get(`${taskId}-summary-text`).textContent, '正在刷新正版账号...');
  await cancel.handlers.get('click')({ preventDefault() {}, stopPropagation() {} });
  await pending;
  assert.equal(state.eventNames.size, 0);
  assert.equal(state.unlistens, 1);
  assert.equal(state.calls.some(call => call.command === 'cancel_modpack_install'), false);
  assert.deepEqual(state.terminals.map(item => item.stage), ['cancelled']);
  assert.equal(state.nodes.get('createInstBtn').disabled, false);

  gate.resolve({ uuid: 'a', name: 'Player', access_token: 'late-access' });
  await state.flush();
  assert.equal(state.installs().length, 1);
  assert.equal(state.context.readActiveMsAccount().access_token, 'late-access');
  assert.equal(state.failureReports.length, 0);
});

test('游戏下载监听等待期间重新登录同一账号，最终提交使用最新凭据', async () => {
  const gate = deferred();
  const state = await gameDownloadGateContext({
    accounts: [{ uuid: 'a', access_token: 'original-access' }], listen: () => gate.promise,
  });
  await state.open();
  const pending = state.submit();
  await state.flush();
  state.setAccounts([{ uuid: 'a', access_token: 'relogin-access' }]);
  gate.resolve();
  await pending;
  assert.equal(state.installs()[0].args.onlineAccountAccessToken, 'relogin-access');
});

test('游戏下载验证关闭时也要等本次任务登记，随后可取消', async () => {
  const gate = deferred();
  const state = await gameDownloadGateContext({ accountRequired: false, accounts: [], create: () => gate.promise });
  await state.open();
  const pending = state.submit();
  await state.flush();
  const button = state.nodes.get(`${state.cards[0]}-cancel`);
  const click = () => button.handlers.get('click')({ preventDefault() {}, stopPropagation() {} });
  assert.equal(button.disabled, true);
  await click();
  assert.equal(state.calls.some(call => call.command === 'cancel_modpack_install'), false);
  const progressId = state.installs()[0].args.progressId;
  assert.equal(progressId, state.cards[0]);
  for (const task_id of [undefined, 'other-directory', 'previous-attempt']) {
    state.emit({ task_id, name: '1.21.1', stage: 'fabric-upgrade', current: 1, total: 4 });
    state.emit({ task_id, name: '1.21.1', stage: 'done' });
  }
  assert.equal(button.disabled, true, '其他目录同名任务和旧任务事件不能提前解除登记等待');
  assert.equal(state.terminals.length, 0);
  assert.equal(state.eventNames.size, 1);
  state.emit({ task_id: progressId, name: '1.21.1', stage: 'starting', current: 0, total: 0 });
  assert.equal(button.disabled, false);
  await click();
  const cancellations = state.calls.filter(call => call.command === 'cancel_modpack_install');
  assert.equal(cancellations.length, 1);
  assert.equal(cancellations[0].args.progressId, progressId);
  state.emit({ task_id: progressId, name: '1.21.1', stage: 'cancelled' });
  gate.resolve();
  await pending;
  assert.equal(button.disabled, true, '迟到的调用成功不能重新启用终态按钮');
  assert.equal(state.unlistens, 1);
});

test('同名游戏下载重试忽略上一轮迟到的结束事件', async () => {
  const state = await gameDownloadGateContext();
  await state.open();
  await state.submit();
  const firstId = state.installs()[0].args.progressId;
  state.emit({ task_id: firstId, name: '1.21.1', stage: 'done' });
  await state.open();
  await state.submit();
  const secondId = state.installs()[1].args.progressId;
  assert.notEqual(firstId, secondId);
  const terminalCount = state.terminals.length;
  for (const stage of ['done', 'error', 'cancelled']) state.emit({ task_id: firstId, name: '1.21.1', stage });
  assert.equal(state.terminals.length, terminalCount);
  assert.equal(state.eventNames.size, 1);
  state.emit({ task_id: secondId, name: '1.21.1', stage: 'done' });
  assert.equal(state.terminals.length, terminalCount + 1);
});

test('普通下载静默时只在确认原任务停止后刷新列表并释放任务占用', async () => {
  let running = true;
  const state = await gameDownloadGateContext({ status: () => running });
  await state.open();
  await state.submit();
  await state.fireWatchdog();
  assert.equal(state.eventNames.size, 1);
  assert.equal(state.terminals.length, 0);
  const { progressId, gameDir, name } = state.installs()[0].args;
  state.context.localStorage.setItem('gameDir', 'D:/别的游戏目录');
  running = false;
  await state.fireWatchdog();
  assert.deepEqual(state.calls.filter(call => call.command === 'is_install_task_running')
    .map(({ args }) => [args.gameDir, args.fileName, args.progressId]), [
    [gameDir, name, progressId], [gameDir, name, progressId],
  ]);
  assert.equal(state.terminals[0].stage, 'unknown');
  assert.equal(state.eventNames.size, 0);
  assert.equal(state.unlistens, 1);
  assert.equal(state.refreshed[0].fresh, true);
  assert.match(state.warnings.at(-1), /未收到安装结果/);
  state.emit({ task_id: progressId, stage: 'done' });
  assert.equal(state.terminals.length, 1);
  assert.equal(state.unlistens, 1);
});

test('Windows 实例名验证展示后端原因并保持确认按钮禁用', async () => {
  const state = await gameDownloadGateContext({ occupied: async () => { throw '版本名不能使用 Windows 保留设备名'; } });
  await state.open();
  assert.match(state.nodes.get('instNameHint').textContent, /版本名不能使用 Windows 保留设备名/);
  assert.equal(state.nodes.get('createInstBtn').disabled, true);
  await state.submit();
  assert.equal(state.installs().length, 0);
});

test('游戏下载后端拒绝后释放同名锁并恢复按钮，注销失败也能重试', async () => {
  let rejected = true;
  const state = await gameDownloadGateContext({ cleanupThrows: true, create: async () => {
    if (rejected) throw new Error('正版账号验证失败');
  } });
  await state.open();
  await state.submit();
  assert.equal(state.eventNames.size, 0);
  assert.equal(state.unlistens, 1, '失败路径只注销一次');
  assert.equal(state.nodes.get('createInstBtn').disabled, false);
  assert.match(state.warnings.at(-1), /正版账号验证失败/);
  rejected = false;
  await state.open();
  await state.submit();
  assert.equal(state.installs().length, 2);
});

for (const outcome of ['后端拒绝', '安装完成']) {
  test(`游戏下载${outcome}后异步注销失败被捕获且不阻塞重试`, async () => {
    const cleanup = deferred();
    let rejected = outcome === '后端拒绝';
    const state = await gameDownloadGateContext({
      cleanup: () => cleanup.promise,
      create: async () => { if (rejected) throw new Error('正版账号验证失败'); },
    });
    await state.open();
    await state.submit();
    if (outcome === '安装完成') state.emit({ task_id: state.installs()[0].args.progressId, name: '1.21.1', stage: 'done' });
    assert.equal(state.eventNames.size, 0);
    assert.equal(state.unlistens, 1, 'catch 与 finally 不能重复注销');
    assert.equal(state.nodes.get('createInstBtn').disabled, false);

    const error = new Error('异步注销失败');
    cleanup.reject(error);
    await state.flush();
    assert.equal(state.consoleWarnings.length, 1);
    assert.equal(state.consoleWarnings[0][0], '清理安装监听器失败:');
    assert.equal(state.consoleWarnings[0][1], error);

    rejected = false;
    await state.open();
    await state.submit();
    assert.equal(state.installs().length, 2);
  });
}

test('游戏下载任务编号生成失败也能恢复提交按钮，不留下安装锁', async () => {
  let failed = true;
  const state = await gameDownloadGateContext({ taskId: () => { if (failed) throw new Error('随机源暂不可用'); } });
  await state.open();
  await state.submit();
  assert.equal(state.nodes.get('createInstBtn').disabled, false);
  assert.equal(state.eventNames.size, 0);
  failed = false;
  await state.submit();
  assert.equal(state.installs().length, 1);
});

function downloadRecoveryContext({ source = 'official', ignoreAbort = false } = {}) {
  const context = createContext();
  const requests = [];
  const timers = new Map();
  let timerId = 0;
  context.localStorage.setItem('downloadSource', source);
  const nodes = new Map(['dlList', 'dlSearch', 'dlSourceFilters', 'pageDownload', 'dlManifestStatus', 'dlManifestRefresh']
    .map(id => [id, recoveryUiNode()]));
  const sourceButtons = ['official', 'bmcl'].map(source => recoveryUiNode({ source }));
  nodes.get('dlSourceFilters').querySelectorAll = () => sourceButtons;
  const navItem = recoveryUiNode({ page: 'download' });
  const filter = recoveryUiNode({ filter: 'all' });
  Object.assign(context, {
    window: {}, console: { log() {} }, initModpackTab() {}, escapeHtml: String, AbortController,
    setTimeout(callback, delay) { const id = ++timerId; timers.set(id, { callback, delay }); return id; },
    clearTimeout: id => timers.delete(id),
    document: {
      getElementById: id => nodes.get(id) || null,
      querySelectorAll: selector => ({
        '.nav-item': [navItem], '.page': [nodes.get('pageDownload')],
        '.dl-filter-btn[data-filter]': [filter],
      }[selector] || []),
    },
    fetch: (url, { signal, cache }) => {
      const pending = deferred();
      requests.push({ ...pending, url, signal, cache });
      if (!ignoreAbort) signal.addEventListener('abort', () => pending.reject(new Error('请求已取消')), { once: true });
      return pending.promise;
    },
  });
  loadFunctions(context, 'js/pages/download.js', ['initDownloadPage']);
  loadFunctions(context, 'js/navigation.js', ['initNavigation']);
  context.initNavigation();
  context.initDownloadPage();
  const flush = () => new Promise(resolve => setImmediate(resolve));
  const fireTimeout = () => {
    const [id, timer] = timers.entries().next().value;
    assert.equal(timer.delay, 15000);
    timers.delete(id);
    timer.callback();
  };
  return { context, requests, nodes, sourceButtons, filter, flush, timers, fireTimeout,
    navigate: () => navItem.handlers.get('click')({ preventDefault() {} }) };
}

for (const retry of ['button', 'navigation', 'source']) {
  test(`版本清单首次断网后可以通过 ${retry} 恢复，加载期间不重复请求`, async () => {
    const { context, requests, nodes, sourceButtons, filter, flush, navigate } = downloadRecoveryContext();
    requests[0].reject(new Error('离线'));
    await flush();
    requests[1].reject(new Error('备用源离线'));
    await flush();
    assert.match(nodes.get('dlList').innerHTML, /加载失败/);
    nodes.get('dlSearch').handlers.get('input')();
    filter.handlers.get('click')();
    assert.match(nodes.get('dlList').innerHTML, /重试/, '搜索和筛选不能抹去失败提示');
    if (retry === 'button') nodes.get('dlList').handlers.get('click')({ target: { closest: () => ({}) } });
    if (retry === 'navigation') navigate();
    if (retry === 'source') sourceButtons[1].handlers.get('click')();
    assert.equal(requests.length, 3);
    navigate();
    sourceButtons[retry === 'source' ? 1 : 0].handlers.get('click')();
    context.window.ensureDownloadVersions();
    assert.equal(requests.length, 3);
    assert.match(nodes.get('dlList').innerHTML, /正在加载/);
    requests[2].resolve({ ok: true, json: async () => ({ versions: [
      { id: '1.21.1', type: 'release', url: 'https://example.test/version.json', releaseTime: '2024-08-08T00:00:00Z' },
    ] }) });
    await flush();
    assert.match(nodes.get('dlList').innerHTML, /1\.21\.1/);
    assert.ok(nodes.get('dlList').innerHTML.includes(`data-source="${retry === 'source' ? 'bmcl' : 'official'}"`));
    navigate();
    assert.equal(requests.length, 3, '已加载的清单继续复用');
  });
}

test('版本清单格式错误保留重试入口，再次失败仍可恢复', async () => {
  const { requests, nodes, flush, navigate } = downloadRecoveryContext();
  requests[0].resolve({ ok: true, json: async () => ({ error: '服务不可用' }) });
  await flush();
  requests[1].resolve({ ok: true, json: async () => ({ versions: null }) });
  await flush();
  assert.match(nodes.get('dlList').innerHTML, /重试/);
  navigate();
  requests[2].resolve({ ok: false, status: 503 });
  await flush();
  requests[3].resolve({ ok: false, status: 503 });
  await flush();
  assert.match(nodes.get('dlList').innerHTML, /重试/);
  navigate();
  assert.equal(requests.length, 5);
  requests[4].resolve({ ok: true, json: async () => ({ versions: [null] }) });
  await flush();
  requests[5].resolve({ ok: true, json: async () => ({ versions: [] }) });
  await flush();
  assert.match(nodes.get('dlList').innerHTML, /重试/);
});

test('版本清单存在坏条目时使用可渲染的备用源清单', async () => {
  const { requests, nodes, flush } = downloadRecoveryContext();
  const version = { id: '1.21.1', type: 'release', url: 'https://example.test/version.json', releaseTime: '2024-08-08T00:00:00Z' };
  requests[0].resolve({ ok: true, json: async () => ({ versions: [version, { ...version, id: 123 }] }) });
  await flush();
  assert.equal(requests.length, 2);
  requests[1].resolve({ ok: true, json: async () => ({ versions: [version] }) });
  await flush();
  assert.match(nodes.get('dlList').innerHTML, /1\.21\.1/);
});

test('版本清单显示实际来源，手动刷新绕过缓存且失败时继续显示旧清单', async () => {
  const { requests, nodes, flush } = downloadRecoveryContext();
  const status = nodes.get('dlManifestStatus');
  const refresh = nodes.get('dlManifestRefresh');
  const list = nodes.get('dlList');
  const manifest = id => ({ ok: true, json: async () => ({ versions: [
    { id, type: 'release', url: 'https://example.test/version.json', releaseTime: '2024-08-08T00:00:00Z' },
  ] }) });
  requests[0].reject(new Error('官方源不可用'));
  await flush();
  requests[1].resolve(manifest('镜像版本'));
  await flush();
  assert.match(status.textContent, /^镜像清单 · \d/);
  assert.match(list.innerHTML, /镜像版本/);
  assert.equal(refresh.disabled, false);
  const pending = refresh.handlers.get('click')();
  assert.equal(refresh.disabled, true);
  assert.equal(requests[2].cache, 'no-store');
  assert.match(list.innerHTML, /镜像版本/);
  requests[2].reject(new Error('官方源不可用'));
  await flush();
  requests[3].reject(new Error('镜像源不可用'));
  await pending;
  assert.match(status.textContent, /刷新失败 · 镜像清单/);
  assert.match(list.innerHTML, /镜像版本/);
  const retry = refresh.handlers.get('click')();
  requests[4].resolve(manifest('新官方版本'));
  await retry;
  assert.match(status.textContent, /^官方清单 · \d/);
  assert.match(list.innerHTML, /新官方版本/);
  assert.equal(refresh.disabled, false);
});

for (const source of ['official', 'bmcl']) {
  test(`版本清单优先请求所选 ${source}，失败后从另一个源恢复`, async () => {
    const { requests, nodes, sourceButtons, timers, flush, navigate } = downloadRecoveryContext({ source });
    const domains = { official: 'piston-meta.mojang.com', bmcl: 'bmclapi2.bangbang93.com' };
    assert.equal(new URL(requests[0].url).hostname, domains[source]);
    assert.ok(requests[0].signal instanceof AbortSignal);
    requests[0].reject(new Error('首选源不可达'));
    await flush();
    assert.equal(new URL(requests[1].url).hostname, domains[source === 'bmcl' ? 'official' : 'bmcl']);
    requests[1].resolve({ ok: true, json: async () => ({ versions: [
      { id: '1.21.1', type: 'release', url: 'https://example.test/version.json', releaseTime: '2024-08-08T00:00:00Z' },
    ] }) });
    await flush();
    assert.match(nodes.get('dlList').innerHTML, /1\.21\.1/);
    assert.equal(timers.size, 0);
    sourceButtons[source === 'bmcl' ? 0 : 1].handlers.get('click')();
    navigate();
    assert.equal(requests.length, 2, '完整清单可跨源选择复用，安装源由当前按钮决定');
  });
}

test('版本清单切源中止旧请求，迟到响应不能覆盖新清单', async () => {
  const { requests, nodes, sourceButtons, timers, flush } = downloadRecoveryContext({ ignoreAbort: true });
  sourceButtons[1].handlers.get('click')();
  assert.equal(requests[0].signal.aborted, true);
  assert.equal(new URL(requests[1].url).hostname, 'bmclapi2.bangbang93.com');
  const response = id => ({ ok: true, json: async () => ({ versions: [
    { id, type: 'release', url: 'https://example.test/version.json', releaseTime: '2024-08-08T00:00:00Z' },
  ] }) });
  requests[1].resolve(response('new-version'));
  await flush();
  requests[0].resolve(response('stale-version'));
  await flush();
  assert.match(nodes.get('dlList').innerHTML, /new-version/);
  assert.doesNotMatch(nodes.get('dlList').innerHTML, /stale-version/);
  assert.equal(timers.size, 0);
});

test('版本清单响应体卡住也会超时换源，两源超时后仍可重试', async () => {
  const { requests, nodes, fireTimeout, timers, flush, navigate } = downloadRecoveryContext();
  requests[0].resolve({ ok: true, json: () => new Promise((resolve, reject) => {
    requests[0].signal.addEventListener('abort', () => reject(new Error('响应体超时')), { once: true });
  }) });
  await flush();
  fireTimeout();
  await flush();
  assert.equal(requests[0].signal.aborted, true);
  assert.equal(requests.length, 2);
  assert.match(nodes.get('dlList').innerHTML, /正在加载/);
  fireTimeout();
  await flush();
  assert.equal(requests[1].signal.aborted, true);
  assert.match(nodes.get('dlList').innerHTML, /重试/);
  navigate();
  requests[2].resolve({ ok: true, json: async () => ({ versions: [
    { id: '1.21.1', type: 'release', url: 'https://example.test/version.json', releaseTime: '2024-08-08T00:00:00Z' },
  ] }) });
  await flush();
  assert.match(nodes.get('dlList').innerHTML, /1\.21\.1/);
  assert.equal(timers.size, 0);
});

test('DIY 背景卡片和动画开关可原生键盘激活，按下状态与配置同步', async () => {
  const markup = fs.readFileSync(path.join(__dirname, '..', 'index.html'), 'utf8');
  assert.equal([...markup.matchAll(/<button type="button" class="diy-bg-item\b[^>]*aria-pressed=/g)].length, 5);
  assert.match(markup, /<\/button>\s*<input type="file" id="diyCustomBgFile"[^>]*hidden>/);
  assert.match(markup, /<button type="button"[^>]+id="diySakuraToggle" aria-label="飘落花瓣" aria-pressed="true"/);
  assert.match(markup, /<button type="button"[^>]+id="diyBlurPauseToggle" aria-label="失焦暂停" aria-pressed="true"/);
  assert.match(markup, /id="msLoginStatus" role="status"/);
  const context = createContext();
  context.localStorage.setItem('diy_blurPause', false);
  const nodes = new Map(['diyCustomBg', 'diyCustomBgPreview', 'diyCustomBgFile', 'globalBgImg',
    'diySakuraToggle', 'diyBlurPauseToggle', 'diyResetBtn'].map(id => [id, recoveryUiNode()]));
  const builtIn = recoveryUiNode({ bg: 'assets/bg-2.webp' });
  const custom = nodes.get('diyCustomBg');
  let fileOpens = 0;
  nodes.get('diyCustomBgFile').click = () => { fileOpens++; };
  Object.assign(context, {
    window: { addEventListener() {}, removeEventListener() {} },
    document: { documentElement: recoveryUiNode(), getElementById: id => nodes.get(id) || null,
      querySelector: () => null, querySelectorAll: selector => selector === '.diy-bg-item' ? [builtIn, custom] : [] },
  });
  loadFunctions(context, 'js/pages/diy.js', ['initDiyPage']);
  context.initDiyPage();
  await builtIn.handlers.get('click')();
  assert.equal(builtIn['aria-pressed'], 'true');
  assert.equal(custom['aria-pressed'], 'false');
  await custom.handlers.get('click')();
  assert.equal(fileOpens, 1);
  for (const [id, key, initial] of [
    ['diySakuraToggle', 'diy_sakuraEnabled', true], ['diyBlurPauseToggle', 'diy_blurPause', false],
  ]) {
    const button = nodes.get(id);
    assert.equal(button['aria-pressed'], String(initial));
    button.handlers.get('click')();
    assert.equal(button['aria-pressed'], String(!initial));
    assert.equal(context.localStorage.getItem(key), String(!initial));
  }
  nodes.get('diyBlurPauseToggle').handlers.get('click')();
  nodes.get('diyResetBtn').handlers.get('click')();
  for (const id of ['diySakuraToggle', 'diyBlurPauseToggle']) {
    assert.equal(nodes.get(id).classList.contains('on'), true);
    assert.equal(nodes.get(id)['aria-pressed'], 'true');
  }
});

for (const selection of ['内置背景', '已有自定义背景']) {
  for (const callback of ['onload', 'onerror']) {
    test(`DIY 选择${selection}后忽略旧图片读取的 ${callback}，新的读取仍可生效`, async () => {
      const context = createContext();
      const nodes = new Map(['diyCustomBg', 'diyCustomBgPreview', 'diyCustomBgFile', 'globalBgImg'].map(id => [id, recoveryUiNode()]));
      const homeBg = recoveryUiNode();
      const bgItems = [recoveryUiNode({ bg: 'assets/bg-2.webp' }), nodes.get('diyCustomBg')];
      const readers = [];
      const errors = [];
      const savedCustom = 'data:image/png;base64,saved';
      Object.assign(context, {
        console, showToast: message => errors.push(message),
        FileReader: class { constructor() { readers.push(this); } readAsDataURL() {} },
        window: { addEventListener() {}, removeEventListener() {} },
        document: {
          documentElement: recoveryUiNode(),
          getElementById: id => nodes.get(id) || null,
          createElement: () => recoveryUiNode(),
          querySelector: selector => selector === '.home-bg' ? homeBg : null,
          querySelectorAll: selector => selector === '.diy-bg-item' ? bgItems : [],
        },
      });
      context.localStorage.setItem('diy_bgImage', '__custom__');
      context.localStorage.setItem('diy_customBgImage', savedCustom);
      loadFunctions(context, 'js/pages/diy.js', ['initDiyPage']);
      context.initDiyPage();
      // 复用已有图片时先切离自定义卡片，随后直接选择它，不能靠第二次文件 change 失效旧读取。
      if (selection === '已有自定义背景') await bgItems[0].handlers.get('click')();
      const fileInput = nodes.get('diyCustomBgFile');
      fileInput.files = [{ type: 'image/png', size: 128 }];
      fileInput.handlers.get('change')();
      const selected = selection === '内置背景' ? bgItems[0] : bgItems[1];
      await selected.handlers.get('click')();
      const expectedImage = selection === '内置背景' ? 'assets/bg-2.webp' : savedCustom;
      const expectedStored = selection === '内置背景' ? expectedImage : '__custom__';
      readers[0].result = 'data:image/png;base64,late';
      readers[0][callback]();
      assert.equal(nodes.get('globalBgImg').src, expectedImage);
      assert.equal(homeBg.src, expectedImage);
      assert.equal(context.localStorage.getItem('diy_bgImage'), expectedStored);
      assert.equal(context.localStorage.getItem('diy_customBgImage'), savedCustom);
      assert.equal(nodes.get('diyCustomBgPreview').src, savedCustom);
      assert.equal(selected.classList.contains('active'), true);
      assert.equal(bgItems.find(item => item !== selected).classList.contains('active'), false);
      assert.deepEqual(errors, []);

      fileInput.handlers.get('change')();
      readers[1].result = 'data:image/png;base64,new';
      await readers[1].onload();
      assert.equal(nodes.get('globalBgImg').src, readers[1].result);
      assert.equal(context.localStorage.getItem('diy_bgImage'), '__custom__');
      assert.equal(context.localStorage.getItem('diy_customBgImage'), readers[1].result);
    });
  }
}

test('DIY 恢复默认就地更新控件及外观，保留任务并忽略未完成的背景读取', async () => {
  const context = createContext();
  const ids = ['diyCustomBg', 'diyCustomBgPreview', 'diyCustomBgFile', 'diySakuraToggle', 'diyBlurPauseToggle',
    'diyPetalCount', 'diyPetalCountVal', 'diyPetalColor', 'diyBlurRadius', 'diyBlurRadiusVal',
    'diyOpacity', 'diyOpacityVal', 'diyContentSurfaceOpacity', 'diyContentSurfaceOpacityVal',
    'diyModalSurfaceOpacity', 'diyModalSurfaceOpacityVal', 'diyRadius', 'diyRadiusVal',
    'diyResetBtn', 'diyWindowSizeDisplay', 'globalBgImg', 'sakuraContainer'];
  const nodes = new Map(ids.map(id => [id, recoveryUiNode()]));
  const root = recoveryUiNode();
  const homeBg = recoveryUiNode();
  const launcher = recoveryUiNode();
  const bgItems = [recoveryUiNode({ bg: 'assets/bg-1.webp' }), recoveryUiNode({ bg: 'assets/bg-2.webp' }), nodes.get('diyCustomBg')];
  const styleButtons = ['sakura', 'leaf'].map(style => recoveryUiNode({ style }));
  const themeButtons = ['pink', 'blue'].map(theme => recoveryUiNode({ theme }));
  const handlers = new Map();
  const readers = [];
  const petals = [];
  const tasks = [{ name: '正在安装' }];
  const importQueue = ['等待导入.zip'];
  Object.assign(context, {
    console, setTimeout() {}, location: { reload() { assert.fail('恢复默认不应重载页面'); } },
    FileReader: class { constructor() { readers.push(this); } readAsDataURL() {} },
    SakuraPetals: class {
      constructor(_, count) { this.count = count; petals.push(this); }
      destroy() { this.destroyed = true; }
      setPaused() {}
    },
    window: {
      tasks, importQueue, innerWidth: 800, innerHeight: 480,
      addEventListener: (name, handler) => { if (!handlers.has(name)) handlers.set(name, new Set()); handlers.get(name).add(handler); },
      removeEventListener: (name, handler) => handlers.get(name)?.delete(handler),
    },
    document: {
      documentElement: root,
      getElementById: id => nodes.get(id) || null, createElement: () => recoveryUiNode(),
      querySelector: selector => ({ '.home-bg': homeBg, '.launcher': launcher }[selector] || null),
      querySelectorAll: selector => ({ '.diy-bg-item': bgItems, '.diy-style-btn': styleButtons, '.diy-theme-btn': themeButtons }[selector] || []),
    },
  });
  for (const [name, value] of Object.entries({ bgImage: '__custom__', customBgImage: 'data:image/png;base64,old',
    sakuraCount: 35, petalColor: '#ffffff', petalStyle: 'leaf', themeColor: 'blue',
    windowOpacity: 30, contentSurfaceOpacity: 50, modalSurfaceOpacity: 40, windowRadius: 25, blurRadius: 6 })) {
    context.localStorage.setItem(`diy_${name}`, value);
  }
  context.localStorage.setItem('gameDir', 'D:\\Minecraft');
  loadFunctions(context, 'js/pages/diy.js', ['initDiyPage']);
  context.initDiyPage();
  assert.equal(petals[0].count, 35);
  const fileInput = nodes.get('diyCustomBgFile');
  fileInput.files = [{ type: 'image/png', size: 128 }];
  fileInput.handlers.get('change')();
  nodes.get('diyResetBtn').handlers.get('click')();
  assert.equal(context.window.tasks, tasks);
  assert.equal(context.window.importQueue, importQueue);
  assert.equal(context.localStorage.getItem('gameDir'), 'D:\\Minecraft');
  assert.equal(context.localStorage.getItem('diy_customBgImage'), null);
  assert.equal(nodes.get('globalBgImg').src, 'assets/bg-1.webp');
  assert.equal(homeBg.src, 'assets/bg-1.webp');
  assert.equal(nodes.get('diyCustomBg').dataset.bg, undefined);
  assert.equal(bgItems[0].classList.contains('active'), true);
  assert.equal(bgItems[2].classList.contains('active'), false);
  assert.equal(themeButtons[0].classList.contains('active'), true);
  assert.equal(themeButtons[1].classList.contains('active'), false);
  assert.equal(styleButtons[0].classList.contains('active'), true);
  assert.equal(nodes.get('diyPetalCount').value, 15);
  assert.equal(nodes.get('diyPetalCountVal').textContent, '15');
  assert.equal(nodes.get('diyOpacityVal').textContent, '68%');
  assert.equal(nodes.get('diyRadiusVal').textContent, '16px');
  assert.equal(nodes.get('diyPetalColor').value, '#ffb3c6');
  assert.equal(root.style.getPropertyValue('--window-opacity'), '0.68');
  assert.equal(root.style.getPropertyValue('--pink-500'), '#ff6b8a');
  assert.equal(root.style.getPropertyValue('--content-surface-opacity'), '1.000');
  assert.equal(root.style.getPropertyValue('--modal-surface-opacity'), '1.000');
  assert.equal(root.style.getPropertyValue('--blur-radius'), '1px');
  assert.equal(launcher.style.borderRadius, '16px');
  assert.equal(petals[0].destroyed, true);
  assert.equal(petals[1].count, 15);
  assert.equal(handlers.get('blur').size, 1);
  readers[0].result = 'data:image/png;base64,late';
  readers[0].onload();
  assert.equal(nodes.get('globalBgImg').src, 'assets/bg-1.webp');
  assert.equal(context.localStorage.getItem('diy_customBgImage'), null);
  nodes.get('diyResetBtn').handlers.get('click')();
  assert.equal(handlers.get('blur').size, 1);
  assert.equal(handlers.get('focus').size, 1);
  fileInput.handlers.get('change')();
  readers[1].result = 'data:image/png;base64,new';
  await readers[1].onload();
  assert.equal(nodes.get('globalBgImg').src, readers[1].result);
  assert.equal(context.localStorage.getItem('diy_bgImage'), '__custom__');
});

for (const previouslySaved of [false, true]) {
  test('DIY 图片解码失败时处理' + (previouslySaved ? '旧坏图' : '新文件'), async () => {
    const context = createContext();
    const invalid = 'data:image/png;base64,broken';
    const valid = 'data:image/png;base64,valid';
    const errors = [];
    const readers = [];
    const builtIn = recoveryUiNode({ bg: 'assets/bg-1.webp' });
    const nodes = new Map(['diyCustomBg', 'diyCustomBgPreview', 'diyCustomBgFile', 'globalBgImg'].map(id => [id, recoveryUiNode()]));
    Object.assign(context, {
      console, showToast: text => errors.push(text),
      FileReader: class { constructor() { readers.push(this); } readAsDataURL() {} },
      Image: class {
        async decode() {
          if (this.src === invalid) throw new Error('模拟图片解码失败');
        }
      },
      window: { addEventListener() {}, removeEventListener() {} },
      document: {
        documentElement: recoveryUiNode(), createElement: () => recoveryUiNode(), querySelector: () => null,
        getElementById: id => nodes.get(id) || null, querySelectorAll: selector =>
          selector === '.diy-bg-item' ? [builtIn, nodes.get('diyCustomBg')] : [],
      },
    });
    context.localStorage.setItem('diy_bgImage', '__custom__');
    context.localStorage.setItem('diy_customBgImage', previouslySaved ? invalid : valid);
    loadFunctions(context, 'js/pages/diy.js', ['initDiyPage']);
    context.initDiyPage();
    if (previouslySaved) {
      await new Promise(resolve => setImmediate(resolve));
      assert.equal(context.localStorage.getItem('diy_customBgImage'), null);
      assert.equal(nodes.get('globalBgImg').src, 'assets/bg-1.webp');
      assert.equal(builtIn.classList.contains('active'), true);
      assert.equal(nodes.get('diyCustomBg').dataset.bg, undefined);
    } else {
      const input = nodes.get('diyCustomBgFile');
      input.files = [{ type: 'image/png', size: 128 }];
      input.handlers.get('change')();
      readers[0].result = invalid;
      await readers[0].onload();
      assert.equal(context.localStorage.getItem('diy_customBgImage'), valid);
      assert.equal(nodes.get('globalBgImg').src, valid);
      assert.match(errors.at(-1), /无法解码背景图片/);
    }
  });
}

for (const [version, javaMajor] of [['25w41a', 21], ['25w46a', 21], ['1.RV-Pre1', 8], ['26.1-snapshot-1', 25]]) {
  test(`自动启动 ${version} 使用官方 Java ${javaMajor}，已有运行库时无需下载`, async () => {
    const state = launchCredentialsContext({ instance: { mc_version: version, java_major: javaMajor } });
    loadFunctions(state.context, 'js/pages/home.js', ['resolveInstanceJavaSelection', 'resolveManualJavaPath', 'getRequiredJavaMajor']);
    state.context.findInstalledJava = async (_, required) => {
      assert.equal(required, javaMajor);
      return { path: `java${javaMajor}` };
    };
    await state.context.window.launchMinecraftInstance();
    assert.equal(state.launches.length, 1);
    assert.equal(state.launches[0].java_path, `java${javaMajor}`);
  });
}

test('手动 Java 没有保存路径时可浏览缓存但不显示为已选', () => {
  const context = createContext();
  const display = {};
  const listed = [];
  Object.assign(context, {
    javaPathDisplay: display,
    renderJavaList: (_, selected) => listed.push(selected),
  });
  context.localStorage.setItem('javaMode', 'manual');
  context.saveCachedJavaList([{ path: '扫描结果' }]);
  loadFunctions(context, 'js/pages/settings.js', ['refreshJavaRecommendationDisplay']);
  context.refreshJavaRecommendationDisplay();
  assert.equal(display.textContent, '未选择');
  assert.equal(display.title, '');
  assert.deepEqual(listed, ['']);
  context.localStorage.setItem('selectedJavaPath', '手动路径');
  context.refreshJavaRecommendationDisplay();
  assert.equal(display.textContent, '手动路径');
  assert.deepEqual(listed, ['', '手动路径']);
});

test('浏览手动 Java 时确认后探测，失败和迟到结果保留已有路径', async () => {
  const context = createContext();
  const browse = recoveryUiNode();
  const automatic = recoveryUiNode();
  const display = recoveryUiNode();
  const selection = ['D:\\错误路径', 'D:\\运行环境\\bin\\', 'E:\\慢探测\\bin'];
  const requested = [];
  const warnings = [];
  const slowStarted = deferred();
  const slowResult = deferred();
  const confirmed = 'D:\\已验证\\bin\\java.exe';
  const nodes = { javaBrowseBtn: browse, javaModeAuto: automatic, javaPathDisplay: display };
  Object.assign(context, {
    document: { getElementById: id => nodes[id] || null },
    showToast: text => warnings.push(text),
    showConfirm: async message => { assert.match(message, /检测会运行所选的 Java 程序/); return true; },
    refreshJavaRecommendationDisplay: () => { display.textContent = context.localStorage.getItem('selectedJavaPath'); },
    waitForTauri: async () => ({
      dialog: { open: async () => selection.shift() },
      core: { invoke: async (command, { path }) => {
        assert.equal(command, 'probe_selected_java');
        requested.push(path);
        if (requested.length === 1) throw new Error('未识别到 Java');
        if (requested.length === 2) return { path: confirmed, major: 21 };
        slowStarted.resolve();
        return slowResult.promise;
      } },
    }),
  });
  context.localStorage.setItem('javaMode', 'manual');
  context.localStorage.setItem('selectedJavaPath', '旧 Java');
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/settings.js'), 'utf8');
  const start = source.indexOf('  // Java 模式切换（自动/手动）');
  const end = source.indexOf('  // Java 路径 - 自动查找按钮', start);
  assert.ok(start >= 0 && end > start);
  vm.runInContext(source.slice(start, end), context);
  const choose = browse.handlers.get('click');
  await choose();
  assert.equal(context.localStorage.getItem('selectedJavaPath'), '旧 Java');
  assert.match(warnings[0], /未识别到 Java/);
  await choose();
  assert.equal(requested[1], 'D:\\运行环境\\bin\\java.exe');
  assert.equal(display.textContent, confirmed);
  const pending = choose();
  await slowStarted.promise;
  automatic.handlers.get('click')();
  slowResult.resolve({ path: 'E:\\迟到的 Java', major: 21 });
  await pending;
  assert.equal(context.localStorage.getItem('selectedJavaPath'), confirmed);
  assert.equal(context.localStorage.getItem('javaMode'), 'auto');
});

test('相同 Java 主版本的实例切换到新目录后，设置页只认新目录扫描', () => {
  const context = createContext();
  const javaPathDisplay = {};
  const javaResultsList = { innerHTML: '' };
  Object.assign(context, {
    javaPathDisplay, javaResultsList, javaCount: {}, javaResultsToggle: null,
    javaResults: recoveryUiNode(), resolveRecommendedJavaMajor: () => 21,
    renderJavaList: (_, path) => { javaResultsList.innerHTML = path; },
  });
  loadFunctions(context, 'js/pages/settings.js', ['cachedJavaSupportsRecommended',
    'refreshJavaRecommendationDisplay', 'setJavaResultsOpen', 'selectJavaSearchPath']);
  const oldJava = { major: 21, path: '旧目录/runtime/bin/java.exe', is_64_bit: true };
  const newJava = { major: 21, path: '新目录/runtime/bin/java.exe', is_64_bit: true };
  context.localStorage.setItem('gameDir', '旧目录');
  context.saveCachedJavaList([oldJava]);
  context.refreshJavaRecommendationDisplay();
  assert.equal(javaPathDisplay.textContent, oldJava.path);
  assert.equal(context.cachedJavaSupportsRecommended(), true);
  context.localStorage.setItem('gameDir', '新目录');
  assert.equal(context.cachedJavaSupportsRecommended(), false);
  context.refreshJavaRecommendationDisplay();
  assert.equal(javaPathDisplay.textContent, '未选择');
  assert.equal(javaResultsList.innerHTML, '');
  context.saveCachedJavaList([newJava]);
  context.saveCachedJavaList([oldJava], '旧目录');
  context.refreshJavaRecommendationDisplay();
  assert.equal(javaPathDisplay.textContent, newJava.path);
  assert.equal(context.cachedJavaSupportsRecommended(), true);
});

test('Java 元数据缺失或无效时才使用版本名回退，手动路径保持原选择', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/home.js', ['resolveInstanceJavaSelection', 'resolveManualJavaPath', 'getRequiredJavaMajor']);
  for (const invalid of [undefined, null, 0, -1, 21.5, '21', 0x100000000]) {
    assert.equal(context.resolveInstanceJavaSelection('快照', 'game', '25w41a', invalid).requiredMajor, 21);
  }
  assert.equal(context.resolveInstanceJavaSelection('快照', 'game', '26.1-snapshot-1').requiredMajor, 25);
  context.localStorage.setItem('javaMode', 'manual');
  context.localStorage.setItem('selectedJavaPath', 'my-java');
  const selected = context.resolveInstanceJavaSelection('快照', 'game', '25w41a', 21);
  assert.equal(selected.mode, 'manual');
  assert.equal(selected.path, 'my-java');
});

test('离线启动使用当前激活的正版账号作为证明，不误用首个旧账号', async () => {
  const state = launchCredentialsContext({ accounts: [
    { uuid: 'old', name: '旧账号', access_token: 'expired' },
    { uuid: 'active', name: '当前账号', access_token: 'valid' },
  ] });
  state.context.localStorage.setItem('loginMode', 'offline');
  state.context.localStorage.setItem('activeAccountIdx', '1');
  await state.context.window.launchMinecraftInstance();
  assert.equal(state.launches.length, 1);
  assert.equal(state.launches[0].online_account_uuid, 'active');
  assert.equal(state.launches[0].online_account_access_token, 'valid');
  assert.equal(state.launches[0].player_name, '离线玩家');
  assert.equal(state.refreshCalls.length, 0, '账号选择修复不应改变既有登录与刷新流程');
});

async function javaDownloadCancellationContext() {
  const state = await javaDownloadPollingContext();
  const { context } = state;
  const originalGetElement = context.document.getElementById;
  const nodes = new Map();
  context.document = {
    getElementById: id => id.startsWith('javaDownload') ? nodes.get(id) || null : originalGetElement(id),
    body: { insertAdjacentHTML: (_, html) => {
      for (const [, id] of html.matchAll(/id="([^"]+)"/g)) {
        const classes = new Set();
        nodes.set(id, { dataset: {}, style: {}, textContent: '',
          classList: { add: name => classes.add(name), remove: name => classes.delete(name), contains: name => classes.has(name) },
          addEventListener: (_, handler) => { nodes.get(id).click = handler; },
        });
      }
    } },
  };
  Object.assign(context, { activeJavaDownloadUiTask: null, javaDownloadModalTimer: null });
  loadFunctions(context, 'js/pages/home.js', ['ensureJavaDownloadModal', 'showJavaDownloadModal', 'enableJavaDownloadCancel', 'settleJavaDownloadUiTask']);
  return { ...state, nodes };
}

for (const exit of ['取消', '超时']) {
  test(`Java 准备挂起时可以${exit}退出，迟到的结果不会启动游戏`, { timeout: 1000 }, async () => {
    const state = await javaDownloadCancellationContext();
    const tauri = await state.context.waitForTauri();
    const invoke = tauri.core.invoke;
    const preparation = deferred();
    const cancellation = deferred();
    tauri.core.invoke = (command, args) => {
      const result = invoke(command, args);
      if (command === 'download_java') return preparation.promise;
      if (command === 'cancel_java_download' && exit === '超时') return cancellation.promise;
      return result;
    };

    const pending = state.context.window.launchMinecraftInstance();
    await new Promise(resolve => setImmediate(resolve));
    const cancelButton = state.nodes.get('javaDownloadCancel');
    assert.equal(cancelButton.disabled, false);
    assert.equal(state.intervals.size, 0);
    if (exit === '取消') await cancelButton.click();
    else await state.fireWatchdog(60000);
    await pending;

    const requestedCancel = state.commands.filter(item => item.command === 'cancel_java_download');
    assert.equal(requestedCancel.length, 1);
    assert.equal(requestedCancel[0].args.taskId, state.taskId());
    assert.equal(requestedCancel[0].args.beforeStart, true);
    assert.equal(state.eventListeners.has('java-download-done'), false);
    assert.deepEqual(state.finishes.map(item => item.success), [false]);
    if (exit === '超时') assert.match(state.toasts.join('\n'), /准备超时/);

    cancellation.resolve();
    preparation.resolve('迟到的 Java 路径');
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(state.intervals.size, 0);
    assert.equal(state.launches.length, 0);
    assert.equal(state.finishes.length, 1);
  });
}

for (const completedBy of ['poll', 'event']) {
  test(`取消 Java 下载被接受后，共享运行库的迟到 ${completedBy} 不会启动游戏`, async () => {
    const state = await javaDownloadCancellationContext();
    const { pending } = await state.start();
    await state.poll();
    const stalePoll = [...state.intervals.values()][0];
    const staleDone = state.eventListeners.get('java-download-done');
    await state.nodes.get('javaDownloadCancel').click();
    const cancellations = state.commands.filter(item => item.command === 'cancel_java_download');
    assert.equal(cancellations.length, 1);
    assert.equal(cancellations[0].args.taskId, state.taskId());
    assert.deepEqual(state.finishes, []);
    state.setActualMajor(21);
    if (completedBy === 'poll') await stalePoll();
    else staleDone({ payload: { major: 21, gameDir: 'game', taskId: 'old-download', success: true, path: 'java21' } });
    state.emit('java-download-done', { taskId: 'old-download', cancelled: true });
    assert.equal(state.launches.length, 0);
    assert.deepEqual(state.finishes, []);
    state.emit('java-download-done', { cancelled: true });
    await pending;
    assert.equal(state.launches.length, 0);
    assert.equal(state.eventListeners.has('java-download-done'), false);
    assert.deepEqual(state.finishes.map(item => item.success), [false]);
    assert.doesNotMatch(state.toasts.join('\n'), /获取失败/);
  });
}

for (const cancelSucceeds of [true, false]) {
  test(`取消 Java 命令等待期间先收到成功，取消${cancelSucceeds ? '成功阻止启动' : '失败恢复启动'}`, async () => {
    const state = await javaDownloadCancellationContext();
    const tauri = await state.context.waitForTauri();
    const invoke = tauri.core.invoke;
    const cancellation = deferred();
    const started = deferred();
    tauri.core.invoke = (command, args) => {
      if (command === 'cancel_java_download') { started.resolve(); return cancellation.promise; }
      return invoke(command, args);
    };
    const { pending } = await state.start();
    const clicking = state.nodes.get('javaDownloadCancel').click();
    await started.promise;
    state.emit('java-download-done', { success: true, path: 'shared-java21' });
    assert.equal(state.launches.length, 0);
    if (cancelSucceeds) cancellation.resolve();
    else cancellation.reject(new Error('取消命令失败'));
    await clicking;
    if (cancelSucceeds) {
      assert.deepEqual(state.finishes, []);
      state.emit('java-download-done', { cancelled: true });
    }
    await pending;
    assert.equal(state.launches.length, cancelSucceeds ? 0 : 1);
    assert.deepEqual(state.finishes.map(item => item.success), [!cancelSucceeds]);
  });
}

for (const change of ['移除', '刷新']) {
  test('Java 准备期间' + change + '正版账号后，提交使用当前账号状态', async () => {
    const state = launchCredentialsContext({
      accounts: [{ uuid: 'a', name: '玩家甲', access_token: 'old-token' }], waitForJava: true,
    });
    const pending = state.context.window.launchMinecraftInstance();
    await state.javaStarted.promise;
    state.context.localStorage.setItem('msAccounts', JSON.stringify(change === '移除' ? []
      : [{ uuid: 'a', name: '玩家甲新名', access_token: 'new-token' }]));
    state.javaReady.resolve();
    await pending;
    if (change === '移除') {
      assert.equal(state.launches.length, 0);
      assert.match(state.toasts[0], /账号或登录模式已改变/);
    } else {
      assert.equal(state.launches[0].access_token, 'new-token');
      assert.equal(state.launches[0].player_name, '玩家甲新名');
    }
  });
}

test('窗口确认之前正常退出直接恢复启动按钮', async () => {
  const state = launchCredentialsContext({ launch: async () => ({ kind: 'game-exited', exit_code: 0 }) });
  await installGameLifecycleListeners(state);
  const modals = [];
  state.context.showCrashModal = (...args) => modals.push(args);

  await state.context.window.launchMinecraftInstance();

  assert.equal(state.button.innerHTML, '<span>启动游戏</span>');
  assert.equal(state.context.activeLaunchTask, null);
  assert.equal(state.context.isLaunching, false);
  assert.deepEqual(state.toasts, []);
  assert.deepEqual(modals, []);
});

for (const order of ['事件先到', '错误先到']) {
  test('窗口前崩溃的' + order + '时只显示一次诊断', async () => {
    let report;
    const state = launchCredentialsContext({ launch: async options => {
      report = { kind: 'game-crashed', version: options.version_name, launch_task_id: options.launch_task_id,
        exit_code: 1, diagnosis: '启动配置错误' };
      if (order === '事件先到') await state.eventListeners.get('game-crashed')({ payload: report });
      throw report;
    } });
    await installGameLifecycleListeners(state);
    const modals = [];
    state.context.showCrashModal = (...args) => modals.push(args);
    await state.context.window.launchMinecraftInstance();
    if (order === '错误先到') await state.eventListeners.get('game-crashed')({ payload: report });
    assert.equal(modals.length, 1);
    assert.match(modals[0][1], /启动配置错误/);
    assert.equal(state.toasts.length, 0);
    assert.equal(state.context.isLaunching, false);
  });
}

test('崩溃弹窗保留 Tab 焦点，Escape 取消 AI，迟到结果不能重新打开弹窗', async () => {
  const context = createContext();
  const response = deferred();
  const title = {};
  const close = { focus() { context.document.activeElement = this; } };
  const body = { focus() { context.document.activeElement = this; } };
  const modal = {
    isConnected: true,
    open: false,
    handlers: new Map(),
    showModal() { this.open = true; close.focus(); },
    addEventListener(type, callback) { this.handlers.set(type, callback); },
    removeEventListener(type) { this.handlers.delete(type); },
    close() { this.open = false; this.handlers.get('close')?.(); },
    querySelector: () => title,
  };
  const nodes = { crashModal: modal, crashModalTitle: title, crashModalVersion: {}, crashModalBody: body, crashModalClose: close };
  const toasts = [];
  const dismissals = [];
  let aiSignal;
  Object.assign(context, {
    document: { getElementById: id => nodes[id] || null },
    crashAnalysisSeq: 0, activeCrashAnalysisTask: null, reportedLaunchCrashes: new Set(),
    openAppModals: new Set(), deferredToasts: [],
    toastDismissals: new Set([{ pause: () => dismissals.push('暂停'), start: () => dismissals.push('恢复') }]),
    showToast: message => toasts.push(message),
    AbortController, console: { log() {} },
    escapeHtml: String, sanitizeCrashLog: String, getRequiredJavaMajor: () => 21,
    callAiApi: (...args) => { aiSignal = args.at(-1); return response.promise; },
  });
  context.localStorage.setItem('ai_api_key', 'test-key');
  context.localStorage.setItem('ai_api_url', 'https://example.invalid');
  loadFunctions(context, 'js/utils.js', ['openAppModal']);
  loadFunctions(context, 'js/pages/home.js', ['showCrashModal', 'handleGameCrash']);
  const analysis = context.handleGameCrash({ version: '整合包', exit_code: 1, log_tail: '崩溃日志' });
  assert.equal(modal.open, true);
  assert.equal(close.textContent, '取消分析');
  assert.deepEqual(dismissals, ['暂停']);
  context.deferredToasts.push({ message: '下载完成' });
  const tab = { key: 'Tab', preventDefault() {} };
  modal.onkeydown(tab);
  assert.equal(context.document.activeElement, body);
  modal.onkeydown({ ...tab, shiftKey: true });
  assert.equal(context.document.activeElement, close);
  modal.onclick({ target: body });
  assert.equal(modal.open, true);
  let prevented = false;
  modal.oncancel({ preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(aiSignal.aborted, true);
  assert.equal(modal.open, false);
  assert.deepEqual(dismissals, ['暂停', '恢复']);
  assert.deepEqual(toasts, ['下载完成']);
  response.resolve('迟到的分析结果');
  await analysis;
  assert.equal(modal.open, false);
  assert.doesNotMatch(body.innerHTML, /迟到的分析结果/);
});

test('退出事件先到时迟到的窗口超时不会改写已复位的启动按钮', async () => {
  const started = deferred();
  const timeout = deferred();
  const state = launchCredentialsContext({ launch: () => { started.resolve(); return timeout.promise; } });
  await installGameLifecycleListeners(state);
  const pending = state.context.window.launchMinecraftInstance();
  await started.promise;
  const { launch_task_id } = state.launches[0];
  await state.eventListeners.get('game-exited')({ payload: { launch_task_id, exit_code: 0 } });
  timeout.reject(new Error('等待游戏窗口超时'));
  await pending;
  assert.equal(state.button.innerHTML, '<span>启动游戏</span>');
  assert.equal(state.context.activeLaunchTask, null);
  assert.equal(state.context.isLaunching, false);
  assert.deepEqual(state.toasts, []);
});

test('旧目录收到规范化 Java 完成事件，使用后端已确认的路径', async () => {
  const state = await javaDownloadPollingContext();
  state.context.localStorage.setItem('gameDir', 'C:\\Games\\oaoi');
  state.context.ensureInstanceGameDirIdentity = async () => 'GAME-KEY';
  const { pending } = await state.start();
  state.emit('java-download-done', { gameDir: 'C:\\Games\\oaoi\\.minecraft', gameDirIdentity: 'OTHER-KEY',
    success: true, path: 'wrong-java' });
  assert.equal(state.launches.length, 0);
  const expectedPath = 'C:\\Games\\oaoi\\.minecraft\\runtime\\jre-21\\bin\\java.exe';
  state.emit('java-download-progress', { gameDir: 'C:\\Games\\oaoi\\.minecraft', gameDirIdentity: 'GAME-KEY',
    stage: 'done', path: expectedPath });
  assert.deepEqual(state.finishes, []);
  state.emit('java-download-done', { gameDir: 'C:\\Games\\oaoi\\.minecraft', gameDirIdentity: 'GAME-KEY',
    success: true, path: expectedPath });
  await pending;
  assert.equal(state.launches[0].java_path, expectedPath);
  assert.equal(state.intervals.size, 0);
});

test('Mod 更新进度不重读缓存，匹配目录身份的终态替代等待中的旧读取', async () => {
  const { context, applied } = modCacheContext();
  const previousRead = deferred();
  const reading = deferred();
  let reads = 0;
  let listener;
  const status = {};
  const identity = { name: '同名整合包', mcVersion: '1.21', loader: 'fabric', instanceIdentity: 'instance-identity' };
  Object.assign(context, { modUpdateCacheEventBound: false, modUpdateCacheEventBinding: null,
    document: { getElementById: id => id === 'modUpdateStatus' ? status : null } });
  context.instanceGameDirIdentities.set('directory-a', { key: 'GAME-KEY' });
  loadFunctions(context, 'js/pages/instance-detail.js', ['bindModUpdateCacheEvents']);
  context.waitForTauri = async () => ({
    event: { listen: async (_, callback) => { listener = callback; } },
    core: { invoke: async () => { reads++; reading.resolve(); return previousRead.promise; } },
  });
  const pending = context.loadModUpdateCache();
  await reading.promise;
  const common = { ...identity, gameDir: 'DIRECTORY-A\\.minecraft' };
  listener({ payload: { ...common, gameDirIdentity: 'GAME-KEY', status: 'working', message: '检查更新中' } });
  assert.equal(status.textContent, '检查更新中');
  const finalView = { ...identity, stale: false, refreshing: false, updates: [{ fileName: '当前.jar' }] };
  listener({ payload: { ...common, gameDirIdentity: 'GAME-KEY', instanceIdentity: 'retired', status: 'ready', view: finalView } });
  listener({ payload: { ...common, gameDirIdentity: 'OTHER-KEY', status: 'ready', view: finalView } });
  assert.equal(applied.length, 0);
  listener({ payload: { ...common, gameDirIdentity: 'GAME-KEY', status: 'ready', view: finalView } });
  previousRead.resolve({ ...identity, refreshing: true });
  await pending;
  assert.deepEqual(applied, [finalView]);
  assert.equal(reads, 1);
});

test('同目录并发扫描共用请求，安装后的刷新可取得新快照', async () => {
  const context = createContext();
  const oldRequest = deferred();
  const newRequest = deferred();
  const calls = [];
  const tauri = { core: { invoke: (command, args) => {
    calls.push({ command, args });
    return calls.length === 1 ? oldRequest.promise : newRequest.promise;
  } } };
  context.instanceGameDirIdentities.set('C:\\Games', { key: 'WINDOWS-SAME-DIRECTORY' });
  context.instanceGameDirIdentities.set('c:\\games\\.minecraft', { key: 'WINDOWS-SAME-DIRECTORY' });
  const original = context.requestInstalledVersions(tauri, 'C:\\Games');
  const duplicate = context.requestInstalledVersions(tauri, 'c:\\games\\.minecraft');
  const fresh = context.requestInstalledVersions(tauri, 'C:\\Games', true);
  assert.equal(duplicate, original);
  assert.notEqual(fresh, original);
  let originalResolved = false;
  void original.then(() => { originalResolved = true; });
  oldRequest.resolve([]);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(originalResolved, false);
  assert.equal(context.requestInstalledVersions(tauri, 'C:\\Games'), fresh);
  const latest = [{ name: '刚安装的版本' }];
  newRequest.resolve(latest);
  assert.deepEqual(await Promise.all([original, duplicate, fresh]), [latest, latest, latest]);
  assert.equal(calls.length, 2);
});

test('已返回的新实例扫描仍能替代晚到的旧扫描', async () => {
  const context = createContext();
  const old = deferred();
  const freshVersions = [{ name: '同名实例', java_major: 21 }];
  let reads = 0;
  const tauri = { core: { invoke: () => (++reads === 1 ? old.promise : freshVersions) } };
  const launching = context.requestInstalledVersions(tauri, 'game');
  const refreshed = context.requestInstalledVersions(tauri, 'game', true);
  assert.equal(await refreshed, freshVersions);
  old.resolve([{ name: '同名实例', java_major: 8 }]);
  assert.equal(await launching, freshVersions);
});

test('切换 Fabric 实例后，候选加载期间不能提交上一实例的目标', async () => {
  const context = createContext();
  const nextVersions = deferred();
  const button = { dataset: {} };
  Object.assign(context, {
    currentDetailInstance: '旧实例', currentDetailInfo: { loader_type: 'fabric', loader_version: '0.16.0', mc_version: '1.20.1' },
    fabricUpgradeCandidate: null, fabricUpgradeSeq: 0, fabricUpgradeRunning: false,
    document: { getElementById: () => button },
    waitForTauri: async () => ({ core: { invoke: (_, args) => args.mcVersion === '1.20.1' ? ['0.17.1'] : nextVersions.promise } }),
    showConfirm: () => assert.fail('未核实候选时不得确认升级'),
  });
  context.localStorage.setItem('gameDir', 'C:\\Games');
  loadFunctions(context, 'js/pages/instance-detail.js', ['isCurrentDetailContext', 'setFabricUpgradeButton',
    'compareFabricLoaderVersions', 'pickFabricUpgradeTarget', 'refreshFabricUpgradeButton', 'upgradeCurrentFabricLoader']);
  await context.refreshFabricUpgradeButton();
  assert.equal(button.dataset.targetLoader, '0.17.1');
  context.currentDetailInstance = '新实例';
  context.currentDetailInfo = { loader_type: 'fabric', loader_version: '0.17.1', mc_version: '1.21.1' };
  const pending = context.refreshFabricUpgradeButton();
  assert.equal(button.hidden, true);
  await context.upgradeCurrentFabricLoader();
  nextVersions.resolve(['0.18.0']);
  await pending;
  assert.equal(button.dataset.targetLoader, '0.18.0');
});

test('整合包选择 CurseForge 时不会混用 Modrinth 的地址或校验', async () => {
  const context = createContext();
  let html;
  let request;
  const button = { dataset: { index: '0', artifact: '1' }, textContent: 'CurseForge',
    addEventListener: (_, callback) => { button.click = callback; } };
  const list = { insertAdjacentHTML: (_, value) => { html = value; }, querySelectorAll: () => [button] };
  Object.assign(context, {
    document: { getElementById: id => id === 'modpackVersionList' ? list : null },
    modpackVersionState: { versions: [], offset: 0, rowIndexes: new Map(), seenVersionKeys: new Set() },
    escapeHtml: String, formatFileSize: () => '',
    acquireInstallEventName: () => true, releaseInstallEventName() {}, createUiTaskId: () => 'two-source',
    createInstallCancelController: () => ({}),
    waitForTauri: async () => ({ event: { listen: async () => () => {} }, core: { invoke: async (command, args) => {
      if (command === 'game_download_requires_account') return false;
      assert.equal(command, 'install_modpack_direct');
      request = args;
    } } }),
  });
  loadFunctions(context, 'js/pages/modpack.js', ['getModpackVersionArtifacts', 'appendModpackVersions', 'renderModpackVersionRow', 'bindModpackVersionInstallButtons']);
  context.appendModpackVersions([{ version_id: 'same', artifacts: [
    { source: 'modrinth', download_url: 'https://example.invalid/mr', file_name: 'mr.mrpack', file_size: 8, sha1: 'mr' },
    { source: 'curseforge', download_urls: ['https://example.invalid/cf'], file_name: 'cf.zip', file_size: 21, sha1: 'cf' },
  ] }]);
  assert.match(html, /Modrinth/);
  assert.match(html, /CurseForge/);
  await button.click();
  assert.equal(request.downloadUrl, 'https://example.invalid/cf');
  assert.deepEqual(Array.from(request.downloadUrls), ['https://example.invalid/cf']);
  assert.equal(request.fileName, 'cf.zip');
  assert.equal(request.expectedSize, 21);
  assert.equal(request.expectedSha1, 'cf');
});

test('整合包空页补全旧行后暂停，继续加载时使用原会话和偏移', async () => {
  const context = createContext();
  const row = { outerHTML: '' };
  const controls = () => ({ disabled: false, classList: { toggle() {} } });
  const list = {
    innerHTML: '', insertAdjacentHTML() {},
    querySelector: selector => selector === '[data-version-index="0"]' ? row : null,
    querySelectorAll: () => [],
  };
  const mr = { source: 'modrinth', download_url: 'https://example.test/mr', file_name: 'mr.mrpack' };
  const cf = { source: 'curseforge', download_url: 'https://example.test/cf', file_name: 'cf.zip' };
  const first = { version_id: 'same', version_name: '版本一', artifacts: [mr] };
  const calls = [];
  const statuses = [];
  Object.assign(context, {
    document: { getElementById: id => id === 'modpackVersionList' ? list : null },
    modpackVersionState: { projectId: 'both', source: 'both', querySessionId: 'session', offset: 0,
      loading: false, noMore: false, requestId: 1, versions: [], rowIndexes: new Map(), seenVersionKeys: new Set() },
    modpackVersionRetry: controls(), modpackVersionMore: controls(),
    MAX_CONSECUTIVE_DUPLICATE_VERSION_PAGES: 5,
    escapeHtml: String, formatFileSize: () => '', renderModpackVersionStatus: message => statuses.push(message),
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      calls.push({ command, ...args });
      return args.offset === 0
        ? { versions: [first], updatedVersions: [], sourceErrors: [], hasMore: true, nextOffset: 1 }
        : { versions: [], updatedVersions: [{ offset: 0, version: { ...first, artifacts: [mr, cf] } }],
          sourceErrors: [{ source: 'modrinth', message: '暂时不可用' }], hasMore: calls.length === 2,
          nextOffset: 1 };
    } } }),
  });
  loadFunctions(context, 'js/pages/modpack.js', ['loadMoreModpackVersions', 'applyModpackVersionPatches',
    'getModpackVersionArtifacts', 'appendModpackVersions', 'renderModpackVersionRow', 'bindModpackVersionInstallButtons']);
  await context.loadMoreModpackVersions({ initial: true });
  await context.loadMoreModpackVersions();
  assert.deepEqual(calls.map(call => [call.offset, call.includePageInfo, call.querySessionId]),
    [[0, true, 'session'], [1, true, 'session']]);
  assert.equal(context.modpackVersionState.versions.length, 1);
  assert.match(row.outerHTML, /Modrinth/);
  assert.match(row.outerHTML, /CurseForge/);
  assert.match(statuses.at(-1), /Modrinth.*暂时不可用/);
  assert.equal(context.modpackVersionState.noMore, false);
  assert.equal(context.modpackVersionMore.disabled, false);
  await context.loadMoreModpackVersions();
  assert.equal(calls.length, 3);
  assert.equal(calls[2].offset, 1);
  assert.equal(calls[2].querySessionId, 'session');
  assert.equal(context.modpackVersionState.noMore, true);
});

test('整合包版本会话失效后换编号，从第一页清除旧行和来源补丁', async () => {
  const context = createContext();
  const list = recoveryUiNode();
  const modal = recoveryUiNode();
  const title = recoveryUiNode();
  modal.open = true;
  const state = {
    projectId: 'project', source: 'modrinth', title: '整合包', querySessionId: 'old-session',
    offset: 1, loading: false, noMore: false, requestId: 1,
    versions: [{ version: { version_id: 'old-row' }, artifacts: [] }],
    rowIndexes: new Map([[0, 0]]), seenVersionKeys: new Set(['old-row']),
  };
  const calls = [];
  const fresh = { version_id: 'new-row', version_name: '新版本',
    download_url: 'https://example.test/new.mrpack', file_name: 'new.mrpack' };
  const nodes = new Map([['modpackVersionList', list], ['modpackVersionModal', modal],
    ['modpackVersionTitle', title]]);
  list.innerHTML = '旧行';
  Object.assign(context, {
    document: { getElementById: id => nodes.get(id) || null },
    modpackVersionState: state, modpackVersionRetry: recoveryUiNode(), modpackVersionMore: recoveryUiNode(),
    MAX_CONSECUTIVE_DUPLICATE_VERSION_PAGES: 5, escapeHtml: String, formatFileSize: () => '',
    renderModpackVersionStatus() {},
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      assert.equal(command, 'get_modpack_versions');
      calls.push({ ...args });
      return args.querySessionId === 'old-session' ? {
        resetRequired: true, versions: [], updatedVersions: [{ offset: 0, version: { version_name: '旧补丁' } }],
        sourceErrors: [], hasMore: false, nextOffset: 1,
      } : { versions: [fresh], updatedVersions: [], sourceErrors: [], hasMore: false, nextOffset: 1 };
    } } }),
  });
  loadFunctions(context, 'js/pages/modpack.js', ['showModpackVersionModal', 'loadMoreModpackVersions',
    'applyModpackVersionPatches', 'getModpackVersionArtifacts', 'appendModpackVersions',
    'renderModpackVersionRow', 'bindModpackVersionInstallButtons']);
  await context.loadMoreModpackVersions();
  assert.deepEqual(calls.map(call => call.offset), [1, 0]);
  assert.notEqual(calls[1].querySessionId, calls[0].querySessionId);
  assert.deepEqual(Array.from(state.versions, row => row.version.version_id), ['new-row']);
  assert.match(list.innerHTML, /新版本/);
  assert.doesNotMatch(list.innerHTML, /旧行|旧补丁/);
});

test('整合包原生版本弹窗取消后恢复安装按钮焦点，忽略迟到的版本列表', async () => {
  const context = createContext();
  const modal = recoveryUiNode();
  const opener = recoveryUiNode();
  const projects = recoveryUiNode();
  const versions = recoveryUiNode();
  const cancel = recoveryUiNode();
  const search = recoveryUiNode();
  const reply = deferred();
  const requested = deferred();
  const nodes = new Map([
    ['modpackList', projects], ['modpackSearchBtn', search],
    ['modpackVersionModal', modal], ['modpackVersionList', versions],
    ['modpackVersionTitle', recoveryUiNode()], ['modpackVersionCancel', cancel],
  ]);
  const document = { activeElement: null, getElementById: id => nodes.get(id) || null };
  opener.dataset = { projectId: 'pack', source: 'modrinth', title: '测试包' };
  opener.focus = () => { document.activeElement = opener; };
  versions.closest = () => null;
  projects.querySelectorAll = selector => selector.startsWith('.modpack-install-btn') ? [opener] : [];
  modal.showModal = function () {
    this.open = true;
    this.previousFocus = document.activeElement;
    document.activeElement = cancel;
  };
  modal.close = function () {
    this.open = false;
    this.previousFocus?.focus();
    this.handlers.get('close')?.();
  };
  Object.assign(context, {
    document, escapeHtml: String, formatDownloads: String,
    waitForTauri: async () => ({ core: { invoke: async command => {
      if (command === 'search_modpacks') return {
        projects: [{ project_id: 'pack', source: 'modrinth', title: '测试包' }],
        sourceErrors: [], hasMore: false, nextCursor: {},
      };
      assert.equal(command, 'get_modpack_versions');
      requested.resolve();
      return reply.promise;
    } } }),
  });
  loadFunctions(context, 'js/utils.js', ['getSourceInfo']);
  loadFunctions(context, 'js/pages/modpack.js', ['normalizeModpackIconUrls', 'renderModpackIcon',
    'getModpackProjectIdentityKeys', 'mergeModpackProject', 'initModpackTab']);
  context.initModpackTab();
  search.handlers.get('click')();
  await new Promise(resolve => setImmediate(resolve));
  const pending = opener.handlers.get('click')({ stopPropagation() {} });
  await requested.promise;
  assert.equal(modal.open, true);
  assert.equal(document.activeElement, cancel);
  modal.handlers.get('cancel')({ preventDefault() {} });
  assert.equal(modal.open, false);
  assert.equal(document.activeElement, opener);
  const closedContent = versions.innerHTML;
  reply.resolve({ versions: [], updatedVersions: [], sourceErrors: [], hasMore: false, nextOffset: 0 });
  await pending;
  assert.equal(versions.innerHTML, closedContent);
});

test('整合包同名同作者时仍按各自平台项目 ID 去重', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/modpack.js', ['getModpackProjectIdentityKeys']);
  const common = { title: '测试包', slug: 'example', author: '作者', project_id: 'same-id' };
  const keys = pack => Array.from(context.getModpackProjectIdentityKeys(pack));
  assert.deepEqual(keys({ ...common, source: 'modrinth' }), ['mr:same-id']);
  assert.deepEqual(keys({ ...common, source: 'curseforge' }), ['cf:same-id']);
  assert.deepEqual(keys({ ...common, source: 'both', mr_project_id: 'mr', cf_project_id: '17' }),
    ['mr:mr', 'cf:17']);
});

test('整合包项目短页仍按健康源游标继续，重试清除同词的单源失败', async () => {
  const context = createContext();
  const list = recoveryUiNode();
  const button = recoveryUiNode();
  const retry = recoveryUiNode();
  const input = { value: '同一个整合包', addEventListener() {} };
  const more = recoveryUiNode();
  list.querySelector = selector => {
    if (selector === '.modpack-search-feedback') {
      return { remove() {
        const start = list.innerHTML.indexOf('<div class="dl-loading modpack-search-feedback">');
        if (start >= 0) list.innerHTML = list.innerHTML.slice(0, start);
      } };
    }
    if (selector === '.modpack-load-more') return { remove() {
      list.innerHTML = list.innerHTML.replace('<div class="dl-loading modpack-load-more">加载更多...</div>', '');
    } };
    if (selector === '.modpack-search-retry') return retry;
    if (selector === '.modpack-search-more') return more;
    return null;
  };
  const requests = [];
  const nodes = new Map([['modpackList', list], ['modpackSearchBtn', button], ['modpackSearch', input]]);
  const page = (title, sourceErrors, modrinth) => ({
    projects: [{ project_id: title, source: 'modrinth', title }],
    sourceErrors, hasMore: modrinth !== null, nextCursor: { modrinth, curseforge: null },
  });
  const firstError = [{ source: 'curseforge', message: '来源不可用' }];
  Object.assign(context, {
    document: { getElementById: id => nodes.get(id) || null }, escapeHtml: String, formatDownloads: () => '',
    waitForTauri: async () => ({ core: { invoke: async (command, args) => {
      assert.equal(command, 'search_modpacks');
      assert.equal(args.includePageInfo, true);
      requests.push({ ...args });
      if (requests.length === 1) return page('第一页', firstError, 4);
      if (requests.length === 2) return page('第二页', [], null);
      return page('重试结果', [], null);
    } } }),
  });
  loadFunctions(context, 'js/utils.js', ['getSourceInfo']);
  loadFunctions(context, 'js/pages/modpack.js', ['normalizeModpackIconUrls', 'renderModpackIcon',
    'getModpackProjectIdentityKeys', 'mergeModpackProject', 'initModpackTab']);
  context.initModpackTab();
  const flush = () => new Promise(resolve => setImmediate(resolve));
  button.handlers.get('click')();
  await flush();
  assert.match(list.innerHTML, /第一页/);
  assert.match(list.innerHTML, /CurseForge.*来源不可用/);
  assert.match(list.innerHTML, /加载更多/);
  await more.handlers.get('click')();
  assert.deepEqual({ ...requests[1].cursor }, { modrinth: 4, curseforge: null });
  assert.match(list.innerHTML, /第二页/);
  assert.match(list.innerHTML, /CurseForge.*来源不可用/);
  assert.doesNotMatch(list.innerHTML, /加载更多/);
  await retry.handlers.get('click')();
  assert.equal(requests[2].query, input.value);
  assert.equal(requests[2].cursor, undefined);
  assert.match(list.innerHTML, /重试结果/);
  assert.doesNotMatch(list.innerHTML, /第一页|第二页|来源不可用/);
});

test('启动器更新按后端的新版本判断确认，并提交同一版本号', async () => {
  const context = createContext();
  const commands = [];
  const confirmations = [];
  const toasts = [];
  let newer = true;
  let onWaiting;
  let cleaned = 0;
  const cleanupWarnings = [];
  Object.assign(context, {
    updateCheckInFlight: false,
    document: { getElementById: () => null },
    console: { warn: (...args) => cleanupWarnings.push(args) },
    sessionStorage: { getItem: () => null },
    showConfirm: async message => { confirmations.push(message); return true; },
    showToast: message => toasts.push(message),
    waitForTauri: async () => ({
      core: { invoke: async (command, args) => {
        commands.push({ command, args });
        if (command === 'get_app_version') return '1.2.9-rc.1';
        if (command === 'get_update_manifest') {
          return { version: '1.2.9', url: 'https://example.test/oaoi.exe', newer_than_current: newer };
        }
        assert.equal(command, 'install_update');
        onWaiting({ payload: { message: '等待写盘任务' } });
      } },
      event: { listen: async (name, callback) => {
        assert.equal(name, 'update-waiting-for-file-tasks');
        onWaiting = callback;
        return async () => {
          cleaned++;
          throw new Error('模拟注销失败');
        };
      } },
    }),
  });
  loadFunctions(context, 'js/main.js', ['checkForUpdates', 'runUpdateCheck', 'fetchUpdateManifest']);
  await context.checkForUpdates();
  assert.match(confirmations[0], /当前版本 1\.2\.9-rc\.1/);
  assert.equal(commands.find(call => call.command === 'install_update').args.version, '1.2.9');
  assert.equal(toasts.at(-1), '等待写盘任务');
  assert.equal(cleaned, 1);
  assert.match(cleanupWarnings[0][0], /清理等待提示失败/);
  newer = false;
  await context.checkForUpdates();
  assert.equal(confirmations.length, 1);
});

test('关于页手动检查更新与自动检查共用请求，允许重查已跳过的版本', async () => {
  const context = createContext();
  const button = recoveryUiNode();
  const page = recoveryUiNode();
  const pendingManifest = deferred();
  const confirmations = [];
  const toasts = [];
  const update = { version: '1.3.0', url: 'https://example.test/oaoi.exe', newer_than_current: true };
  let requests = 0;
  Object.assign(context, {
    updateCheckInFlight: false,
    document: {
      getElementById: id => ({ pageAbout: page, checkForUpdatesBtn: button }[id] || null),
      querySelector: () => null, querySelectorAll: () => [],
    },
    sessionStorage: { getItem: () => update.version, setItem() {} },
    showConfirm: async message => { confirmations.push(message); return false; },
    showToast: message => toasts.push(message),
    waitForTauri: async () => ({ core: { invoke: async command => {
      if (command === 'get_app_version') return '1.2.9';
      assert.equal(command, 'get_update_manifest');
      if (++requests === 1) return pendingManifest.promise;
      if (requests === 2) return update;
      throw new Error('模拟更新源不可用');
    } } }),
  });
  loadFunctions(context, 'js/main.js', ['checkForUpdates', 'runUpdateCheck', 'fetchUpdateManifest']);
  loadFunctions(context, 'js/pages/about.js', ['initAboutPage']);
  context.initAboutPage();
  const click = button.handlers.get('click');
  const automatic = context.checkForUpdates();
  assert.equal(button.disabled, true);
  await click();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(requests, 1);
  pendingManifest.resolve(update);
  await automatic;
  assert.equal(confirmations.length, 0);
  await click();
  assert.equal(confirmations.length, 1);
  assert.match(confirmations[0], /1\.3\.0/);
  assert.equal(button.disabled, false);
  await click();
  assert.match(toasts[0], /模拟更新源不可用/);
  assert.equal(button.disabled, false);
});

test('多项下载失败各自保留详情并可单独清除', () => {
  const context = createContext();
  const records = [];
  const toasts = [];
  const history = { hidden: true, querySelectorAll: () => records, querySelector: () => records[0],
    appendChild: node => records.push(node) };
  Object.assign(context, {
    document: { getElementById: () => history, createElement: () => ({
      dataset: {}, attrs: {}, setAttribute(name, value) { this.attrs[name] = value; },
      append(...children) { this.children = children; },
      remove() { records.splice(records.indexOf(this), 1); },
      addEventListener(_, listener) { this.click = listener; },
    }) },
    showToast: message => toasts.push(message),
  });
  context.reportDownloadFailure('first', '第一项失败', '依赖缺失');
  context.reportDownloadFailure('first', '重复事件', '另一次反馈');
  context.reportDownloadFailure('second', '第二项失败', '文件占用');
  assert.equal(toasts.length, 2);
  assert.equal(history.hidden, false);
  assert.deepEqual(records.map(record => record.children[1].textContent), ['依赖缺失', '文件占用']);
  assert.ok(records.every(record => Object.hasOwn(record.children[1].attrs, 'data-copyable-text')
    && record.children[1].tabIndex === 0));
  records[0].children[2].click();
  assert.equal(records[0].children[0].textContent, '第二项失败');
  records[0].children[2].click();
  assert.equal(history.hidden, true);
});

test('长运行日志按脱敏后的文本保留尾部，报告仍保留开头', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/home.js', ['sanitizeCrashLog']);
  const log = '崩溃摘要\n' + '普通日志\n'.repeat(15000) + 'accessToken=sample-secret\n程序退出前错误';
  const tail = context.sanitizeCrashLog(log, 60000, { keepTail: true });
  assert.match(tail, /程序退出前错误$/);
  assert.match(tail, /accessToken=\[已脱敏\]/);
  assert.doesNotMatch(tail, /sample-secret|崩溃摘要/);
  const report = context.sanitizeCrashLog(log);
  assert.match(report, /^崩溃摘要/);
  assert.doesNotMatch(report, /程序退出前错误/);
});

test('背景迁移遭遇配额限制时继续使用唯一的旧图片', () => {
  const context = createContext();
  const oldImage = 'data:image/png;base64,old';
  const nodes = new Map(['diyCustomBg', 'diyCustomBgPreview', 'diyCustomBgFile', 'globalBgImg'].map(id => [id, recoveryUiNode()]));
  Object.assign(context, {
    console: { warn() {} }, window: { addEventListener() {}, removeEventListener() {} },
    document: { documentElement: recoveryUiNode(), getElementById: id => nodes.get(id) || null,
      createElement: () => recoveryUiNode(), querySelector: () => null,
      querySelectorAll: selector => selector === '.diy-bg-item' ? [nodes.get('diyCustomBg')] : [] },
  });
  context.localStorage.setItem('diy_bgImage', oldImage);
  const save = context.localStorage.setItem;
  context.localStorage.setItem = (key, value) => {
    if (key === 'diy_customBgImage') throw new Error('存储配额不足');
    save(key, value);
  };
  loadFunctions(context, 'js/pages/diy.js', ['initDiyPage']);
  context.initDiyPage();
  assert.equal(context.localStorage.getItem('diy_bgImage'), oldImage);
  assert.equal(context.localStorage.getItem('diy_customBgImage'), null);
  assert.equal(nodes.get('globalBgImg').src, oldImage);
  assert.equal(nodes.get('diyCustomBgPreview').src, oldImage);
});

test('AI 日志脱敏隐藏常见服务器连接行的域名和端口', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/home.js', ['sanitizeCrashLog']);
  assert.equal(context.sanitizeCrashLog('[23:18:36] [Render thread/INFO]: Connecting to private-realm.example, 25565'),
    '[23:18:36] [Render thread/INFO]: Connecting to [服务器地址]');
});

test('AI 日志脱敏隐藏带空格和撇号的 Windows 用户目录', () => {
  const context = createContext();
  loadFunctions(context, 'js/pages/home.js', ['sanitizeCrashLog']);
  const sanitized = context.sanitizeCrashLog([
    "无法读取 C:\\Users\\Alex O'Connor\\AppData\\错误日志.txt",
    '请检查 "D:\\游戏目录\\Test Name\\details.log" 后重试',
    '原因：缺少依赖',
  ].join('\n'));
  assert.doesNotMatch(sanitized, /Alex|Connor|Test Name|details\.log/);
  assert.match(sanitized, /后重试/);
  assert.match(sanitized, /原因：缺少依赖/);
});
