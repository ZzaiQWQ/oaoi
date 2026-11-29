const assert = require('node:assert/strict');
const test = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/instance-detail.js'), 'utf8');

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((ok, fail) => { resolve = ok; reject = fail; });
  return { promise, resolve, reject };
}

function modList(prefix, count) {
  return Array.from({ length: count }, (_, index) => ({
    file_name: `${prefix}-${index}.jar`, enabled: true, size_kb: 1, fileIdentity: `${prefix}-file-${index}`,
  }));
}

function createHarness() {
  const timers = new Map();
  const nodes = new Map();
  const storage = new Map([['gameDir', '目录甲']]);
  const scans = [];
  const fallbacks = [];
  const calls = [];
  const insertions = [];
  let timerId = 0;
  let streamListener;
  let context;
  const createNode = id => {
    const classes = new Set();
    const listeners = new Map();
    let html = '';
    const node = {
      id, dataset: {}, value: '', textContent: '', listeners,
      classList: {
        add: value => classes.add(value), remove: value => classes.delete(value),
        contains: value => classes.has(value),
        toggle: (value, selected) => selected ? classes.add(value) : classes.delete(value),
      },
      get innerHTML() { return html; },
      set innerHTML(value) { html = value; },
      insertAdjacentHTML: (_, value) => {
        html += value;
        insertions.push({ instance: context.currentDetailInstance, html: value });
      },
      addEventListener: (name, listener) => listeners.set(name, listener),
      contains: button => html.includes(`data-file="${button.dataset.file}"`),
      querySelector: selector => selector === '.mod-list-empty' && html.includes('mod-list-empty') ? {} : null,
    };
    nodes.set(id, node);
    return node;
  };
  for (const id of ['modList', 'modSearchInput', 'onlineModSearch', 'onlineModList',
    'instanceDetailName', 'instanceDetailMcVer', 'instanceDetailLoader', 'instanceDetailLoaderVer',
    'pageInstanceDetail', 'pageDownload', 'modCount', 'modDisabledCount', 'modEnabledCount',
    'modTabInstalled', 'modTabDisabled', 'modTabEnabled', 'modTabOnline', 'modTabUpdates',
    'modTabInstalledContent', 'modTabOnlineContent', 'modTabUpdatesContent', 'onlineCategoryTabs']) createNode(id);
  const tabs = ['installed', 'disabled', 'enabled', 'online', 'updates'].map(name => {
    const tab = nodes.get(`modTab${name[0].toUpperCase()}${name.slice(1)}`);
    tab.dataset.tab = name;
    return tab;
  });
  tabs[0].classList.add('active');
  const page = nodes.get('pageInstanceDetail');
  page.classList.add('active');
  const schedule = callback => { const id = ++timerId; timers.set(id, callback); return id; };
  const tauri = {
    event: { listen: async (_, listener) => { streamListener = listener; } },
    core: { invoke: (command, args) => {
      calls.push({ command, args });
      if (command === 'stream_mods' || command === 'list_mods') {
        const pending = { args, ...deferred() };
        (command === 'stream_mods' ? scans : fallbacks).push(pending);
        return pending.promise;
      }
      return Promise.resolve(true);
    } },
  };
  context = vm.createContext({
    currentDetailInstance: 'A', currentDetailInfo: { name: 'A', mc_version: '1.21', loader_type: 'fabric', instanceIdentity: 'instance-A' },
    currentModList: [], currentModListFilter: 'all', modListComplete: false, modListLoadSeq: 0, modListRenderSeq: 0,
    modListStreamEventBound: false, modListStreamEventBinding: null, modListStreamRequestId: '',
    modListStreamGameDir: '', modListStreamContextSeq: 0, modListScanRequests: new Map(),
    instanceDetailContextSeq: 1, _onlineSearchId: 0, modAnalyzeSeq: 0, modRollbackListSeq: 0,
    oldModBackupListSeq: 0, currentOnlineCategory: 'mod', onlineSearchCache: {},
    currentModSourceLinks: [], currentModUpdateList: [], modBulkUpdateModal: null, modUpdateCheckedKey: '',
    instancesCache: ['A', 'B'].map(name => ({ name, mc_version: '1.21', loader_type: 'fabric', instanceIdentity: `instance-${name}` })),
    localStorage: { getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value) },
    document: {
      getElementById: id => nodes.get(id) || null,
      querySelectorAll: selector => selector === '.page' ? [page, nodes.get('pageDownload')]
        : selector === '.mod-tab' ? tabs : [],
      querySelector: () => null,
    },
    setTimeout: schedule, clearTimeout: id => timers.delete(id), requestAnimationFrame: schedule,
    console: { warn() {} }, waitForTauri: async () => tauri,
    escapeHtml: value => String(value).replaceAll('&', '&amp;').replaceAll('"', '&quot;').replaceAll('<', '&lt;'),
    activeOnlineModVersionModalClose: null, closeInstanceSettingsModal() {},
    migrateInstanceSettings() {}, updateInstanceSettingsSummary() {},
    scheduleQuickAccessFit() {}, refreshFabricUpgradeButton() {}, resetModUpdateState() {},
    loadModUpdateCache() {}, readOnlineSearchCache: () => null, searchOnlineMods() {},
    applyModSourceLinks() {}, applyModIconPatches() {}, renderModIcon: () => '',
    renderModUpdateList() {}, showAlert() {}, showToast() {}, openExternalUrl() {}, sanitizeUiError: String,
  });
  for (const name of ['isCurrentDetailContext', 'getOnlineSearchCacheKey', 'showInstanceDetail', 'switchModTab', 'afterNextPaint',
    'loadModList', 'loadModListFallback', 'bindModListStreamEvents', 'modActionId', 'renderModItem',
    'updateLocalModCounts', 'localModListFilterLabel', 'updateModListSearchPlaceholder',
    'modMatchesLocalFilter', 'filterLocalModList', 'localModListEmptyText', 'renderModList',
    'getModUpdateCheckKey', 'bindModListEvents', 'sameLocalModFileName', 'applyLocalModDelete',
    'toggledModFileName', 'modVisibleInCurrentList', 'applyLocalModToggle']) {
    const declaration = source.match(new RegExp(`^([ \\t]*)(?:async )?function ${name}\\([\\s\\S]*?^\\1}`, 'm'));
    assert.ok(declaration, `缺少生产函数 ${name}`);
    vm.runInContext(declaration[0], context, { filename: 'js/pages/instance-detail.js' });
  }
  const list = nodes.get('modList');
  return {
    context, nodes, list, page, scans, fallbacks, calls, insertions,
    activeTab: () => tabs.find(tab => tab.classList.contains('active'))?.dataset.tab,
    seed: (prefix = 'A', count = 1600) => {
      context.currentModList = modList(prefix, count);
      context.renderModList(context.currentModList, { final: false });
    },
    files: () => Array.from(list.innerHTML.matchAll(/class="mod-item[^"]*" data-file="([^"]+)"/g), match => match[1]),
    emit: (scan, status, mods = []) => streamListener({ payload: {
      request_id: scan.args.requestId, name: scan.args.name, status, mods,
    } }),
    flush: async () => {
      for (let round = 0; round < 100; round++) {
        // Promise 回调先于下一批定时器，保持浏览器中的微任务执行顺序。
        for (let step = 0; step < 10; step++) await Promise.resolve();
        const ready = Array.from(timers.values());
        timers.clear();
        for (const callback of ready) callback();
      }
      assert.equal(timers.size, 0, '分块或加载任务不应无限排队');
    },
  };
}

