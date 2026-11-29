const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/home.js'), 'utf8');
const first = 'C:/Games/K/.minecraft';
const second = 'C:/Games/K/.minecraft';

function deferred() {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function loadFunction(context, name) {
  const declaration = source.match(new RegExp(`^(?:async )?function ${name}\\([\\s\\S]*?^}`, 'm'));
  assert.ok(declaration, `缺少生产函数 ${name}`);
  vm.runInContext(declaration[0], context, { filename: 'js/pages/home.js' });
}

function settingsContext(identity = directory => directory.includes('K') ? 'WINDOWS-KELVIN' : 'WINDOWS-K') {
  const storage = new Map();
  const requests = [];
  const context = vm.createContext({
    console: { log() {}, warn() {} },
    localStorage: {
      getItem: key => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, String(value)),
      removeItem: key => storage.delete(key),
    },
    waitForTauri: async () => ({ core: { invoke: (command, args) => {
      assert.equal(command, 'get_game_directory_identity');
      requests.push(args.gameDir);
      return identity(args.gameDir);
    } } }),
  });
  vm.runInContext(source.slice(source.indexOf('const INSTANCE_SETTING_PREFIXES'), source.indexOf('function getCachedJavaList()')),
    context, { filename: 'js/pages/home.js' });
  return { context, storage, requests };
}

