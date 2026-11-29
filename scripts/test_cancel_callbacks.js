const assert = require('node:assert/strict');
const test = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function loadFunctions(context, relativePath, names) {
  const source = fs.readFileSync(path.join(__dirname, '..', relativePath), 'utf8');
  for (const name of names) {
    const match = source.match(new RegExp(`^([ \\t]*)(?:async )?function ${name}\\([\\s\\S]*?^\\1}`, 'm'));
    assert.ok(match, `缺少函数 ${name}`);
    vm.runInContext(match[0], context, { filename: relativePath });
  }
}

function timingContext() {
  const timers = new Map();
  const warnings = [];
  const context = vm.createContext({
    setTimeout(callback, delay) {
      const id = {};
      timers.set(id, { callback, delay });
      return id;
    },
    clearTimeout: id => timers.delete(id),
    console: { warn: (...args) => warnings.push(args) },
    oaoiUiTaskSequence: 0,
  });
  loadFunctions(context, 'js/utils.js', ['createUiTaskId']);
  return { context, timers, warnings };
}

function installCancelContext(requireBackendReady = false) {
  const state = timingContext();
  const calls = [];
  const button = { disabled: false, textContent: '✕' };
  const status = { textContent: '安装中' };
  loadFunctions(state.context, 'js/utils.js', ['createInstallCancelController']);
  const controller = state.context.createInstallCancelController({
    tauri: { core: { invoke(command, args) {
      const response = deferred();
      calls.push({ command, args, response });
      return response.promise;
    } } },
    fileName: '测试整合包', gameDir: 'E:/Games/.minecraft', progressId: '当前安装', requireBackendReady,
    getCancelButton: () => button, getStatusElement: () => status,
  });
  return { ...state, calls, button, status, controller };
}

for (const outcome of ['成功', '任务不存在', '普通错误']) {
  test(`安装终态先到时，迟到的取消${outcome}不覆盖完成状态`, async () => {
    const state = installCancelContext();
    const pending = state.controller.requestCancel();
    state.controller.settle();
    state.status.textContent = '安装完成';
    state.button.disabled = true;
    state.button.textContent = '已结束';
    const response = state.calls[0].response;
    if (outcome === '成功') response.resolve();
    else response.reject(outcome === '任务不存在' ? '未找到安装任务' : '取消连接失败');
    await pending;
    assert.equal(state.status.textContent, '安装完成');
    assert.deepEqual(state.button, { disabled: true, textContent: '已结束' });
    assert.equal(state.timers.size, 0);
    assert.equal(state.warnings.length, 0);
    await state.controller.requestCancel();
    assert.equal(state.calls.length, 1);
  });
}

test('安装取消正常失败后可重试，成功响应仍等待后端终态', async () => {
  const state = installCancelContext();
  const first = state.controller.requestCancel();
  state.calls[0].response.reject('取消连接失败');
  await first;
  assert.equal(state.status.textContent, '取消失败: 取消连接失败');
  assert.equal(state.button.disabled, false);
  const second = state.controller.requestCancel();
  assert.equal(state.calls.length, 2);
  assert.equal(state.calls[1].command, 'cancel_modpack_install');
  assert.equal(state.calls[1].args.gameDir, 'E:/Games/.minecraft');
  assert.equal(state.calls[1].args.progressId, '当前安装');
  state.calls[1].response.resolve();
  await second;
  assert.equal(state.status.textContent, '正在取消...');
  assert.equal(state.button.disabled, true);
  assert.equal(state.controller.isSettled(), false);
});

test('安装取消已排队的重试在任务结束后不再发出请求', async () => {
  const state = installCancelContext();
  const pending = state.controller.requestCancel();
  state.calls[0].response.reject('未找到安装任务');
  await pending;
  const retry = [...state.timers.values()][0];
  assert.equal(retry.delay, 150);
  state.controller.settle();
  state.status.textContent = '安装完成';
  assert.equal(state.timers.size, 0);
  await retry.callback();
  assert.equal(state.calls.length, 1);
  assert.equal(state.status.textContent, '安装完成');
});

test('安装登记前程序触发取消不发命令，登记后只取消当前编号', async () => {
  const state = installCancelContext(true);
  await state.controller.requestCancel();
  assert.equal(state.calls.length, 0);
  assert.equal(state.status.textContent, '安装中');
  state.controller.markBackendReady();
  const cancelling = state.controller.requestCancel();
  assert.equal(state.calls[0].args.progressId, '当前安装');
  state.calls[0].response.resolve();
  await cancelling;
});

