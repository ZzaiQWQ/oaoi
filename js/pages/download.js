function hasSelectedGameDirectory(value = localStorage.getItem('gameDir')) {
  return String(value || '').trim().length > 0;
}

let interruptedInstallListSequence = 0;
let interruptedInstallListGameDir = '';
const interruptedInstallActions = new Set();

async function loadInterruptedInstances() {
  const section = document.getElementById('interruptedInstallSection');
  const list = document.getElementById('interruptedInstallList');
  if (!section || !list) return;

  const gameDir = localStorage.getItem('gameDir') || '';
  const sequence = ++interruptedInstallListSequence;
  const isCurrent = () => sequence === interruptedInstallListSequence
    && (localStorage.getItem('gameDir') || '') === gameDir;
  if (interruptedInstallListGameDir !== gameDir) {
    interruptedInstallListGameDir = gameDir;
    section.hidden = true;
    list.innerHTML = '';
  }
  if (!gameDir) return;

  try {
    const tauri = await waitForTauri();
    if (!isCurrent()) return;
    const instances = await tauri.core.invoke('list_interrupted_instances', { gameDir });
    if (!isCurrent()) return;
    list.innerHTML = instances.map(({ name, can_complete: canComplete, diagnostic }, index) => {
      const disabled = interruptedInstallActions.has(JSON.stringify([gameDir, name])) ? ' disabled' : '';
      const escapedName = escapeHtml(name);
      const detailsButton = `<button type="button" class="btn-secondary" data-interrupted-index="${index}" data-action="inspect"${disabled}>查看安装问题</button>`;
      const recoveryButtons = `
        ${canComplete ? `<button type="button" class="btn-secondary" data-interrupted-index="${index}" data-action="complete"${disabled}>完成安装</button>` : ''}
        <button type="button" class="btn-secondary" data-interrupted-index="${index}" data-action="keep"${disabled}>保留文件并释放名称</button>`;
      return `
        <div class="installed-card interrupted-install-card">
          <span class="ver-name" title="${escapedName}">${escapedName}</span>
          <div class="interrupted-install-actions">
            ${diagnostic ? detailsButton : recoveryButtons}
          </div>
        </div>`;
    }).join('');
    section.hidden = instances.length === 0;
    list.querySelectorAll('button[data-interrupted-index]').forEach(button => {
      button.addEventListener('click', async () => {
        const { name, diagnostic, installAttempt } = instances[Number(button.dataset.interruptedIndex)];
        if (diagnostic) {
          if (!isCurrent()) return;
          const open = await showConfirm(diagnostic, {
            title: '中断安装无法读取',
            confirmText: '打开实例目录',
            cancelText: '关闭',
          });
          if (open && isCurrent()) {
            try {
              await tauri.core.invoke('open_folder', { gameDir, name, subDir: '', allowInterrupted: true });
            } catch (error) {
              if (isCurrent()) showToast(`打开实例目录失败：${sanitizeUiError(error)}`, 'error');
            }
          }
          return;
        }
        const controls = button.parentElement.querySelectorAll('button');
        return recoverInterruptedInstall(gameDir, name, button.dataset.action, controls, installAttempt);
      });
    });
  } catch (error) {
    if (!isCurrent()) return;
    section.hidden = false;
    list.innerHTML = `<div class="installed-empty">读取中断安装失败：${escapeHtml(sanitizeUiError(error))}
      <button type="button" class="btn-secondary">重试</button></div>`;
    list.querySelector('button')?.addEventListener('click', loadInterruptedInstances);
  }
}

async function recoverInterruptedInstall(gameDir, name, action, controls, expectedInstallAttempt) {
  const isCurrent = () => (localStorage.getItem('gameDir') || '') === gameDir;
  const key = JSON.stringify([gameDir, name]);
  if (!isCurrent() || interruptedInstallActions.has(key)) return;
  interruptedInstallActions.add(key);
  controls.forEach(button => { button.disabled = true; });

  let result;
  try {
    if (action === 'keep') {
      const confirmed = await showConfirm(
        `保留“${name}”的中断安装文件并释放名称？文件会移入游戏目录的 launcher-data/interrupted-installations，之后可用原名称重新安装。`,
        { title: '保留中断安装文件', confirmText: '保留文件' },
      );
      if (!confirmed || !isCurrent()) return;
    }
    const tauri = await waitForTauri();
    // 确认框和桥接等待期间可能已切换目录，操作始终使用点击时的实例归属。
    if (!isCurrent()) return;
    result = await tauri.core.invoke('recover_interrupted_instance', { gameDir, name, action, expectedInstallAttempt });
  } catch (error) {
    showToast(`处理中断安装失败：${sanitizeUiError(error)}`, 'error');
  } finally {
    interruptedInstallActions.delete(key);
    if (!result) controls.forEach(button => { button.disabled = false; });
    if (isCurrent()) {
      if (result?.completed) loadInstalledVersions({ fresh: true });
      else loadInterruptedInstances();
    }
  }
  if (result?.completed) showToast(`已完成 ${name} 的安装`, 'success');
  else if (result?.retained_path) {
    await showAlert(`已释放“${name}”的安装名称。文件保存在以下路径。`, {
      title: '已保留中断安装文件',
      copyableText: result.retained_path,
    });
  }
}

let retiredInstanceListSequence = 0;
let retiredInstanceListGameDir = '';
const retiredInstanceActions = new Set();