function legacyKey(directory, name, prefix) {
  const oldDir = directory.trim().replace(/\//g, '\\').replace(/\\+$/, '').toLowerCase();
  return `instanceSetting:${encodeURIComponent(oldDir)}:${encodeURIComponent(name)}:${prefix}`;
}

test('实例目录身份未就绪时拒绝生成设置键', () => {
  const { context, storage } = settingsContext();
  assert.throws(() => context.getInstanceSettingStorageKey('mem', 'Same', first), /身份尚未就绪/);
  assert.equal(storage.size, 0);
});

test('Windows K 与 K 根目录的设置写入和删除相互隔离', async () => {
  const { context, storage } = settingsContext();
  await Promise.all([context.ensureInstanceGameDirIdentity(first), context.ensureInstanceGameDirIdentity(second)]);
  for (const prefix of ['mem', 'javaMode', 'javaPath', 'jvmArgs', 'jvmPreset']) {
    const a = context.getInstanceSettingStorageKey(prefix, 'Same', first);
    const b = context.getInstanceSettingStorageKey(prefix, 'Same', second);
    assert.notEqual(a, b);
    storage.set(a, 'first');
    storage.set(b, 'second');
  }
  context.removeInstanceSettings('Same', first);
  assert.equal(storage.size, 5);
  assert.ok([...storage.values()].every(value => value === 'second'));
  assert.notEqual(context.normalizeInstanceGameDir(first), context.normalizeInstanceGameDir(second));
});

test('含全角空白的游戏目录不会复用另一目录的身份与旧设置', async () => {
  const plain = 'C:/Games/Custom';
  const spaced = plain + '\u3000';
  const { context, storage } = settingsContext(directory => directory.includes('\u3000') ? 'SPACED' : 'PLAIN');
  const oldKey = legacyKey(plain, 'Same', 'mem');
  storage.set(oldKey, '4096');
  await context.ensureInstanceGameDirIdentity(spaced);
  context.migrateInstanceSettings('Same', spaced);
  const spacedKey = context.getInstanceSettingStorageKey('mem', 'Same', spaced);
  assert.equal(storage.has(spacedKey), false);
  assert.equal(storage.get(oldKey), '4096');
  await context.ensureInstanceGameDirIdentity(plain);
  context.migrateInstanceSettings('Same', plain);
  const plainKey = context.getInstanceSettingStorageKey('mem', 'Same', plain);
  assert.notEqual(spacedKey, plainKey);
  assert.equal(storage.get(plainKey), '4096');
});

test('含全角空白的实例设置迁移和删除保留名称身份', async () => {
  const { context, storage } = settingsContext();
  await context.ensureInstanceGameDirIdentity(first);
  for (const name of ['Same', '\u3000Same', 'Same\u3000']) {
    storage.set(legacyKey(first, name, 'mem'), name);
    context.migrateInstanceSettings(name, first);
  }
  context.removeInstanceSettings('\u3000Same', first);
  assert.equal(storage.get(context.getInstanceSettingStorageKey('mem', 'Same', first)), 'Same');
  assert.equal(storage.get(context.getInstanceSettingStorageKey('mem', 'Same\u3000', first)), 'Same\u3000');
  assert.equal(storage.has(context.getInstanceSettingStorageKey('mem', '\u3000Same', first)), false);
});

test('打开选中实例时保留目录名的首尾全角空白', () => {
  const selected = { value: '\u3000Same\u3000' };
  const button = { dataset: {}, addEventListener: (_, callback) => { button.click = callback; } };
  const opened = [];
  const context = vm.createContext({
    document: { getElementById: id => id === 'versionSelector' ? selected : button },
    showInstanceDetail: name => opened.push(name), showToast: () => assert.fail('有效实例不应报错'),
  });
  for (const name of ['getSelectedInstanceName', 'updateOpenInstanceButton', 'initOpenSelectedInstanceButton']) {
    loadFunction(context, name);
  }
  context.initOpenSelectedInstanceButton();
  button.click();
  assert.deepEqual(opened, ['\u3000Same\u3000']);
  selected.value = '';
  context.updateOpenInstanceButton();
  assert.equal(button.disabled, true);
});

test('安装占用按目录与确切名称区分大小写、空白和 Unicode', () => {
  const context = vm.createContext({});
  vm.runInContext('const oaoiInstallEventNames = new Set();', context);
  const utils = fs.readFileSync(path.join(__dirname, '..', 'js/utils.js'), 'utf8');
  for (const name of ['acquireInstallEventName', 'releaseInstallEventName']) {
    const declaration = utils.match(new RegExp(`^function ${name}\\([\\s\\S]*?^}`, 'm'));
    assert.ok(declaration);
    vm.runInContext(declaration[0], context, { filename: 'js/utils.js' });
  }
  for (const name of ['Pack', 'pack', '\u3000Pack', 'Pack\u3000', 'K', 'K']) {
    assert.equal(context.acquireInstallEventName(name, first), true);
  }
  assert.equal(context.acquireInstallEventName('Pack', second), true);
  context.releaseInstallEventName('Pack', first);
  assert.equal(context.acquireInstallEventName('Pack', first), true);
  assert.equal(context.acquireInstallEventName('Pack', second), false);
  context.releaseInstallEventName('K', first);
  assert.equal(context.acquireInstallEventName('K', first), false);
});

test('经后端确认的 ASCII 和 Unicode 路径别名共用设置', async () => {
  const { context, requests } = settingsContext(() => 'SAME-DIRECTORY');
  const alias = 'c:\\games\\k\\.minecraft\\';
  await context.ensureInstanceGameDirIdentity(first);
  await context.ensureInstanceGameDirIdentity(alias);
  assert.deepEqual(requests, [first, context.normalizeInstanceGameDir(alias)]);
  assert.equal(context.getInstanceSettingStorageKey('mem', 'Same', first), context.getInstanceSettingStorageKey('mem', 'Same', alias));
  const greekUpper = 'C:/Games/Σ/.minecraft';
  const greekLower = 'C:/Games/σ/.minecraft';
  await context.ensureInstanceGameDirIdentity(greekUpper);
  await context.ensureInstanceGameDirIdentity(greekLower);
  assert.equal(context.getInstanceSettingStorageKey('mem', 'Same', greekUpper), context.getInstanceSettingStorageKey('mem', 'Same', greekLower));
  assert.notEqual(context.normalizeInstanceGameDir('C:/'), context.normalizeInstanceGameDir('C:'));
});

test('大小写敏感目录并发查询、设置回退与列表扫描分别保留身份', async () => {
  const upper = 'C:/Games/A/.minecraft';
  const lower = 'C:/Games/a/.minecraft';
  const { context, requests, storage } = settingsContext(path => path === upper
    ? 'case-sensitive:C:/Games/A/.minecraft' : 'case-sensitive:C:/Games/a/.minecraft');
  storage.set(legacyKey(upper, 'Same', 'mem'), '4096');
  storage.set('javaMode_Same', 'manual');
  await Promise.all([context.ensureInstanceGameDirIdentity(upper), context.ensureInstanceGameDirIdentity(lower)]);
  assert.deepEqual(requests, [upper, lower]);
  for (const directory of [upper, lower]) {
    context.migrateInstanceSettings('Same', directory);
    assert.equal(context.readInstanceSetting('mem', 'Same', directory), null);
    assert.equal(context.readInstanceSetting('javaMode', 'Same', directory), null);
  }
  context.writeInstanceSetting('mem', 'Same', upper, '6144');
  assert.equal(context.readInstanceSetting('mem', 'Same', lower), null);
  assert.equal(context.removeInstanceSettings('Same', upper), true);
  assert.equal(storage.get(legacyKey(upper, 'Same', 'mem')), '4096');
  assert.equal(storage.get('javaMode_Same'), 'manual');
  assert.equal(context.matchesRuntimeGameDirectory(upper, null, lower, null), false);

  const scans = [];
  const tauri = { core: { invoke: (_, args) => { scans.push(args.gameDir); return args.gameDir; } } };
  assert.deepEqual(await Promise.all([context.requestInstalledVersions(tauri, upper),
    context.requestInstalledVersions(tauri, lower)]), [upper, lower]);
  assert.deepEqual(scans, [upper, lower]);
});

test('旧小写键只迁往后端确认的目录，不覆盖另一根新设置', async () => {
  const { context, storage } = settingsContext();
  const oldKey = legacyKey(first, 'Same', 'mem');
  storage.set(oldKey, '4096');
  // 先访问有碰撞的另一个根也不能认领旧设置；无法恢复历史归属的数据原样保留。
  await context.ensureInstanceGameDirIdentity(second);
  context.migrateInstanceSettings('Same', second);
  const secondKey = context.getInstanceSettingStorageKey('mem', 'Same', second);
  assert.equal(storage.has(secondKey), false);
  assert.equal(storage.get(oldKey), '4096');
  storage.set(secondKey, '8192');
  await context.ensureInstanceGameDirIdentity(first);
  context.migrateInstanceSettings('Same', first);
  assert.equal(storage.get(context.getInstanceSettingStorageKey('mem', 'Same', first)), '4096');
  assert.equal(storage.has(oldKey), false);
  context.removeInstanceSettings('Same', first);
  assert.equal(storage.get(secondKey), '8192');
});

test('有目录的旧设置不覆盖新值，无目录旧键保留且不会用于任何同名实例', async () => {
  const { context, storage } = settingsContext();
  await context.ensureInstanceGameDirIdentity(first);
  const newKey = context.getInstanceSettingStorageKey('mem', 'Same', first);
  storage.set(newKey, '8192');
  storage.set(legacyKey(first, 'Same', 'mem'), '4096');
  storage.set('javaPath_Same', 'C:/旧 Java/bin/javaw.exe');
  context.migrateInstanceSettings('Same', first);
  assert.equal(storage.get(newKey), '8192');
  assert.equal(context.readInstanceSetting('javaPath', 'Same', first), null);
  assert.equal(storage.has(legacyKey(first, 'Same', 'mem')), false);
  await context.ensureInstanceGameDirIdentity(second);
  context.migrateInstanceSettings('Same', second);
  assert.equal(context.readInstanceSetting('javaPath', 'Same', second), null);
  context.writeInstanceSetting('javaPath', 'Same', second, 'C:/新 Java/bin/javaw.exe');
  assert.equal(context.readInstanceSetting('javaPath', 'Same', second), 'C:/新 Java/bin/javaw.exe');
  context.removeInstanceSettings('Same', second);
  assert.equal(storage.get('javaPath_Same'), 'C:/旧 Java/bin/javaw.exe');
});

test('迁移遇到存储配额时继续读取旧设置，实例删除时清掉可确认的旧键', async () => {
  const { context, storage } = settingsContext();
  await context.ensureInstanceGameDirIdentity(first);
  const scoped = legacyKey(first, 'Same', 'mem');
  storage.set(scoped, '6144');
  storage.set('javaMode_Same', 'manual');
  context.localStorage.setItem = () => { throw new Error('QuotaExceededError'); };
  context.migrateInstanceSettings('Same', first);
  assert.equal(context.readInstanceSetting('mem', 'Same', first), '6144');
  assert.equal(context.readInstanceSetting('javaMode', 'Same', first), null);
  context.removeInstanceSettings('Same', first);
  assert.equal(storage.has(scoped), false);
  assert.equal(storage.get('javaMode_Same'), 'manual');
});

test('详情与启动都读取未迁移的参数，恢复默认清掉回退键', async () => {
  const { context, storage } = settingsContext();
  await context.ensureInstanceGameDirIdentity(first);
  context.localStorage.setItem('gameDir', first);
  storage.set(legacyKey(first, 'Same', 'mem'), '6144');
  storage.set(legacyKey(first, 'Same', 'javaMode'), 'manual');
  storage.set(legacyKey(first, 'Same', 'javaPath'), 'C:/旧 Java/bin/java.exe');
  context.localStorage.setItem = () => { throw new Error('QuotaExceededError'); };
  context.migrateInstanceSettings('Same', first);
  const nodes = new Map(['instanceMemInput', 'instanceJavaMode', 'instanceJavaPathInput',
    'instanceJvmArgsInput', 'instanceSettingsHint'].map(id => [id, {}]));
  Object.assign(context, {
    currentDetailInstance: 'Same', currentDetailInfo: {}, instanceJvmPresetDraft: null, OAOI_JVM_PRESETS: {},
    instanceDetailContextSeq: 1, instanceSettingsContext: { instanceName: 'Same', gameDir: first, sequence: 1 },
    document: { getElementById: id => nodes.get(id) }, setTimeout() {},
    updateInstanceSettingsSummary() {}, updateInstanceJavaPathState() {}, updateInstanceJvmPresetUI() {},
    showToast: message => assert.fail(message),
  });
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/instance-detail.js'), 'utf8');
  for (const name of ['isCurrentDetailContext', 'getCurrentInstanceSettingsContext', 'readDetailInstanceSetting',
    'getInstanceJvmPresetKey', 'loadInstanceSettings', 'resetInstanceSettings']) {
    const match = source.match(new RegExp(`^function ${name}\\([\\s\\S]*?^}`, 'm'));
    assert.ok(match, `缺少生产函数 ${name}`);
    vm.runInContext(match[0], context);
  }
  context.loadInstanceSettings();
  assert.equal(nodes.get('instanceMemInput').value, '6144');
  assert.equal(nodes.get('instanceJavaMode').value, 'manual');
  assert.equal(nodes.get('instanceJavaPathInput').value, 'C:/旧 Java/bin/java.exe');
  context.resetInstanceSettings();
  assert.equal(nodes.get('instanceMemInput').value, '');
  assert.equal(nodes.get('instanceJavaMode').value, 'global');
  assert.equal(nodes.get('instanceSettingsHint').textContent, '已恢复默认');
  for (const prefix of ['mem', 'javaMode', 'javaPath']) {
    assert.equal(context.readInstanceSetting(prefix, 'Same', first), null);
  }
});

test('实例或游戏目录切换后，旧参数弹窗不能保存草稿或清空新设置', async () => {
  const { context } = settingsContext();
  await Promise.all([context.ensureInstanceGameDirIdentity(first), context.ensureInstanceGameDirIdentity(second)]);
  context.writeInstanceSetting('mem', 'Left', first, '4096');
  context.writeInstanceSetting('mem', 'Right', first, '6144');
  context.writeInstanceSetting('mem', 'Left', second, '8192');
  const origin = { instanceName: 'Left', gameDir: first, sequence: 1 };
  const source = fs.readFileSync(path.join(__dirname, '..', 'js/pages/instance-detail.js'), 'utf8');
  for (const name of ['isCurrentDetailContext', 'closeInstanceSettingsModal', 'getCurrentInstanceSettingsContext',
    'saveInstanceSettings', 'resetInstanceSettings']) {
    const match = source.match(new RegExp(`^(?:async )?function ${name}\\([\\s\\S]*?^}`, 'm'));
    assert.ok(match, `缺少生产函数 ${name}`);
    vm.runInContext(match[0], context);
  }
  for (const [instanceName, gameDir] of [['Right', first], ['Left', second]]) {
    for (const operation of ['saveInstanceSettings', 'resetInstanceSettings']) {
      let closes = 0;
      Object.assign(context, {
        currentDetailInstance: instanceName, instanceDetailContextSeq: 1,
        instanceSettingsContext: origin, instanceSettingsModal: { remove() { closes++; } },
        instanceJvmPresetDraft: 'clean',
      });
      context.localStorage.setItem('gameDir', gameDir);
      context[operation]();
      assert.equal(closes, 1);
      assert.equal(context.instanceSettingsContext, null);
    }
  }
  assert.equal(context.readInstanceSetting('mem', 'Left', first), '4096');
  assert.equal(context.readInstanceSetting('mem', 'Right', first), '6144');
  assert.equal(context.readInstanceSetting('mem', 'Left', second), '8192');
});

test('盘符根旧键遵循原格式，归属不明时保留数据而不误迁移', async () => {
  const { context, storage, requests } = settingsContext(directory => directory.endsWith(':') ? 'DRIVE-CWD' : 'DRIVE-ROOT');
  const directory = 'C:\\';
  const oldKey = legacyKey(directory, 'Same', 'mem');
  storage.set(oldKey, '4096');
  await context.ensureInstanceGameDirIdentity(directory);
  context.migrateInstanceSettings('Same', directory);
  assert.deepEqual(requests, ['C:\\', 'c:']);
  assert.equal(storage.get(oldKey), '4096');
  assert.equal(storage.has(context.getInstanceSettingStorageKey('mem', 'Same', directory)), false);
});

test('身份请求去重且失败后可以重试，不发布错误身份', async () => {
  const pending = deferred();
  let attempts = 0;
  const { context, requests } = settingsContext(() => ++attempts === 1 ? pending.promise : 'RECOVERED');
  const a = context.ensureInstanceGameDirIdentity(first);
  const b = context.ensureInstanceGameDirIdentity(first);
  const rejected = Promise.all([assert.rejects(a, /查询失败/), assert.rejects(b, /查询失败/)]);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(requests.length, 1);
  pending.reject(new Error('查询失败'));
  await rejected;
  assert.throws(() => context.getInstanceSettingStorageKey('mem', 'Same', first), /身份尚未就绪/);
  assert.equal(await context.ensureInstanceGameDirIdentity(first), 'RECOVERED');
  assert.equal(requests.length, 3);
});

test('实例列表必须等身份就绪，切目录后旧响应不会覆盖当前缓存', async () => {
  const oldIdentity = deferred();
  const { context } = settingsContext();
  const events = [];
  Object.assign(context, {
    requestInstalledVersions: (tauri, gameDir) => tauri.core.invoke('list_installed_versions', { gameDir }),
    installedVersionsRequestSeq: 0, instancesCache: [], instancesCacheGameDir: '',
    document: { getElementById: () => null, dispatchEvent: event => events.push(event.detail.gameDir) },
    CustomEvent: class { constructor(name, options) { this.detail = options.detail; } },
    syncVersionDropdown() {},
    waitForTauri: async () => ({ core: { invoke: (command, args) => {
      if (command === 'list_installed_versions') return [{ name: 'Same', from: args.gameDir }];
      assert.equal(command, 'get_game_directory_identity');
      return args.gameDir === first ? oldIdentity.promise : 'WINDOWS-KELVIN';
    } } }),
  });
  loadFunction(context, 'loadInstalledVersions');
  context.localStorage.setItem('gameDir', first);
  const oldLoad = context.loadInstalledVersions();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(context.instancesCache.length, 0);
  context.localStorage.setItem('gameDir', second);
  await context.loadInstalledVersions();
  assert.equal(context.instancesCacheGameDir, second);
  oldIdentity.resolve('WINDOWS-K');
  await oldLoad;
  assert.equal(context.instancesCacheGameDir, second);
  assert.equal(context.instancesCache[0].from, second);
  assert.deepEqual(events, [second]);
});

test('启动前身份查询失败会释放启动占位且不读其他目录设置', async () => {
  const { context } = settingsContext(() => { throw new Error('目录不可读'); });
  const toasts = [];
  const button = { style: {}, addEventListener() {} };
  const selector = { value: 'Same', addEventListener() {} };
  Object.assign(context, {
    window: {}, document: { getElementById: id => id === 'launchBtn' ? button : selector },
    isLaunching: false, initOpenSelectedInstanceButton() {}, loadInstalledVersions() {},
    readActiveMsAccount: () => null,
    showToast: message => toasts.push(message),
    refreshInstanceForLaunch: () => assert.fail('身份失败后不能继续启动'),
  });
  context.localStorage.setItem('gameDir', first);
  loadFunction(context, 'initLaunchButton');
  context.initLaunchButton();
  await context.window.launchMinecraftInstance();
  assert.equal(context.isLaunching, false);
  assert.match(toasts[0], /读取实例设置失败.*目录不可读/);
});