test('安装进入提交后不重新启用取消，迟到的取消拒绝不覆盖收尾状态', async () => {
  const state = installCancelContext();
  const pending = state.controller.requestCancel();
  state.controller.markCommitting();
  state.calls[0].response.reject('安装结果正在提交，请等待任务完成');
  await pending;
  state.controller.markBackendReady();
  await state.controller.requestCancel();
  assert.equal(state.calls.length, 1);
  assert.equal(state.button.disabled, true);
  assert.match(state.status.textContent, /正在收尾/);
});

function javaCancelContext({ delayBridge = false } = {}) {
  const state = timingContext();
  const nodes = new Map();
  const calls = [];
  const bridge = deferred();
  const makeNode = () => ({
    dataset: {}, style: {}, disabled: false, textContent: '', handlers: new Map(),
    classList: { add() {}, remove() {}, toggle() {} },
    addEventListener(event, handler) { this.handlers.set(event, handler); },
  });
  Object.assign(state.context, {
    activeJavaDownloadUiTask: null, javaDownloadModalTimer: null,
    document: {
      getElementById: id => nodes.get(id) || null,
      body: { insertAdjacentHTML(_, html) {
        for (const match of html.matchAll(/id="([^"]+)"/g)) nodes.set(match[1], makeNode());
      } },
    },
  });
  const tauri = { core: { invoke(command, args) {
    const response = deferred();
    calls.push({ command, args, response });
    return response.promise;
  } } };
  state.context.waitForTauri = () => delayBridge ? bridge.promise : Promise.resolve(tauri);
  loadFunctions(state.context, 'js/pages/home.js', [
    'ensureJavaDownloadModal', 'showJavaDownloadModal', 'enableJavaDownloadCancel',
    'settleJavaDownloadUiTask', 'finishJavaDownloadModal',
  ]);
  const task = state.context.showJavaDownloadModal(17, 'E:/Games/.minecraft');
  state.context.enableJavaDownloadCancel(task);
  const button = nodes.get('javaDownloadCancel');
  const detail = nodes.get('javaDownloadDetail');
  const click = () => button.handlers.get('click')();
  const finish = () => {
    state.context.settleJavaDownloadUiTask(task);
    state.context.finishJavaDownloadModal(true, 'Java 已安装完成');
  };
  const replace = major => {
    return state.context.showJavaDownloadModal(major, 'E:/Other/.minecraft');
  };
  const snapshot = () => ({
    detail: detail.textContent, button: button.textContent,
    disabled: button.disabled, display: button.style.display,
  });
  return { ...state, calls, bridge, tauri, task, button, detail, click, finish, replace, snapshot };
}

const flush = () => new Promise(resolve => setImmediate(resolve));

for (const next of ['完成', '同版本新任务', '不同版本新任务']) {
  for (const outcome of ['成功', '失败']) {
    test(`Java 任务${next}后，迟到的取消${outcome}不改写弹窗`, async () => {
      const state = javaCancelContext();
      const pending = state.click();
      await flush();
      assert.equal(state.calls.length, 1);
      assert.equal(state.calls[0].command, 'cancel_java_download');
      assert.equal(state.calls[0].args.major, 17);
      assert.equal(state.calls[0].args.taskId, state.task.id);
      assert.equal(state.calls[0].args.gameDir, 'E:/Games/.minecraft');
      if (next === '完成') state.finish();
      else state.replace(next === '同版本新任务' ? 17 : 21);
      const expected = state.snapshot();
      if (outcome === '成功') state.calls[0].response.resolve();
      else state.calls[0].response.reject('未找到 Java 下载任务');
      await pending;
      assert.deepEqual(state.snapshot(), expected);
    });
  }
}

for (const outcome of ['就绪', '失败']) {
  for (const next of ['完成', '新任务']) {
    test(`等待桥接时 Java ${next}，桥接${outcome}后旧点击不会取消新下载`, async () => {
      const state = javaCancelContext({ delayBridge: true });
      const pending = state.click();
      if (next === '完成') state.finish();
      else state.replace(17);
      const expected = state.snapshot();
      if (outcome === '就绪') state.bridge.resolve(state.tauri);
      else state.bridge.reject('桥接失败');
      await flush();
      // 不允许旧实现发出的错误请求把本回归测试永久挂起。
      for (const call of state.calls) call.response.resolve();
      await pending;
      assert.equal(state.calls.length, 0);
      assert.deepEqual(state.snapshot(), expected);
    });
  }
}