async function loadRetiredInstances() {
  const section = document.getElementById('retiredInstanceSection');
  const list = document.getElementById('retiredInstanceList');
  if (!section || !list) return;

  const gameDir = localStorage.getItem('gameDir') || '';
  const sequence = ++retiredInstanceListSequence;
  const sameDirectory = () => (localStorage.getItem('gameDir') || '') === gameDir;
  const isCurrent = () => sequence === retiredInstanceListSequence && sameDirectory();
  if (retiredInstanceListGameDir !== gameDir) {
    retiredInstanceListGameDir = gameDir;
    section.hidden = true;
    list.innerHTML = '';
  }
  if (!gameDir) return;

  try {
    const tauri = await waitForTauri();
    if (!isCurrent()) return;
    const instances = await tauri.core.invoke('list_retired_instances', { gameDir });
    if (!isCurrent()) return;
    list.innerHTML = instances.map(({ id, name, diagnostic, restore_identity }, index) => {
      const isolated = id.startsWith('isolated:');
      const label = escapeHtml(name ?? (diagnostic ? '无法读取暂存目录' : '空暂存目录'));
      const disabled = retiredInstanceActions.has(JSON.stringify([gameDir, id])) ? ' disabled' : '';
      const action = diagnostic ? '' : isolated
        ? (restore_identity ? `<button type="button" class="btn-secondary" data-retired-index="${index}" data-action="restore"${disabled}>还原</button>` : '')
        : `<button type="button" class="btn-secondary" data-retired-index="${index}" data-action="cleanup"${disabled}>重试清理</button>`;
      return `
        <div class="installed-card interrupted-install-card">
          <span class="ver-name" title="${label}">${label}</span>
          <div class="interrupted-install-actions">
            <button type="button" class="btn-secondary" data-retired-index="${index}" data-action="path">查看路径</button>
            ${action}
          </div>
        </div>`;
    }).join('');
    section.hidden = instances.length === 0;
    list.querySelectorAll('button[data-retired-index]').forEach(button => {
      button.addEventListener('click', async () => {
        if (!isCurrent()) return;
        const { id, name, path, diagnostic, restore_identity } = instances[Number(button.dataset.retiredIndex)];
        const isolated = id.startsWith('isolated:');
        if (button.dataset.action === 'path') {
          return showAlert(diagnostic || (isolated ? '原实例文件保留在以下路径。' : '已移出的实例残留在以下路径。'), {
            title: isolated ? '已保留的损坏实例' : '实例删除残留',
            copyableText: path,
          });
        }
        const key = JSON.stringify([gameDir, id]);
        if (retiredInstanceActions.has(key)) return;
        retiredInstanceActions.add(key);
        button.disabled = true;
        try {
          const confirmed = isolated
            ? await showConfirm(`将“${name}”还原到已安装列表？`, { title: '还原实例', confirmText: '还原' })
            : await showConfirm(
              name ? `永久清理“${name}”已移出的剩余文件？` : '清理已删除实例的空暂存目录？',
              { title: '重试清理', confirmText: '清理', kind: 'danger' },
            );
          if (!confirmed || !sameDirectory()) return;
          if (isolated) {
            const warning = await tauri.core.invoke('restore_isolated_instance', {
              gameDir, id, name, expectedInstanceIdentity: restore_identity,
            });
            if (sameDirectory()) {
              loadInstalledVersions({ fresh: true });
              showToast(warning || '已还原实例', warning ? 'warn' : 'success');
            }
          } else {
            await tauri.core.invoke('retry_retired_instance_cleanup', { gameDir, id, name });
            if (sameDirectory()) showToast('已清理实例删除残留', 'success');
          }
        } catch (error) {
          if (sameDirectory()) showToast(`${isolated ? '还原' : '清理'}失败：${sanitizeUiError(error)}`, 'error');
        } finally {
          retiredInstanceActions.delete(key);
          button.disabled = false;
          if (sameDirectory()) loadRetiredInstances();
        }
      });
    });
  } catch (error) {
    if (!isCurrent()) return;
    section.hidden = false;
    list.innerHTML = `<div class="installed-empty">读取保留记录失败：${escapeHtml(sanitizeUiError(error))}
      <button type="button" class="btn-secondary">重试</button></div>`;
    list.querySelector('button')?.addEventListener('click', loadRetiredInstances);
  }
}

let gameDownloadAccountRequirement = null;
function readGameDownloadAccountRequirement(tauri) {
  if (gameDownloadAccountRequirement === null) {
    // 共用后端配置，读取完成后安装入口可以在点击或拖入时同步记录账号。
    gameDownloadAccountRequirement = (async () => {
      const runtime = tauri || await waitForTauri();
      const required = await runtime.core.invoke('game_download_requires_account');
      if (typeof required !== 'boolean') throw new Error('无法读取游戏下载账号设置');
      gameDownloadAccountRequirement = required;
      return required;
    })().catch(error => {
      gameDownloadAccountRequirement = null;
      throw error;
    });
  }
  return gameDownloadAccountRequirement;
}

function getGameDownloadAccount() {
  const account = readActiveMsAccount();
  return account?.uuid && (account.access_token || account.refresh_token) ? account : null;
}

function getGameDownloadCredentials(account = getGameDownloadAccount()) {
  // 整合包可以复用本体，由后端判断是否需要验证这些凭据。
  return account?.access_token ? {
    onlineAccountAccessToken: account.access_token,
    onlineAccountUuid: account.uuid,
  } : {};
}

