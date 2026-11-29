const assert = require('node:assert/strict');
const test = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function loadFunctions(context, relativePath, names) {
  const source = fs.readFileSync(path.join(__dirname, '..', relativePath), 'utf8');
  for (const name of names) {
    const match = source.match(new RegExp(`^(?:async )?function ${name}\\([\\s\\S]*?^}`, 'm'));
    assert.ok(match, `缺少生产函数 ${name}`);
    vm.runInContext(match[0], context, { filename: relativePath });
  }
}

async function fabricButton(current, versions) {
  const button = { dataset: {} };
  const context = vm.createContext({
    console, fabricUpgradeSeq: 0, fabricUpgradeRunning: false, fabricUpgradeCandidate: null,
    currentDetailInstance: '实例',
    currentDetailInfo: { loader_type: 'fabric', loader_version: current, mc_version: '1.21.1' },
    localStorage: { getItem: () => 'C:/Games' },
    document: { getElementById: () => button },
    waitForTauri: async () => ({ core: { invoke: async command => {
      assert.equal(command, 'get_fabric_versions');
      return versions;
    } } }),
  });
  loadFunctions(context, 'js/pages/instance-detail.js', [
    'compareFabricLoaderVersions', 'pickFabricUpgradeTarget',
    'setFabricUpgradeButton', 'refreshFabricUpgradeButton', 'isCurrentDetailContext',
  ]);
  await context.refreshFabricUpgradeButton();
  return button;
}

test('旧镜像列表不显示Fabric降级按钮', async () => {
  const button = await fabricButton('0.17.2', ['0.16.14', '0.16.13']);
  assert.equal(button.hidden, true);
  assert.equal(button.dataset.targetLoader, '');
});

test('无序镜像列表选择真正最高的新版本', async () => {
  const button = await fabricButton('0.17.2', ['0.16.14', '0.17.9', 'broken', '0.17.10', '0.17.3']);
  assert.equal(button.hidden, false);
  assert.equal(button.dataset.targetLoader, '0.17.10');
});

test('Fabric 只能取得镜像版本时显示原因并禁止升级', async () => {
  const message = 'Fabric 官方配置暂不可用';
  const button = await fabricButton('0.17.2', { versions: ['0.18.0'], message });
  assert.equal(button.hidden, false);
  assert.equal(button.disabled, true);
  assert.equal(button.title, message);
  assert.equal(button.dataset.targetLoader, '');
});

test('正式版不会被同号预发布替换，预发布可以升正式版', async () => {
  assert.equal((await fabricButton('0.17.0', ['0.17.0-beta.10'])).hidden, true);
  assert.equal((await fabricButton('0.17.0-beta.2', ['0.17.0-beta.10', '0.17.0'])).dataset.targetLoader, '0.17.0');
});

test('相同版本的构建号变化以及未知当前版本不触发升级', async () => {
  assert.equal((await fabricButton('0.17.0+local', ['0.17.0+mirror'])).hidden, true);
  assert.equal((await fabricButton('custom', ['0.17.0'])).hidden, true);
});

function playerNameSettings(mode) {
  const storage = new Map([['playerName', 'OldName'], ['loginMode', mode]]);
  const updates = [];
  let change;
  const input = { value: '', addEventListener: (name, callback) => {
    assert.equal(name, 'change');
    change = callback;
  } };
  const context = vm.createContext({
    document: { getElementById: () => input },
    localStorage: {
      getItem: key => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, value),
      removeItem: key => storage.delete(key),
    },
    updateSidebarPlayer: (name, uuid) => updates.push([name, uuid]),
  });
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/settings.js'), 'utf8');
  const start = source.indexOf('  // 玩家名（离线模式 fallback）');
  const end = source.indexOf('  // ===== 多账号管理 =====', start);
  assert.ok(start >= 0 && end > start);
  vm.runInContext(source.slice(start, end), context);
  return { input, storage, updates, change: () => change() };
}