test('当前 Java 取消失败恢复按钮并允许重试，成功响应仍等待终态', async () => {
  const state = javaCancelContext();
  const first = state.click();
  await flush();
  state.calls[0].response.reject('取消连接失败');
  await first;
  assert.equal(state.detail.textContent, '取消失败: 取消连接失败');
  assert.equal(state.button.disabled, false);
  const second = state.click();
  await flush();
  assert.equal(state.calls.length, 2);
  state.calls[1].response.resolve();
  await second;
  assert.equal(state.detail.textContent, '正在取消下载...');
  assert.equal(state.button.disabled, true);
  assert.equal(state.task.settled, false);
});

function onlineCancelContext(projectType = 'mod') {
  const state = timingContext();
  const calls = [];
  const classes = new Set();
  const button = {
    dataset: { project: 'project-a', title: '测试资源' }, disabled: false, textContent: '下载',
    classList: { toggle: (name, on) => on ? classes.add(name) : classes.delete(name) },
    addEventListener(_, callback) { this.click = callback; },
  };
  const list = { innerHTML: '', querySelectorAll: selector => selector === '.online-mod-dl-btn' ? [button] : [] };
  let progressListener;
  const tauri = { event: { listen: async (name, handler) => {
    assert.equal(name, 'online-mod-download-progress');
    progressListener = handler;
    return () => { progressListener = undefined; };
  } }, core: { invoke(command, args) {
    const response = deferred();
    calls.push({ command, args, response });
    return response.promise;
  } } };
  Object.assign(state.context, {
    currentDetailInstance: '实例', currentDetailInfo: { mc_version: '1.21', loader_type: 'fabric', instanceIdentity: 'original-instance' },
    instanceDetailContextSeq: 1, currentOnlineCategory: projectType, activeOnlineModDownloads: new Map(),
    onlineModDownloadResetTimers: new Map(), reportDownloadFailure() {},
    localStorage: { getItem: () => '目录' },
    document: { getElementById: id => id === 'onlineModList' ? list : null, querySelectorAll: () => [button] },
    escapeHtml: value => String(value || ''), formatDownloads: () => '1',
    getSourceInfo: () => ({ label: 'MR', cssClass: 'mr', hasMR: false, hasCF: false }),
    waitForTauri: async () => tauri, showOnlineModVersionModal: async () => ({ version_id: 'v1' }),
    resolveModOperationJavaPath: async () => 'fixture-java.exe',
    sanitizeUiError: String,
    resetModUpdateState() {}, loadModList() {},
  });
  loadFunctions(state.context, 'js/pages/instance-detail.js', [
    'isCurrentDetailContext', 'onlineModDownloadKey', 'isOnlineModOperationContextCurrent',
    'getActiveOnlineModDownload', 'updateOnlineModDownloadButtons', 'renderOnlineResults',
  ]);
  state.context.renderOnlineResults([{ project_id: 'project-a', title: '测试资源' }], '');
  return {
    ...state, calls, button,
    emit: payload => progressListener?.({ payload }),
    click: () => button.click({ preventDefault() {}, stopPropagation() {} }),
    task: () => [...state.context.activeOnlineModDownloads.values()][0],
    snapshot: () => ({ text: button.textContent, disabled: button.disabled, done: classes.has('done') }),
  };
}

test('在线 Mod 收尾只接收当前任务事件，提交后不再发取消指令', async () => {
  const state = onlineCancelContext();
  const download = state.click();
  await flush();
  const task = state.task();
  const { progressId } = state.calls[0].args;
  assert.equal(progressId, task.id);
  assert.equal(state.calls[0].args.expectedInstanceIdentity, 'original-instance');
  assert.equal(state.calls[0].args.javaPath, 'fixture-java.exe');
  state.emit({ taskId: '上一代', stage: 'committing' });
  assert.deepEqual(state.snapshot(), { text: '取消', disabled: false, done: false });
  state.emit({ taskId: progressId, stage: 'committing' });
  assert.deepEqual(state.snapshot(), { text: '收尾中...', disabled: true, done: false });
  await task.cancel();
  assert.equal(state.calls.length, 1);
  state.calls[0].response.resolve();
  await download;
  assert.deepEqual(state.snapshot(), { text: '已下载', disabled: false, done: true });
});