function createModpackInstallFlow({ tauri, fileName, gameDir, progressId, getCancelButton,
  getStatusElement, logPrefix, install, onProgress, onTerminal, accountUuid }) {
  // 排队只保存账号身份，提交时重新读取该账号，已移除账号的令牌不会再发给后端。
  const findAccount = () => accountUuid ? readStoredMsAccounts().find(item => item.uuid === accountUuid) || null : null;
  let submittedAccessToken;
  let attempt = null;
  let retried = false;
  let settled = false;

  const releaseAttempt = () => {
    attempt?.watcher.stop();
    attempt?.cancel.settle();
    attempt = null;
  };
  const settle = () => {
    settled = true;
    releaseAttempt();
  };
  const finish = (stage, detail, retainedPath) => {
    if (settled) return;
    settle();
    onTerminal(stage, detail, retainedPath);
  };
  const markReady = () => {
    attempt.cancel.markBackendReady?.();
    getCancelButton()?.setAttribute('title', '取消安装');
    attempt.watcher.touch();
  };

  async function runAttempt(id) {
    const account = findAccount();
    submittedAccessToken = account?.access_token;
    const current = {
      id,
      cancel: createInstallCancelController({ tauri, fileName, gameDir, progressId: id, getCancelButton,
        getStatusElement, logPrefix, requireBackendReady: true }),
      watcher: createInstallTerminalWatcher({ tauri, fileName, gameDir, progressId: id,
        onMissing: detail => finish('unknown', detail) }),
    };
    attempt = current;
    const button = getCancelButton();
    if (button) button.disabled = true;
    try {
      const result = await install(id, getGameDownloadCredentials(account));
      if (attempt !== current) return;
      if (['done', 'error', 'cancelled'].includes(result?.stage)) {
        receive({ ...result, task_id: id });
      } else {
        markReady();
      }
    } catch (error) {
      if (attempt === current) finish('error', sanitizeUiError(error));
    }
  }

  async function retryWithRefreshedAccount(detail) {
    try {
      const latest = findAccount();
      if (!latest?.access_token || latest.access_token === submittedAccessToken) {
        if (!latest?.refresh_token) { finish('error', detail); return; }
        await refreshMsAccountForLaunch(accountUuid);
      }
      if (settled) return;
      const refreshed = findAccount();
      if (!refreshed?.access_token) throw new Error('安装所用的正版账号已移除，请重新登录后安装');
      // 新的后台任务 ID 隔离前一次任务的迟到进度、取消响应和清理操作。
      await runAttempt(createUiTaskId('install-retry'));
    } catch (error) {
      finish('error', sanitizeUiError(error));
    }
  }

  function receive(payload) {
    if (!attempt || payload?.task_id !== attempt.id) return;
    const { stage, detail, current, total, kind, retained_path: retainedPath } = payload;
    const needsCredentials = kind === 'game-download-account-expired'
      || (kind === 'game-download-account-required' && !submittedAccessToken);
    if (stage === 'error' && needsCredentials && !retried && accountUuid) {
      if (attempt.cancel.isCancelling?.()) { finish('cancelled', '已取消安装'); return; }
      retried = true;
      releaseAttempt();
      const button = getCancelButton();
      if (button) button.disabled = false;
      const status = getStatusElement();
      if (status) status.textContent = '正在刷新正版账号...';
      void retryWithRefreshedAccount(detail);
      return;
    }
    if (['done', 'error', 'cancelled'].includes(stage)) {
      finish(stage, detail, retainedPath);
      return;
    }
    if (stage === 'committing') {
      attempt.cancel.markCommitting?.();
      attempt.watcher.touch();
    } else {
      markReady();
    }
    onProgress(stage, current, total, detail, attempt.cancel.shouldKeepSummary());
  }

  return {
    start: () => runAttempt(progressId),
    receive,
    settle,
    requestCancel: () => {
      if (attempt) return attempt.cancel.requestCancel();
      if (retried && !settled) finish('cancelled', '已取消安装');
    },
  };
}