test('切到 B 并等待扫描时，A 的大列表和按钮不会回填到 B', async () => {
  const ui = createHarness();
  ui.context.bindModListEvents();
  ui.seed();
  assert.equal(ui.files().length, 80);
  ui.context.showInstanceDetail('B');
  assert.equal(ui.files().length, 0);
  await ui.flush();
  assert.equal(ui.scans.length, 1);
  assert.equal(ui.scans[0].args.name, 'B');
  assert.equal(ui.files().length, 0);
  assert.ok(ui.insertions.every(item => item.instance !== 'B' || !item.html.includes('A-')));

  const scan = ui.scans[0];
  ui.emit(scan, 'batch', modList('B', 3));
  ui.emit(scan, 'done');
  scan.resolve();
  await ui.flush();
  assert.deepEqual(ui.files(), ['B-0.jar', 'B-1.jar', 'B-2.jar']);
  const button = { dataset: { file: 'B-0.jar', fileIdentity: 'B-file-0' }, disabled: false,
    closest: selector => selector === '.mod-toggle' ? button : null };
  await ui.list.listeners.get('click')({ target: button, stopPropagation() {} });
  assert.deepEqual(ui.calls.filter(call => call.command === 'toggle_mod').map(call => ({ ...call.args })),
    [{ gameDir: '目录甲', name: 'B', fileName: 'B-0.jar', expectedInstanceIdentity: 'instance-B', expectedFileIdentity: 'B-file-0' }]);
});

test('同实例强制刷新挂起时，旧的未完成分块不能重新填入加载界面', async () => {
  const ui = createHarness();
  ui.seed();
  const loading = ui.context.loadModList('A', { force: true });
  await ui.flush();
  assert.equal(ui.scans.length, 1);
  assert.equal(ui.files().length, 0);
  assert.match(ui.list.innerHTML, /加载中/);
  ui.scans[0].resolve();
  await loading;
});