test('同名实例重建后，旧下载的完成结果不能标记新详情里的按钮', async () => {
  const state = onlineCancelContext();
  const download = state.click();
  await flush();
  assert.equal(state.calls[0].args.expectedInstanceIdentity, 'original-instance');
  state.context.currentDetailInfo = { ...state.context.currentDetailInfo, instanceIdentity: 'new-instance' };
  state.button.textContent = '下载';
  state.calls[0].response.resolve({ path: '原实例资源' });
  await download;
  assert.deepEqual(state.snapshot(), { text: '下载', disabled: false, done: false });
});

for (const projectType of ['mod', 'resourcepack', 'shader']) {
  for (const outcome of ['成功', '失败']) {
    test(`${projectType} 下载完成后迟到的取消${outcome}不覆盖已下载状态`, async () => {
      const state = onlineCancelContext(projectType);
      const download = state.click();
      await flush();
      const task = state.task();
      const cancelling = task.cancel();
      state.calls[0].response.resolve();
      await download;
      assert.deepEqual(state.snapshot(), { text: '已下载', disabled: false, done: true });
      if (outcome === '成功') state.calls[1].response.resolve();
      else state.calls[1].response.reject('未找到安装任务');
      await cancelling;
      assert.deepEqual(state.snapshot(), { text: '已下载', disabled: false, done: true });
      assert.equal(state.warnings.length, 0);
      await task.cancel();
      assert.equal(state.calls.length, 2);
    });
  }
}

test('旧在线任务取消失败不能重新启用正在取消的新任务按钮', async () => {
  const state = onlineCancelContext();
  const oldDownload = state.click();
  await flush();
  const oldCancel = state.task().cancel();
  state.calls[0].response.resolve();
  await oldDownload;
  const newDownload = state.click();
  await flush();
  const newCancel = state.task().cancel();
  const expected = state.snapshot();
  assert.deepEqual(expected, { text: '取消中...', disabled: true, done: false });
  state.calls[1].response.reject('未找到安装任务');
  await oldCancel;
  assert.deepEqual(state.snapshot(), expected);
  state.calls[3].response.resolve();
  await newCancel;
  state.calls[2].response.resolve();
  await newDownload;
});

test('在线取消按任务对象隔离，即使旧任务尚未标记结束', async () => {
  const state = onlineCancelContext();
  const download = state.click();
  await flush();
  const old = state.task();
  const pending = old.cancel();
  const next = { ...old, cancelRequested: true };
  state.context.activeOnlineModDownloads.set(old.key, next);
  state.context.updateOnlineModDownloadButtons(next, '取消中...', true);
  const expected = state.snapshot();
  state.calls[1].response.reject('取消失败');
  await pending;
  assert.deepEqual(state.snapshot(), expected);
  await old.cancel();
  assert.equal(state.calls.length, 2);
  state.calls[0].response.resolve();
  await download;
});

test('当前在线取消正常失败后仍能重试，成功响应等待下载终态', async () => {
  const state = onlineCancelContext();
  const download = state.click();
  await flush();
  const task = state.task();
  const first = task.cancel();
  state.calls[1].response.reject('取消连接失败');
  await first;
  assert.deepEqual(state.snapshot(), { text: '取消', disabled: false, done: false });
  assert.equal(task.cancelRequested, false);
  const second = task.cancel();
  assert.equal(state.calls.length, 3);
  state.calls[2].response.resolve();
  await second;
  assert.equal(task.settled, false);
  assert.deepEqual(state.snapshot(), { text: '取消中...', disabled: true, done: false });
  state.calls[0].response.reject('用户已取消');
  await download;
  assert.deepEqual(state.snapshot(), { text: '已取消', disabled: false, done: false });
});

test('在线资源重试成功后，先前的失败计时器无法覆盖已下载状态', async () => {
  const state = onlineCancelContext('resourcepack');
  const first = state.click();
  await flush();
  state.calls[0].response.reject('下载失败');
  await first;
  assert.equal(state.snapshot().text, '失败');
  const [timerId, oldReset] = [...state.timers].find(([, timer]) => timer.delay === 3000);
  const retry = state.click();
  await flush();
  state.calls[1].response.resolve();
  await retry;
  assert.equal(state.timers.has(timerId), false);
  // 计时器如果已经进入事件队列，回调依然需要核对自身身份。
  oldReset.callback();
  assert.deepEqual(state.snapshot(), { text: '已下载', disabled: false, done: true });
});