function initDownloadPage() {
  const dlList = document.getElementById('dlList');
  const dlSearch = document.getElementById('dlSearch');
  const manifestStatus = document.getElementById('dlManifestStatus');
  const manifestRefresh = document.getElementById('dlManifestRefresh');
  let allVersions = [];
  let manifestInfo = null;
  let dlFilter = 'release';
  let dlSource = localStorage.getItem('downloadSource') || 'official';
  if (!['official', 'bmcl'].includes(dlSource)) dlSource = 'official';
  let versionFetchToken = 0;
  let versionManifestState = 'idle';
  let versionManifestController = null;
  let loaderFetchToken = 0;
  let nameCheckToken = 0;
  let nameCheckTimer = null;
  let validateInstanceName = async () => true;
  let modalSession = 0;
  let pendingInstallDialog = 0;
  let activeCreateSubmission = null;

  window.invalidatePendingInstallDialog = () => { pendingInstallDialog++; };

  function refreshLoaderChoices() {
    document.querySelectorAll('input[name="loader"]').forEach(radio => {
      radio.disabled = false;
      radio.closest('.loader-radio-btn')?.removeAttribute('hidden');
    });
  }

  const sourceFilters = document.getElementById('dlSourceFilters');
  if (sourceFilters) {
    const sourceBtns = sourceFilters.querySelectorAll('.dl-filter-btn');
    sourceBtns.forEach(btn => {
      btn.classList.toggle('active', btn.dataset.source === dlSource);
      btn.addEventListener('click', () => {
        const sourceChanged = dlSource !== btn.dataset.source;
        sourceBtns.forEach(b => b.classList.remove('active'));
        btn.classList.add('active');
        dlSource = btn.dataset.source;
        localStorage.setItem('downloadSource', dlSource);
        if (versionManifestState === 'error' || (sourceChanged && versionManifestState === 'loading')) {
          fetchVersions({ restart: sourceChanged });
        } else {
          renderVersions();
        }
      });
    });
  }

  async function fetchVersions({ restart = false } = {}) {
    // 重进页面复用请求；切换来源时中止旧请求，避免卡住的源阻止新选择。
    if (versionManifestState === 'loading' && !restart) return;
    const fetchToken = ++versionFetchToken;
    versionManifestController?.abort();
    const controller = new AbortController();
    versionManifestController = controller;
    versionManifestState = 'loading';
    renderVersions();
    try {
      const { source, versions } = await loadVersionManifest(dlSource, controller.signal);
      if (fetchToken !== versionFetchToken) return;
      allVersions = versions;
      manifestInfo = { source, fetchedAt: new Date() };
      versionManifestState = 'loaded';
      renderVersions();
    } catch (e) {
      if (fetchToken !== versionFetchToken) return;
      versionManifestState = 'error';
      renderVersions();
    } finally {
      if (versionManifestController === controller) versionManifestController = null;
    }
  }

  window.ensureDownloadVersions = () => {
    if (dlList && versionManifestState !== 'loaded') return fetchVersions();
  };
  manifestRefresh?.addEventListener('click', () => fetchVersions({ restart: true }));

  async function loadVersionManifest(preferredSource, signal) {
    const sources = {
      official: 'https://piston-meta.mojang.com/mc/game/version_manifest_v2.json',
      bmcl: 'https://bmclapi2.bangbang93.com/mc/game/version_manifest_v2.json',
    };
    const order = preferredSource === 'bmcl' ? ['bmcl', 'official'] : ['official', 'bmcl'];
    let lastError;
    for (const source of order) {
      if (signal.aborted) throw new Error('版本清单请求已取消');
      const attempt = new AbortController();
      const abortAttempt = () => attempt.abort();
      signal.addEventListener('abort', abortAttempt, { once: true });
      // 超时覆盖响应体读取，防止收到响应头后仍一直停在加载状态。
      const timeout = setTimeout(abortAttempt, 15000);
      try {
        const resp = await fetch(sources[source], { signal: attempt.signal, cache: 'no-store' });
        if (!resp.ok) throw new Error(`版本清单请求失败: ${resp.status}`);
        const versions = (await resp.json())?.versions;
        // 首选源返回空清单或损坏条目时，保留切换备用源的机会。
        if (!Array.isArray(versions) || !versions.length || versions.some(version =>
          typeof version?.id !== 'string' || !version.id.trim()
          || typeof version.type !== 'string' || !version.type.trim()
          || typeof version.url !== 'string' || !/^https?:\/\/[^\s]+$/i.test(version.url)
          || typeof version.releaseTime !== 'string' || !Number.isFinite(Date.parse(version.releaseTime)))) {
          throw new Error('版本清单为空或格式无效');
        }
        return { source, versions };
      } catch (error) {
        if (signal.aborted) throw error;
        lastError = error;
      } finally {
        clearTimeout(timeout);
        signal.removeEventListener('abort', abortAttempt);
      }
    }
    throw lastError || new Error('版本清单来源均不可用');
  }

  function isAprilFools(v) {
    if (v.type !== 'snapshot') return false;
    const id = (v.id || '').toLowerCase();
    if (/-rc|-pre|release/.test(id)) return false;
    const d = new Date(v.releaseTime);
    const m = d.getMonth() + 1;
    const day = d.getDate();
    return (m === 3 && day === 31) || (m === 4 && day <= 2);
  }

  let filteredVersions = [];
  let renderedCount = 0;
  const BATCH_SIZE = 50;

  function renderVersions() {
    if (!dlList) return;
    const isLoading = versionManifestState === 'loading';
    if (manifestRefresh) manifestRefresh.disabled = isLoading;
    if (manifestStatus) {
      const previous = manifestInfo && (
        (manifestInfo.source === 'official' ? '官方清单' : '镜像清单')
        + ' · ' + manifestInfo.fetchedAt.toLocaleString('zh-CN', { hour12: false })
      );
      if (isLoading) manifestStatus.textContent = '正在刷新清单';
      else if (versionManifestState === 'error') {
        manifestStatus.textContent = previous ? '刷新失败 · ' + previous : '清单加载失败';
      } else manifestStatus.textContent = previous || '';
    }
    if (!allVersions.length) {
      dlList.innerHTML = versionManifestState === 'error'
        ? '<div class="dl-loading">❌ 加载失败，请检查网络 <button type="button" class="dl-filter-btn dl-retry-btn">重试</button></div>'
        : '<div class="dl-loading">正在加载版本列表...</div>';
      return;
    }
    const query = (dlSearch?.value || '').toLowerCase();
    filteredVersions = allVersions.filter(v => {
      if (dlFilter !== 'all' && v.type !== dlFilter) return false;
      if (query && !v.id.toLowerCase().includes(query)) return false;
      return true;
    });

    if (filteredVersions.length === 0) {
      dlList.innerHTML = '<div class="dl-loading">没有找到匹配的版本</div>';
      return;
    }

    renderedCount = 0;
    dlList.innerHTML = '';
    appendVersionBatch();
    bindInstallButtons();
  }

  function buildVersionItem(v) {
    const date = new Date(v.releaseTime);
    const dateStr = `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, '0')}-${String(date.getDate()).padStart(2, '0')}`;
    const aprilFools = isAprilFools(v);
    const versionId = escapeHtml(v.id || '');
    const metaUrl = escapeHtml(v.url || '');
    const source = escapeHtml(dlSource);
    let icon, typeName, typeClass;
    if (aprilFools) {
      icon = '🎃'; typeName = '愚人节'; typeClass = 'april-fools';
    } else if (v.type === 'release') {
      icon = '📦'; typeName = '正式版'; typeClass = 'release';
    } else if (v.type === 'old_alpha') {
      icon = '🏚️'; typeName = '远古版'; typeClass = 'old_alpha';
    } else if (v.type === 'old_beta') {
      icon = '🧱'; typeName = '远古Beta'; typeClass = 'old_beta';
    } else {
      icon = '🧪'; typeName = '快照'; typeClass = 'snapshot';
    }
    return `
        <div class="dl-item">
          <div class="dl-item-icon ${typeClass}">${icon}</div>
          <div class="dl-item-info">
          <div class="dl-item-name">${versionId}</div>
          <div class="dl-item-meta">
            <span class="dl-item-type ${typeClass}">${typeName}</span>
            ${dateStr}
          </div>
        </div>
        <button class="dl-install-btn" data-version="${versionId}" data-url="${metaUrl}" data-source="${source}">安装</button>
      </div>
    `;
  }

  function appendVersionBatch() {
    const batch = filteredVersions.slice(renderedCount, renderedCount + BATCH_SIZE);
    if (batch.length === 0) return;
    dlList.insertAdjacentHTML('beforeend', batch.map(buildVersionItem).join(''));
    renderedCount += batch.length;
  }

  if (dlList) {
    dlList.addEventListener('click', event => {
      if (event.target.closest('.dl-retry-btn')) fetchVersions();
    });
    dlList.addEventListener('scroll', () => {
      if (dlList.scrollTop + dlList.clientHeight >= dlList.scrollHeight - 50) {
        if (renderedCount < filteredVersions.length) {
          appendVersionBatch();
          bindInstallButtons();
        }
      }
    });
  }

  function bindInstallButtons() {

    dlList.querySelectorAll('.dl-install-btn:not([data-bound])').forEach(btn => {
      btn.dataset.bound = '1';
      btn.addEventListener('click', async () => {
        const modal = document.getElementById('newInstanceModal');
        if (!modal || modal.open) return;
        const session = modalSession;
        const request = ++pendingInstallDialog;
        const downloadPage = document.getElementById('pageDownload');
        // 仅对仍有效的选择打开弹窗，避免策略查询迟到。
        const isCurrent = () => request === pendingInstallDialog && modalSession === session
          && !modal.open && btn.isConnected !== false
          && (!downloadPage || downloadPage.classList.contains('active'));
        const ver = btn.dataset.version;
        const url = btn.dataset.url;
        const source = dlSource;
        let accountRequired;
        try {
          accountRequired = await readGameDownloadAccountRequirement();
        } catch (error) {
          if (isCurrent()) showToast('读取游戏下载设置失败：' + sanitizeUiError(error), 'warn');
          return;
        }
        if (!isCurrent()) return;
        if (accountRequired && !getGameDownloadAccount()) {
          showToast('下载游戏前请先在设置页登录 Minecraft Java 正版账号', 'warn');
          return;
        }
        modalSession++;
        activeCreateSubmission = null;

        modal.dataset.mcVersion = ver;
        modal.dataset.downloadSource = source;
        modal.dataset.loaderReady = '1';
        modal.dataset.nameValid = '0';
        modal.dataset.suggestedName = ver;
        const createHint = document.getElementById('instCreateHint');
        if (createHint) {
          createHint.textContent = '';
          createHint.hidden = true;
        }
        const nameInput = document.getElementById('instNameInput');
        nameInput.value = `${ver}`;
        document.getElementById('instMetaUrl').value = url;
        refreshLoaderChoices(ver);
        modal
          ?.querySelector('.modal-header')
          ?.setAttribute('data-subtitle', '取个名，选个 Loader，就可以开整。');

        document.querySelectorAll('input[name="loader"]').forEach(el => {
          if (el.value === 'vanilla') el.checked = true;
        });
        document.querySelectorAll('.loader-radio-btn').forEach(el => el.classList.remove('active'));
        document.querySelector('input[value="vanilla"]').parentElement.classList.add('active');
        document.getElementById('loaderVersionGroup').style.display = 'none';
        loaderFetchToken++;

        const createBtn = document.getElementById('createInstBtn');
        createBtn.disabled = true;
        createBtn.textContent = '确认创建';
        validateInstanceName();

        modal.classList.remove('hidden');
        openAppModal(modal);
      });
    });
  }

  document.querySelectorAll('.dl-filter-btn[data-filter]').forEach(btn => {
    btn.addEventListener('click', () => {
      document.querySelectorAll('.dl-filter-btn[data-filter]').forEach(b => b.classList.remove('active'));
      btn.classList.add('active');
      dlFilter = btn.dataset.filter;
      renderVersions();
    });
  });

  const modal = document.getElementById('newInstanceModal');
  if (modal) {
    const closeBtn = document.getElementById('closeModalBtn');
    const cancelBtn = document.getElementById('cancelInstBtn');
    const createBtn = document.getElementById('createInstBtn');
    const loaderVersionGroup = document.getElementById('loaderVersionGroup');
    const loaderSelect = document.getElementById('instLoaderVersion');
    const loaderTargetSpinner = document.getElementById('loaderTargetVersion');
    const nameInput = document.getElementById('instNameInput');
    const nameHint = document.getElementById('instNameHint');
    const createHint = document.getElementById('instCreateHint');

    function showCreateError(message) {
      if (createHint) {
        createHint.textContent = message;
        createHint.hidden = !message;
      } else if (message) {
        showToast(message, 'warn');
      }
    }

    function updateCreateButtonState() {
      const loaderReady = modal.dataset.loaderReady !== '0';
      const nameValid = modal.dataset.nameValid === '1';
      createBtn.disabled = !!activeCreateSubmission || !loaderReady || !nameValid;
    }

    validateInstanceName = async function() {
      const token = ++nameCheckToken;
      const gameDir = localStorage.getItem('gameDir') || '';
      const name = (nameInput?.value || '').trim();
      const isCurrentCheck = () => token === nameCheckToken
        && gameDir === (localStorage.getItem('gameDir') || '');
      modal.dataset.nameValid = '0';
      updateCreateButtonState();
      nameInput?.classList.remove('has-error');
      if (nameHint) {
        nameHint.textContent = '';
        nameHint.classList.remove('error');
      }
      const nameError = !name ? '版本名称不能为空' : getJavaPathError(name, '版本名称');
      if (nameError) {
        if (nameHint) {
          nameHint.textContent = nameError;
          nameHint.classList.add('error');
        }
        nameInput?.classList.add('has-error');
        updateCreateButtonState();
        return false;
      }
      try {
        // 只检查目标目录是否占用，其他实例的损坏配置不会影响新建。
        const tauri = gameDir ? await waitForTauri() : null;
        if (!isCurrentCheck()) return false;
        const occupied = tauri ? await tauri.core.invoke('instance_name_occupied', { gameDir, name }) : false;
        if (!isCurrentCheck()) return false;
        if (occupied) {
          if (nameHint) {
            nameHint.textContent = '这个版本名称已经存在，请换一个名称';
            nameHint.classList.add('error');
          }
          nameInput?.classList.add('has-error');
          updateCreateButtonState();
          return false;
        }
        modal.dataset.nameValid = '1';
        updateCreateButtonState();
        return true;
      } catch (err) {
        if (!isCurrentCheck()) return false;
        if (nameHint) {
          nameHint.textContent = '名称检查失败：' + sanitizeUiError(err);
          nameHint.classList.add('error');
        }
        nameInput?.classList.add('has-error');
        updateCreateButtonState();
        return false;
      }
    };

    function closeModal() {
      if (nameCheckTimer) {
        clearTimeout(nameCheckTimer);
        nameCheckTimer = null;
      }
      nameCheckToken++;
      modalSession++;
      if (activeCreateSubmission) activeCreateSubmission.cancelled = true;
      activeCreateSubmission = null;
      if (modal.open) modal.close();
      modal.classList.add('hidden');
    }
    bindAppModalCancel(modal, closeModal);
    closeBtn.addEventListener('click', closeModal);
    cancelBtn.addEventListener('click', closeModal);
    nameInput?.addEventListener('input', () => {
      if (nameCheckTimer) clearTimeout(nameCheckTimer);
      nameCheckToken++;
      modal.dataset.nameValid = '0';
      nameInput.classList.remove('has-error');
      if (nameHint) {
        nameHint.textContent = '';
        nameHint.classList.remove('error');
      }
      updateCreateButtonState();
      nameCheckTimer = setTimeout(() => {
        nameCheckTimer = null;
        validateInstanceName();
      }, 250);
    });

    const loaderVersionCommands = new Map([
      ['fabric', 'get_fabric_versions'],
      ['forge', 'get_forge_versions'],
      ['neoforge', 'get_neoforge_versions'],
      ['quilt', 'get_quilt_versions'],
    ]);
    const loaderRetryButton = document.getElementById('loaderVersionRetryBtn');

    async function loadLoaderVersions(loader, mcVer) {
      const command = loaderVersionCommands.get(loader);
      if (!command) return;
      const fetchToken = ++loaderFetchToken;
      const session = modalSession;
      const isCurrent = () => fetchToken === loaderFetchToken && session === modalSession
        && !modal.classList.contains('hidden') && modal.dataset.mcVersion === mcVer
        && document.querySelector('input[name="loader"]:checked')?.value === loader;
      const offerRetry = () => {
        if (!loaderRetryButton) return;
        loaderRetryButton.onclick = () => {
          if (isCurrent()) return loadLoaderVersions(loader, mcVer);
        };
        loaderRetryButton.hidden = false;
      };
      if (loaderRetryButton) loaderRetryButton.hidden = true;
      loaderVersionGroup.style.display = 'block';
      loaderSelect.innerHTML = '';
      loaderTargetSpinner.textContent = '加载中...';
      modal.dataset.loaderReady = '0';
      updateCreateButtonState();

      try {
        const tauri = await waitForTauri();
        if (!isCurrent()) return;
        const result = await tauri.core.invoke(command, { mcVersion: mcVer });
        if (!isCurrent()) return;
        const mirrorOnly = loader === 'fabric' && !Array.isArray(result);
        const versions = mirrorOnly ? result.versions : result;
        loaderTargetSpinner.textContent = mirrorOnly ? result.message : (versions.length ? '' : ' 无可用版本');
        if (mirrorOnly) offerRetry();
        versions.forEach(version => {
          const option = document.createElement('option');
          option.value = option.textContent = version;
          option.disabled = mirrorOnly;
          loaderSelect.appendChild(option);
        });
        modal.dataset.loaderReady = !mirrorOnly && versions.length ? '1' : '0';
        updateCreateButtonState();
      } catch (error) {
        if (!isCurrent()) return;
        loaderTargetSpinner.textContent = ' 获取失败';
        offerRetry();
        console.error(error);
      }
    }

    document.querySelectorAll('input[name="loader"]').forEach(radio => {
      radio.addEventListener('change', () => {
        document.querySelectorAll('.loader-radio-btn').forEach(label => label.classList.remove('active'));
        radio.parentElement.classList.add('active');
        const loader = radio.value;
        const mcVer = modal.dataset.mcVersion || '';

        const suggestedName = loader === 'vanilla' ? mcVer : `${mcVer}-${loader}`;
        if (!nameInput.value.trim() || nameInput.value === (modal.dataset.suggestedName ?? mcVer)) {
          nameInput.value = suggestedName;
        }
        modal.dataset.suggestedName = suggestedName;
        validateInstanceName();
        if (loader !== 'vanilla') {
          return loadLoaderVersions(loader, mcVer);
        }
        loaderFetchToken++;
        if (loaderRetryButton) loaderRetryButton.hidden = true;
        loaderVersionGroup.style.display = 'none';
        loaderSelect.innerHTML = '';
        loaderTargetSpinner.textContent = '';
        modal.dataset.loaderReady = '1';
        updateCreateButtonState();
      });
    });

    createBtn.addEventListener('click', async () => {
      if (activeCreateSubmission || modal.classList.contains('hidden')) return;
      const initialGameDir = localStorage.getItem('gameDir') || '';
      if (!hasSelectedGameDirectory(initialGameDir)) {
        // Windows 未选择目录时禁止让后端回退到默认 .minecraft。
        showCreateError('请先在设置页选择游戏目录');
        return;
      }
      const pathError = getJavaPathError(initialGameDir);
      if (pathError) {
        showCreateError(pathError);
        return;
      }
      const mcVer = modal.dataset.mcVersion || '';
      const name = document.getElementById('instNameInput').value.trim() || mcVer;
      const metaUrl = document.getElementById('instMetaUrl').value;
      const downloadSource = modal.dataset.downloadSource || dlSource;
      const loaderRadio = document.querySelector('input[name="loader"]:checked');
      if (!loaderRadio) return;
      const loaderType = loaderRadio.value;
      const loaderVer = loaderSelect.value || '';
      if (modal.dataset.loaderReady === '0') return;

      let accountRequired;
      const submission = { session: modalSession, uuid: null, cancelled: false };
      showCreateError('');
      activeCreateSubmission = submission;
      createBtn.disabled = true;
      createBtn.textContent = '准备安装...';

      const isCurrentSubmission = () => activeCreateSubmission === submission
        && modalSession === submission.session && (progressStarted || !modal.classList.contains('hidden'));
      const readSubmission = () => {
        if (submission.cancelled || terminalSettled || (!progressStarted && !isCurrentSubmission())) return null;
        const account = accountRequired ? getGameDownloadAccount() : null;
        if (accountRequired && account?.uuid !== submission.uuid) {
          throw new Error('下载所选的正版账号已切换或移除，请重新确认下载');
        }
        // 进度卡出现后，任务沿用已提交的选项，新弹窗只管理自己的草稿。
        const draftChanged = !progressStarted
            && (modal.dataset.mcVersion !== mcVer
              || nameInput.value.trim() !== name
              || document.getElementById('instMetaUrl').value !== metaUrl
              || (modal.dataset.downloadSource || dlSource) !== downloadSource
              || document.querySelector('input[name="loader"]:checked')?.value !== loaderType
              || (loaderSelect.value || '') !== loaderVer
              || modal.dataset.loaderReady === '0');
        if (localStorage.getItem('gameDir') !== initialGameDir || draftChanged) {
          throw new Error('安装选项已更改，请重新确认下载');
        }
        return { account };
      };

      let unlisten = null;
      let cancelController = null;
      const dlActiveList = document.getElementById('dlActiveList');
      let dlId = null;
      let eventNameAcquired = false;
      let progressStarted = false;
      let backendReady = false;
      let installAccepted = false;
      let activeProgressId = null;
      let terminalWatcher = null;
      let terminalSettled = false;
      let cancelRefreshWait = null;
      const setVerificationCancelState = canCancel => {
        const button = document.getElementById(`${dlId}-cancel`);
        if (!button) return;
        button.disabled = !canCancel;
        button.setAttribute('title', canCancel ? '取消安装' : '等待任务登记');
      };
      const stopListening = () => {
        const cleanup = unlisten;
        unlisten = null;
        try {
          // Tauri 注销返回 Promise，异步失败也要捕获，不能阻塞安装状态恢复。
          Promise.resolve(cleanup?.()).catch(error => console.warn('清理安装监听器失败:', error));
        }
        catch (error) { console.warn('清理安装监听器失败:', error); }
      };
      const releaseEventName = () => {
        if (!eventNameAcquired) return;
        eventNameAcquired = false;
        releaseInstallEventName(name, initialGameDir);
      };
      const finishInstall = (stage, detail, retainedPath) => {
        if (terminalSettled) return;
        terminalSettled = true;
        terminalWatcher?.stop();
        cancelController?.settle();
        releaseEventName();
        stopListening();
        renderInstallTerminal({
          taskId: dlId, stage, detail,
          statusElement: document.getElementById(`${dlId}-summary-text`),
          mainBar: document.getElementById(`${dlId}-main-bar`),
          stagesContainer: document.getElementById(`${dlId}-stages`),
          cancelButton: document.getElementById(`${dlId}-cancel`),
        });
        if (stage === 'error') reportDownloadFailure(dlId, '安装 ' + name + ' 失败', detail, retainedPath);
        if (stage === 'unknown') showToast(`${name}：${detail}`, 'warn', 8000);
        if (stage === 'done' || stage === 'unknown') loadInstalledVersions({ fresh: true });
        else loadInterruptedInstances();
        setTimeout(() => removeInstallProgressCard(dlActiveList, dlId), stage === 'done' ? 2000 : 3000);
      };
      try {
        const requirement = readGameDownloadAccountRequirement();
        accountRequired = typeof requirement === 'boolean' ? requirement : await requirement;
        if (!isCurrentSubmission()) return;
        if (accountRequired) {
          const selectedAccount = getGameDownloadAccount();
          if (!selectedAccount) {
            showCreateError('下载游戏前请先在设置页登录 Minecraft Java 正版账号');
            return;
          }
          submission.uuid = selectedAccount.uuid;
          createBtn.textContent = '正在验证正版账号...';
        }
        dlId = createUiTaskId('dl');
        if (!(await validateInstanceName()) || !readSubmission()) return;
        const tauri = await waitForTauri();
        if (!readSubmission()) return;
        const gameDir = initialGameDir;
        if (!acquireInstallEventName(name, gameDir)) throw new Error(`同名安装任务正在进行: ${name}`);
        eventNameAcquired = true;
        unlisten = await tauri.event.listen('install-progress', (event) => {
          const { task_id: taskId, stage, current, total, detail, retained_path: retainedPath } = event.payload || {};
          // 同名实例和迟到事件都不能改变本轮认证、取消或进度状态。
          if (taskId !== activeProgressId || terminalSettled) return;
          if (stage === 'done' || stage === 'error' || stage === 'cancelled') {
            finishInstall(stage, detail, retainedPath);
            return;
          }
          const verifying = stage === 'verifying_account';
          if (verifying && backendReady) return;
          if (!verifying) {
            backendReady = true;
            terminalWatcher.touch();
          }

          const stagesContainer = document.getElementById(`${dlId}-stages`);
          const summaryText = document.getElementById(`${dlId}-summary-text`);
          const mainBar = document.getElementById(`${dlId}-main-bar`);
          const cancelBtn = document.getElementById(`${dlId}-cancel`);
          if (stage === 'committing') cancelController?.markCommitting?.();
          else {
            cancelController?.markBackendReady();
            cancelBtn?.setAttribute('title', '取消安装');
          }

          if (stagesContainer) {
            renderInstallProgress({ taskId: dlId, stage, current, total, detail, statusElement: summaryText,
              mainBar, stagesContainer, preserveSummary: cancelController.shouldKeepSummary() });
          }
        });

        const confirmedSubmission = readSubmission();
        if (!confirmedSubmission) return;
        let { account } = confirmedSubmission;
        const needsInitialRefresh = accountRequired && !account.access_token;
        if (needsInitialRefresh) {
          createBtn.textContent = '正在刷新正版账号...';
          await refreshMsAccountForLaunch(account.uuid);
          const refreshedSubmission = readSubmission();
          if (!refreshedSubmission) return;
          account = refreshedSubmission.account;
        }
        if (accountRequired && !account.access_token) throw new Error('正版账号登录信息不完整，请在设置页重新登录');
        if (modal.open) modal.close();
        modal.classList.add('hidden');
        progressStarted = true;
        if (dlActiveList) {
          createInstallProgressCard(dlActiveList, dlId, name);
          const cancelButton = document.getElementById(`${dlId}-cancel`);
          setVerificationCancelState(false);
          const status = document.getElementById(`${dlId}-summary-text`);
          if (status) status.textContent = accountRequired ? '正在验证正版账号...' : '准备安装...';
          document.getElementById(`${dlId}-summary`)?.addEventListener('click', () => {
            openDownloadDetail(dlId, name, document.getElementById(`${dlId}-stages`));
          });
          cancelButton?.addEventListener('click', async (event) => {
            event.preventDefault();
            event.stopPropagation();
            if (cancelRefreshWait) {
              // 只结束本次安装的等待，同一账号的后台刷新还能为其他任务提供凭据。
              submission.cancelled = true;
              cancelRefreshWait();
              finishInstall('cancelled', '已取消安装');
            } else {
              await cancelController?.requestCancel();
            }
          });
        }
        const javaPath = localStorage.getItem('selectedJavaPath') || '';
        const javaMode = localStorage.getItem('javaMode') || 'auto';
        const install = (credentials, progressId) => {
          activeProgressId = progressId;
          cancelController = createInstallCancelController({
            tauri, fileName: name, gameDir, progressId,
            getCancelButton: () => document.getElementById(`${dlId}-cancel`),
            getStatusElement: () => document.getElementById(`${dlId}-summary-text`),
            requireBackendReady: true,
            logPrefix: 'install',
          });
          terminalWatcher = createInstallTerminalWatcher({
            tauri, fileName: name, gameDir, progressId,
            onMissing: detail => finishInstall('unknown', detail),
          });
          return tauri.core.invoke('create_instance', {
            progressId,
            name,
            mcVersion: mcVer,
            metaUrl,
            gameDir,
            loaderType,
            loaderVersion: loaderVer,
            javaPath,
            javaMode,
            useMirror: downloadSource === 'bmcl',
            ...getGameDownloadCredentials(credentials),
          });
        };
        try {
          await install(account, dlId);
        } catch (error) {
          // 已有访问凭据时先用原凭据验证，只在后端确认过期后补刷新。
          if (!accountRequired || error?.kind !== 'game-download-account-expired' || backendReady || terminalSettled) throw error;
          if (cancelController?.isCancelling()) {
            finishInstall('cancelled', '已取消安装');
            return;
          }
          // 401 的验证任务已结束，重试使用新的后端标识，进度卡仍对应原提交。
          terminalWatcher.stop();
          cancelController.settle();
          activeProgressId = null;
          setVerificationCancelState(false);
          const latest = readSubmission()?.account;
          if (!latest) throw new Error('安装选项已更改，请重新确认下载');
          if (latest.access_token === account.access_token) {
            if (needsInitialRefresh || !latest.refresh_token) throw error;
            const status = document.getElementById(`${dlId}-summary-text`);
            if (status) status.textContent = '正在刷新正版账号...';
            const cancelled = new Promise(resolve => { cancelRefreshWait = resolve; });
            setVerificationCancelState(true);
            try {
              await Promise.race([refreshMsAccountForLaunch(latest.uuid), cancelled]);
            } finally {
              cancelRefreshWait = null;
              if (!terminalSettled && !backendReady) setVerificationCancelState(false);
            }
            if (submission.cancelled || terminalSettled) return;
          }
          const refreshed = readSubmission()?.account;
          if (!refreshed) throw new Error('安装选项已更改，请重新确认下载');
          if (!refreshed.access_token) throw error;
          await install(refreshed, createUiTaskId('dl-retry'));
        }
        installAccepted = true;
        if (!terminalSettled) {
          backendReady = true;
          cancelController?.markBackendReady();
          document.getElementById(`${dlId}-cancel`)?.setAttribute('title', '取消安装');
          terminalWatcher.touch();
        }
      } catch (e) {
        if (terminalSettled || (!progressStarted && !isCurrentSubmission())) return;
        if (e?.kind === 'game-install-cancelled') {
          finishInstall('cancelled', e.message || '已取消安装');
          return;
        }
        const errorMessage = sanitizeUiError(e);
        if (!backendReady && isCurrentSubmission()) {
          showCreateError(errorMessage);
          if (progressStarted) {
            modal.classList.remove('hidden');
            openAppModal(modal);
          }
        }
        console.error('创建失败:', errorMessage);
        stopListening();
        const summaryText = document.getElementById(`${dlId}-summary-text`);
        const stagesContainer = document.getElementById(`${dlId}-stages`);
        const cancelBtn = document.getElementById(`${dlId}-cancel`);
        const mainBar = document.getElementById(`${dlId}-main-bar`);
        renderInstallTerminal({ taskId: dlId, stage: 'error', detail: errorMessage, statusElement: summaryText, mainBar, stagesContainer, cancelButton: cancelBtn });
        reportDownloadFailure(dlId, '安装 ' + name + ' 失败', e);
        if (progressStarted) loadInterruptedInstances();
        if (dlId) setTimeout(() => removeInstallProgressCard(dlActiveList, dlId), 8000);
      } finally {
        if (!installAccepted) {
          terminalWatcher?.stop();
          cancelController?.settle();
          releaseEventName();
          stopListening();
        }
        if (activeCreateSubmission === submission) {
          activeCreateSubmission = null;
          createBtn.textContent = '确认创建';
          updateCreateButtonState();
        }
      }
    });
  }

  if (dlSearch) {
    dlSearch.addEventListener('input', () => renderVersions());
  }

  if (dlList && allVersions.length === 0) fetchVersions();

  initModpackTab();

  console.log('🌸 下载页已初始化');
}