test('流式扫描及普通扫描都失败后，部分结果的旧分块不能覆盖失败提示', async () => {
  const ui = createHarness();
  ui.seed();
  const loading = ui.context.loadModList('A', { force: true });
  await ui.flush();
  const scan = ui.scans[0];
  ui.emit(scan, 'batch', modList('部分结果', 1600));
  assert.equal(ui.files().length, 80);
  scan.reject(new Error('模拟流式扫描失败'));
  await ui.flush();
  assert.equal(ui.fallbacks.length, 1);
  assert.equal(ui.files().length, 0);
  ui.fallbacks[0].reject(new Error('模拟普通扫描失败'));
  await loading;
  await ui.flush();
  assert.equal(ui.files().length, 0);
  assert.match(ui.list.innerHTML, /加载失败/);
  assert.equal(ui.context.currentModList.length, 0);
});

test('漏掉 Mod 分块时以命令返回的总数识别缺项并重读普通列表', async () => {
  const ui = createHarness();
  const loading = ui.context.loadModList('A');
  await ui.flush();
  const scan = ui.scans[0];
  const mods = modList('A', 3);
  ui.emit(scan, 'batch', mods.slice(0, 1));
  ui.emit(scan, 'done');
  scan.resolve(mods.length);
  await ui.flush();
  assert.equal(ui.fallbacks.length, 1);
  ui.fallbacks[0].resolve({ mods });
  await loading;
  await ui.flush();
  assert.deepEqual(ui.files(), mods.map(mod => mod.file_name));
});

test('仅漏掉 Mod 列表结束事件时用完整数量结束加载', async () => {
  const ui = createHarness();
  const loading = ui.context.loadModList('A');
  await ui.flush();
  const scan = ui.scans[0];
  const mods = modList('A', 2);
  ui.emit(scan, 'batch', mods);
  scan.resolve(mods.length);
  await loading;
  await ui.flush();
  assert.equal(ui.context.modListComplete, true);
  assert.equal(ui.fallbacks.length, 0);
  assert.deepEqual(ui.files(), mods.map(mod => mod.file_name));
});

test('上下文保持不变时，1600 个 Mod 的分块正常完整渲染且无重复', async () => {
  const ui = createHarness();
  ui.seed();
  await ui.flush();
  assert.deepEqual(ui.files(), modList('A', 1600).map(mod => mod.file_name));
});

for (const change of ['instance', 'directory', 'reopen', 'leave']) {
  test(`待执行分块遇到 ${change} 上下文变化立即停止`, async () => {
    const ui = createHarness();
    ui.seed();
    if (change === 'instance') ui.context.currentDetailInstance = 'B';
    if (change === 'directory') ui.context.localStorage.setItem('gameDir', '目录乙');
    if (change === 'reopen') ui.context.instanceDetailContextSeq++;
    if (change === 'leave') ui.page.classList.remove('active');
    ui.list.innerHTML = '<div>新页面内容</div>';
    await ui.flush();
    assert.equal(ui.list.innerHTML, '<div>新页面内容</div>');
    assert.equal(ui.files().length, 0);
  });
}

test('离开详情页后延迟首扫不会启动，同名实例重新打开只启动当前扫描', async () => {
  const ui = createHarness();
  ui.context.showInstanceDetail('A');
  ui.page.classList.remove('active');
  await ui.flush();
  assert.equal(ui.scans.length, 0);
  ui.context.showInstanceDetail('A');
  ui.context.showInstanceDetail('A');
  await ui.flush();
  assert.equal(ui.scans.length, 1);
  ui.scans[0].resolve();
  await ui.flush();
});

function selectLocalFilter(ui, tab = 'disabled') {
  ui.context.currentModList = [
    ...modList('启用', 2), { file_name: '禁用.jar.disabled', enabled: false, size_kb: 1 },
  ];
  ui.context.modListComplete = true;
  ui.context.switchModTab(tab);
  assert.equal(ui.activeTab(), tab);
}

for (const tab of ['disabled', 'enabled']) {
  test(`刷新期间及部分结果不能清除 ${tab} 筛选`, async () => {
    const ui = createHarness();
    selectLocalFilter(ui, tab);
    const loading = ui.context.loadModList('A', { force: true });
    await ui.flush();
    const scan = ui.scans[0];
    assert.equal(ui.activeTab(), tab);
    assert.equal(ui.nodes.get('modTabDisabled').hidden, false);
    ui.emit(scan, 'batch', modList('启用', 2));
    ui.context.renderModList(ui.context.currentModList);
    assert.equal(ui.activeTab(), tab);
    ui.emit(scan, 'batch', [{ file_name: '禁用.jar.disabled', enabled: false, size_kb: 1 }]);
    ui.emit(scan, 'done');
    scan.resolve();
    await loading;
    await ui.flush();
    assert.equal(ui.activeTab(), tab);
    assert.equal(ui.context.currentModListFilter, tab);
    assert.equal(ui.nodes.get('modTabDisabled').hidden, false);
  });
}