test('清空离线昵称同时清除旧存储并刷新侧栏', () => {
  const state = playerNameSettings('offline');
  assert.equal(state.input.value, 'OldName');
  state.input.value = '   ';
  state.change();
  assert.equal(state.storage.has('playerName'), false);
  assert.deepEqual(state.updates, [['', null]]);
});

test('正版模式清空离线昵称不覆盖当前正版侧栏', () => {
  const state = playerNameSettings('online');
  state.input.value = '';
  state.change();
  assert.equal(state.storage.has('playerName'), false);
  assert.deepEqual(state.updates, []);
});

test('修改非空昵称继续保存裁剪后的名称', () => {
  const state = playerNameSettings('offline');
  state.input.value = ' NewName ';
  state.change();
  assert.equal(state.storage.get('playerName'), 'NewName');
  assert.deepEqual(state.updates, [['NewName', null]]);
});

function javaSearchSettings({ quickScan = false } = {}) {
  const button = { textContent: '全盘查找', addEventListener: (_, fn) => { button.click = fn; } };
  const display = { textContent: '已选 Java' };
  const list = { innerHTML: '当前列表' };
  const scans = [];
  const cancelledIds = [];
  const cache = new Map();
  const storage = new Map([['gameDir', '当前目录']]);
  const opened = [];
  const warnings = [];
  const handlers = new Map();
  const refreshedDirectories = [];
  const context = vm.createContext({
    console: { warn() {} },
    javaAutoBtn: button,
    javaPathDisplay: display,
    javaResultsList: list,
    javaSelectionRevision: 0,
    localStorage: {
      getItem: key => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, value),
      removeItem: key => storage.delete(key),
    },
    cachedJavaSupportsRecommended: () => !quickScan,
    resolveRecommendedJavaMajor: () => 21,
    createUiTaskId: () => `test-${scans.length + 1}`,
    refreshJavaRecommendationDisplay() { refreshedDirectories.push(storage.get('gameDir')); },
    getCachedJavaList: dir => cache.get(dir) || [],
    saveCachedJavaList: (javas, dir) => cache.set(dir, [...javas]),
    renderJavaList: javas => { list.innerHTML = javas.map(java => java.path).join(', '); },
    setJavaResultsOpen: open => opened.push(open),
    sanitizeUiError: error => error.message,
    showToast: message => warnings.push(message),
    document: { addEventListener: (name, fn) => { handlers.set(name, fn); } },
    waitForTauri: async () => ({ core: { invoke(command, request) {
      if (command === 'cancel_find_java') {
        cancelledIds.push(request.searchId);
        return Promise.resolve();
      }
      assert.equal(command, 'find_java');
      return new Promise((resolve, reject) => scans.push({ ...request, resolve, reject }));
    } } }),
  });
  loadFunctions(context, 'js/pages/settings.js', ['selectJavaSearchPath']);
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/settings.js'), 'utf8');
  const start = source.indexOf('  let activeJavaSearch = null;');
  const end = source.indexOf("  document.getElementById('versionSelector')?.addEventListener('change'", start);
  assert.ok(start >= 0 && end > start);
  vm.runInContext(source.slice(start, end), context);
  return {
    button, display, list, scans, cancelledIds, cache, opened, warnings, refreshedDirectories,
    setDirectory: dir => storage.set('gameDir', dir),
    reloadInstances: () => handlers.get('oaoi:instances-loaded')({ detail: { gameDir: storage.get('gameDir') } }),
    runtimeSelected: gameDir => handlers.get('oaoi:java-runtime-selected')({ detail: { gameDir } }),
  };
}

const flushJavaSearch = () => new Promise(setImmediate);

test('Java 全盘查找可取消，迟到结果不覆盖新查找', async () => {
  const { button, display, list, scans, cancelledIds, cache, opened } = javaSearchSettings();

  button.click();
  await flushJavaSearch();
  assert.equal(button.textContent, '取消查找');
  assert.equal(scans.length, 1);
  assert.equal(scans[0].deepScan, true);
  assert.equal(display.textContent, '已选 Java');
  assert.equal(list.innerHTML, '当前列表');
  button.click();
  assert.equal(button.textContent, '全盘查找');
  assert.equal(display.textContent, '已选 Java');
  assert.deepEqual(cancelledIds, [scans[0].searchId]);

  button.click();
  await flushJavaSearch();
  assert.equal(scans.length, 2);
  scans[0].resolve([{ path: '已取消的 Java' }]);
  await flushJavaSearch();
  assert.equal(cache.size, 0);
  assert.equal(button.textContent, '取消查找');

  const selected = { path: '新任务的 Java', major: 21, is_64_bit: true };
  scans[1].resolve([selected]);
  await flushJavaSearch();
  assert.deepEqual(cache.get('当前目录'), [selected]);
  assert.equal(display.textContent, '新任务的 Java');
  assert.equal(button.textContent, '全盘查找');
  assert.deepEqual(opened, [true]);
});

test('Java 后台快查期间点一次就开始全盘查找，快查补充结果且保留便携 Java', async () => {
  const { button, scans, cancelledIds, cache, display, list, opened, warnings, reloadInstances } = javaSearchSettings({ quickScan: true });
  await flushJavaSearch();
  assert.equal(scans[0].deepScan, false);
  assert.equal(button.textContent, '全盘查找');
  button.click();
  await flushJavaSearch();
  assert.deepEqual(cancelledIds, [scans[0].searchId]);
  assert.equal(scans[1].deepScan, true);
  const portable = { path: 'E:\\java\\21java\\bin\\java.exe', major: 21, is_64_bit: true, requires_confirmation: true };
  scans[1].resolve([portable]);
  scans[0].resolve([{ path: '过期快查结果' }]);
  await flushJavaSearch();
  assert.deepEqual(cache.get('当前目录'), [portable]);
  assert.equal(display.textContent, '未选择');
  assert.deepEqual(opened, [true]);

  reloadInstances();
  await flushJavaSearch();
  assert.equal(scans[2].deepScan, false);
  const trusted = { path: 'C:\\jdk\\bin\\java.exe', major: 21, is_64_bit: true };
  scans[2].resolve([trusted]);
  await flushJavaSearch();
  assert.deepEqual(cache.get('当前目录'), [portable, trusted]);
  assert.equal(display.textContent, trusted.path);
  const previousList = list.innerHTML;
  button.click();
  await flushJavaSearch();
  scans[3].reject(new Error('磁盘访问失败'));
  await flushJavaSearch();
  assert.deepEqual(cache.get('当前目录'), [portable, trusted]);
  assert.equal(list.innerHTML, previousList);
  assert.deepEqual(warnings, ['全盘查找失败：磁盘访问失败']);
});

test('Java 查找过程中切换游戏目录，迟到的受管运行环境不会进入新目录列表', async () => {
  const { button, scans, cancelledIds, cache, setDirectory, reloadInstances } = javaSearchSettings();
  button.click();
  await flushJavaSearch();
  setDirectory('新目录');
  reloadInstances();
  assert.deepEqual(cancelledIds, [scans[0].searchId]);
  assert.equal(button.textContent, '全盘查找');
  scans[0].resolve([{ path: '当前目录\\runtime\\java.exe' }]);
  await flushJavaSearch();
  assert.equal(cache.size, 0);
});

test('自动选用 Java 后只刷新当前游戏目录的设置列表', () => {
  const { runtimeSelected, refreshedDirectories } = javaSearchSettings();
  runtimeSelected('之前目录');
  assert.deepEqual(refreshedDirectories, []);
  runtimeSelected('当前目录');
  assert.deepEqual(refreshedDirectories, ['当前目录']);
});