for (const tab of ['online', 'updates']) {
  test(`刷新结束没有禁用 Mod 时仍保留 ${tab} 页面`, async () => {
    const ui = createHarness();
    selectLocalFilter(ui);
    ui.context.switchModTab(tab);
    const loading = ui.context.loadModList('A', { force: true });
    await ui.flush();
    assert.equal(ui.activeTab(), tab);
    const scan = ui.scans[0];
    ui.emit(scan, 'batch', modList('新结果', 2));
    ui.emit(scan, 'done');
    scan.resolve();
    await loading;
    await ui.flush();
    assert.equal(ui.activeTab(), tab);
    assert.equal(ui.nodes.get('modTabDisabled').hidden, true);
  });
}

test('完整扫描确认没有禁用 Mod 后才回到全部，结果不会被旧渲染清空', async () => {
  const ui = createHarness();
  selectLocalFilter(ui);
  const loading = ui.context.loadModList('A');
  await ui.flush();
  const scan = ui.scans[0];
  ui.emit(scan, 'batch', modList('新结果', 160));
  assert.equal(ui.activeTab(), 'disabled');
  ui.emit(scan, 'done');
  scan.resolve();
  await loading;
  await ui.flush();
  assert.equal(ui.activeTab(), 'installed');
  assert.equal(ui.context.currentModListFilter, 'all');
  assert.deepEqual(ui.files(), modList('新结果', 160).map(mod => mod.file_name));
});

for (const outcome of ['仍有禁用项', '没有禁用项', '失败']) {
  test(`回退普通扫描${outcome}时按完整结果处理标签`, async () => {
    const ui = createHarness();
    selectLocalFilter(ui);
    const loading = ui.context.loadModList('A');
    await ui.flush();
    ui.scans[0].reject(new Error('流式失败'));
    await ui.flush();
    assert.equal(ui.activeTab(), 'disabled');
    if (outcome === '失败') ui.fallbacks[0].reject(new Error('普通扫描失败'));
    else ui.fallbacks[0].resolve({ mods: outcome === '仍有禁用项'
      ? [{ file_name: '仍禁用.jar.disabled', enabled: false, size_kb: 1 }]
      : modList('启用', 2) });
    await loading;
    await ui.flush();
    assert.equal(ui.activeTab(), outcome === '没有禁用项' ? 'installed' : 'disabled');
    assert.equal(ui.context.modListComplete, outcome !== '失败');
    if (outcome === '失败') assert.match(ui.list.innerHTML, /加载失败/);
  });
}

test('已完成列表删除最后一个禁用项会回到全部且保留启用项', async () => {
  const ui = createHarness();
  selectLocalFilter(ui);
  ui.context.applyLocalModDelete('禁用.jar.disabled');
  await ui.flush();
  assert.equal(ui.activeTab(), 'installed');
  assert.deepEqual(ui.files(), ['启用-0.jar', '启用-1.jar']);
  assert.equal(ui.nodes.get('modTabDisabled').hidden, true);
});

test('已完成列表启用最后一个禁用项仍正常回到全部', async () => {
  const ui = createHarness();
  selectLocalFilter(ui);
  ui.context.applyLocalModToggle('禁用.jar.disabled', true);
  await ui.flush();
  assert.equal(ui.activeTab(), 'installed');
  assert.deepEqual(ui.files(), ['启用-0.jar', '启用-1.jar', '禁用.jar']);
  assert.equal(ui.nodes.get('modTabDisabled').hidden, true);
});

test('上一实例迟到的完成事件不能把当前未完成扫描标记为完整', async () => {
  const ui = createHarness();
  selectLocalFilter(ui);
  const oldLoading = ui.context.loadModList('A');
  await ui.flush();
  const oldScan = ui.scans[0];
  ui.context.showInstanceDetail('B');
  await ui.flush();
  assert.equal(ui.scans.length, 2);
  ui.emit(oldScan, 'done');
  assert.equal(ui.context.modListComplete, false);
  oldScan.resolve();
  await oldLoading;
  const currentScan = ui.scans[1];
  ui.emit(currentScan, 'done');
  currentScan.resolve();
  await ui.flush();
  assert.equal(ui.context.modListComplete, true);
});
