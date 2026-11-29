let currentDetailInstance = null;
let currentDetailInfo = null;
let currentModList = [];
let currentModListFilter = 'all';
let modListComplete = false;
let modListLoadSeq = 0;
let modListRenderSeq = 0;
let modListStreamEventBound = false;
let modListStreamEventBinding = null;
let modListStreamRequestId = '';
let modListStreamGameDir = '';
let modListStreamContextSeq = 0;
const modListScanRequests = new Map();
let modUpdateSeq = 0;
let modUpdateCheckedKey = '';
let modUpdateLoadingKey = '';
let modUpdatePendingRefreshKey = '';
let modUpdateFailure = null;
let currentModUpdateList = [];
let currentModSourceLinks = [];
let currentOldModBackups = [];
let currentModRollbackRecords = [];
let currentModBulkTab = 'updates';
let modUpdateReady = false;
let modUpdatePlanGeneration = '';
const renderedModUpdatePlans = new WeakMap();
let modUpdateCacheEventBound = false;
let modUpdateCacheEventBinding = null;
let fabricUpgradeSeq = 0;
let fabricUpgradeRunning = false;
let fabricUpgradeCandidate = null;
let modAnalyzeSeq = 0;
let modRollbackListSeq = 0;
let oldModBackupListSeq = 0;
let _onlineSearchId = 0;
let instanceDetailContextSeq = 0;
let instanceSettingsModal = null;
let instanceSettingsContext = null;
let modBulkUpdateModal = null;
let quickAccessFitTimer = 0;
let instanceJvmPresetDraft = null;
const modpackExportTasks = new Map();
const activeModpackExportTaskKeys = new Map();
const activeOnlineModDownloads = new Map();
const onlineModDownloadResetTimers = new Map();
let modpackExportProgressUnlisten = null;
let modpackExportProgressBinding = null;

function isCurrentDetailContext(gameDir, instanceName) {
  return (localStorage.getItem('gameDir') || '') === gameDir
    && currentDetailInstance === instanceName;
}

function modpackExportTaskKey(gameDir, name) {
  return `${gameDir || ''}\u0000${name || ''}`;
}

function isModpackExportTaskActive(task) {
  return !!task && (task.running || task.inFlight);
}

function releaseModpackExportTask(task) {
  if (!task || isModpackExportTaskActive(task)) return;
  if (activeModpackExportTaskKeys.get(task.name) === task.key) {
    activeModpackExportTaskKeys.delete(task.name);
  }
  modpackExportTasks.delete(task.key);
}

function finishModpackExportTask(task) {
  task.running = false;
  task.inFlight = false;
  const modal = document.getElementById('modpackExportModal');
  if (modal?.dataset.exportTaskKey === task.key) {
    const start = modal.querySelector('#modpackExportStart');
    if (task.result || !start?.onclick) {
      if (modal.open) modal.close();
      modal.remove();
    } else renderModpackExportTaskState();
  }
  releaseModpackExportTask(task);
}

function getModpackExportTask(name, gameDir = localStorage.getItem('gameDir') || '') {
  if (!name) return null;
  const key = modpackExportTaskKey(gameDir, name);
  let task = modpackExportTasks.get(key);
  if (!task) {
    task = {
      key,
      gameDir,
      running: false,
      inFlight: false,
      name,
      format: '',
      progress: { stage: 'idle', current: 0, total: 100, detail: '' },
      result: null,
      error: null,
    };
    modpackExportTasks.set(key, task);
  }
  return task;
}

function cleanModpackArchiveName(name) {
  let cleaned = String(name || '').trim();
  while (/\.(zip|mrpack)$/i.test(cleaned)) {
    cleaned = cleaned.replace(/\.(zip|mrpack)$/i, '').trim();
  }
  return cleaned;
}

function showInstanceDetail(instanceName) {
  const instance = instancesCache.find(v => v.name === instanceName);
  if (!instance) return;

  closeInstanceSettingsModal();
  instanceDetailContextSeq++;
  modListRenderSeq++;
  currentModList = [];
  modListComplete = false;
  _onlineSearchId++;
  activeOnlineModVersionModalClose?.(null);
  modAnalyzeSeq++;
  modRollbackListSeq++;
  oldModBackupListSeq++;
  currentDetailInstance = instanceName;
  // 详情使用打开时的目录身份，不从后来刷新的同名卡片换取身份。
  currentDetailInfo = { ...instance };
  migrateInstanceSettings(instanceName, localStorage.getItem('gameDir') || '');
  const analyzeBtn = document.getElementById('instanceAnalyzeBtn');
  if (analyzeBtn) {
    analyzeBtn.disabled = false;
    analyzeBtn.textContent = 'MOD检测';
  }

  document.getElementById('instanceDetailName').textContent = instance.name;
  document.getElementById('instanceDetailMcVer').textContent = instance.mc_version;
  document.getElementById('instanceDetailLoader').textContent =
    instance.loader_type === 'vanilla' ? '原版' :
      instance.loader_type.charAt(0).toUpperCase() + instance.loader_type.slice(1);
  document.getElementById('instanceDetailLoaderVer').textContent =
    instance.loader_version || '-';
  updateInstanceSettingsSummary();
  scheduleQuickAccessFit();
  refreshFabricUpgradeButton();

  const pages = document.querySelectorAll('.page');
  const navItems = document.querySelectorAll('.nav-item');
  pages.forEach(p => p.classList.remove('active'));
  navItems.forEach(n => n.classList.remove('active'));
  document.getElementById('pageInstanceDetail').classList.add('active');

  switchModTab('installed');

  const search = document.getElementById('modSearchInput');
  if (search) search.value = '';
  const onlineSearch = document.getElementById('onlineModSearch');
  if (onlineSearch) onlineSearch.value = '';

  const onlineList = document.getElementById('onlineModList');
  if (onlineList) {
    delete onlineList.dataset.searchRequestId;
    const cacheKey = getOnlineSearchCacheKey(instance, currentOnlineCategory);
    const cached = readOnlineSearchCache(cacheKey);
    if (cached) {
      renderOnlineResults(cached, '');
    } else {
      const typeLabel = { mod: 'Mod', resourcepack: '材质包', shader: '光影包' }[currentOnlineCategory] || 'Mod';
      onlineList.innerHTML = `<div class="mod-list-empty">输入关键词搜索 Modrinth + CurseForge 上的全部 ${typeLabel} 版本</div>`;
    }
  }

  resetModUpdateState('正在读取更新缓存...');
  const modListEl = document.getElementById('modList');
  if (modListEl) modListEl.innerHTML = '<div class="mod-list-empty">加载中...</div>';
  updateLocalModCounts();
  const detailContextSeq = instanceDetailContextSeq;
  const detailGameDir = localStorage.getItem('gameDir') || '';
  requestAnimationFrame(() => {
    setTimeout(() => {
      if (detailContextSeq === instanceDetailContextSeq
          && isCurrentDetailContext(detailGameDir, instanceName)
          && document.getElementById('pageInstanceDetail')?.classList.contains('active')) {
        loadModList(instanceName);
      }
    }, 0);
  });
}

function readDetailInstanceSetting(prefix) {
  return readInstanceSetting(
    prefix,
    currentDetailInstance,
    localStorage.getItem('gameDir') || ''
  );
}

function updateInstanceSettingsSummary() {
  if (!currentDetailInstance) return;
  const summary = document.getElementById('instanceConfigBtn');
  if (!summary) return;
  const parts = [];
  const mem = readDetailInstanceSetting('mem');
  const javaMode = readDetailInstanceSetting('javaMode');
  const jvmPreset = getInstanceJvmPresetKey();
  if (mem) parts.push(`${mem} MB`);
  if (javaMode && javaMode !== 'global') parts.push(javaMode === 'auto' ? '自动 Java' : '指定 Java');
  if (jvmPreset === 'clean') parts.push('纯净 JVM');
  else if (jvmPreset !== 'global') parts.push('自定义 JVM');
  summary.textContent = parts.length ? `启动参数 (${parts.join(' · ')})` : '启动参数';
  scheduleQuickAccessFit();
}

function scheduleQuickAccessFit() {
  cancelAnimationFrame(quickAccessFitTimer);
  quickAccessFitTimer = requestAnimationFrame(fitQuickAccessRow);
}

function fitQuickAccessRow() {
  const row = document.querySelector('.instance-folder-row');
  if (!row) return;
  row.style.setProperty('--quick-access-scale', '1');

  const buttons = Array.from(row.querySelectorAll('.instance-folder-btn'))
    .filter(btn => !btn.hidden && btn.offsetParent !== null);
  if (!buttons.length) return;

  const style = getComputedStyle(row);
  const gap = parseFloat(style.columnGap || style.gap || '0') || 0;
  const needWidth = buttons.reduce((sum, btn) => sum + btn.offsetWidth, 0) + gap * (buttons.length - 1);
  const availableWidth = row.clientWidth || row.parentElement?.clientWidth || needWidth;
  const scale = needWidth > availableWidth && availableWidth > 0
    ? availableWidth / needWidth
    : 1;

  row.style.setProperty('--quick-access-scale', Math.min(1, scale).toFixed(4));
}

function setFabricUpgradeButton({ hidden = true, disabled = false, text = '更新', target = '' } = {}) {
  const btn = document.getElementById('instanceFabricUpdateBtn');
  if (!btn) return;
  btn.hidden = hidden;
  btn.disabled = disabled;
  btn.textContent = text;
  btn.dataset.targetLoader = target;
  if (hidden) btn.title = '';
}

function compareFabricLoaderVersions(left, right) {
  function parse(value) {
    const match = String(value || '').trim().match(/^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/);
    return match ? { core: match.slice(1, 4), pre: match[4]?.split('.') || null } : null;
  }
  function numeric(a, b) {
    a = a.replace(/^0+/, '') || '0';
    b = b.replace(/^0+/, '') || '0';
    return a.length !== b.length ? Math.sign(a.length - b.length) : (a > b ? 1 : a < b ? -1 : 0);
  }
  const a = parse(left), b = parse(right);
  if (!a || !b) return null;
  for (let index = 0; index < 3; index++) {
    const order = numeric(a.core[index], b.core[index]);
    if (order) return order;
  }
  if (!a.pre || !b.pre) return a.pre ? -1 : b.pre ? 1 : 0;
  for (let index = 0; index < Math.max(a.pre.length, b.pre.length); index++) {
    const x = a.pre[index], y = b.pre[index];
    if (x === undefined || y === undefined) return x === undefined ? -1 : 1;
    if (x === y) continue;
    const nx = /^\d+$/.test(x), ny = /^\d+$/.test(y);
    const order = nx && ny ? numeric(x, y) : nx !== ny ? (nx ? -1 : 1) : (x > y ? 1 : -1);
    if (order) return order;
  }
  return 0;
}

function pickFabricUpgradeTarget(versions, current) {
  // 镜像列表可能滞后或无序，只选择明确高于当前版本的最大候选。
  return (Array.isArray(versions) ? versions : []).reduce((latest, value) => {
    const candidate = String(value || '').trim();
    return compareFabricLoaderVersions(candidate, current) === 1
      && (!latest || compareFabricLoaderVersions(candidate, latest) === 1) ? candidate : latest;
  }, '');
}

async function refreshFabricUpgradeButton() {
  const seq = ++fabricUpgradeSeq;
  const info = currentDetailInfo || {};
  const instanceName = currentDetailInstance;
  const gameDir = localStorage.getItem('gameDir') || '';
  fabricUpgradeCandidate = null;
  setFabricUpgradeButton({ hidden: true });
  if (!instanceName || fabricUpgradeRunning || info.loader_type !== 'fabric' || !info.mc_version || !info.loader_version) return;

  try {
    const tauri = await waitForTauri();
    const versions = await tauri.core.invoke('get_fabric_versions', { mcVersion: info.mc_version });
    if (seq !== fabricUpgradeSeq || currentDetailInfo !== info
        || !isCurrentDetailContext(gameDir, instanceName)) return;
    if (!Array.isArray(versions)) {
      setFabricUpgradeButton({ hidden: false, disabled: true, text: '官方暂不可用' });
      const btn = document.getElementById('instanceFabricUpdateBtn');
      if (btn) btn.title = versions.message;
      return;
    }
    const latest = pickFabricUpgradeTarget(versions, info.loader_version);
    if (!latest) {
      setFabricUpgradeButton({ hidden: true });
      return;
    }
    const btn = document.getElementById('instanceFabricUpdateBtn');
    fabricUpgradeCandidate = { gameDir, instanceName, info, version: latest };
    setFabricUpgradeButton({ hidden: false, text: '更新', target: latest });
    if (btn) btn.title = `更新 Fabric Loader：${info.loader_version} -> ${latest}`;
  } catch (err) {
    console.warn('检查 Fabric Loader 更新失败:', err);
    if (seq === fabricUpgradeSeq && (localStorage.getItem('gameDir') || '') === gameDir) {
      setFabricUpgradeButton({ hidden: true });
    }
  }
}

function applyFabricUpgradeResult(result, gameDir, instanceName, instanceInfo) {
  const newLoaderVersion = result?.newLoaderVersion || '';
  const identity = instanceInfo?.instanceIdentity;
  if (!newLoaderVersion || !instanceName || !identity) return;
  instanceInfo.loader_version = newLoaderVersion;
  if ((localStorage.getItem('gameDir') || '') !== gameDir) return;
  const cached = instancesCache.find(item => item.name === instanceName && item.instanceIdentity === identity);
  if (cached) cached.loader_version = newLoaderVersion;
  if (!isCurrentDetailContext(gameDir, instanceName) || currentDetailInfo?.instanceIdentity !== identity) return;
  if (currentDetailInfo) currentDetailInfo.loader_version = newLoaderVersion;
  const loaderEl = document.getElementById('instanceDetailLoaderVer');
  if (loaderEl) loaderEl.textContent = newLoaderVersion;
}

async function upgradeCurrentFabricLoader() {
  if (fabricUpgradeRunning || !currentDetailInstance || currentDetailInfo?.loader_type !== 'fabric') return;
  const requestedInstance = currentDetailInstance;
  const requestedInfo = currentDetailInfo;
  const requestedMcVersion = requestedInfo?.mc_version || '';
  const expectedInstanceIdentity = requestedInfo?.instanceIdentity;
  const requestedGameDir = localStorage.getItem('gameDir') || '';
  const candidate = fabricUpgradeCandidate;
  const targetLoaderVersion = candidate?.version || '';
  const currentLoaderVersion = requestedInfo?.loader_version || '';
  const isCurrentCandidate = () => candidate === fabricUpgradeCandidate
    && candidate?.gameDir === requestedGameDir && candidate.instanceName === requestedInstance
    && candidate.info === requestedInfo && isCurrentDetailContext(requestedGameDir, requestedInstance)
    && currentDetailInfo === requestedInfo;
  if (!expectedInstanceIdentity || !targetLoaderVersion || !isCurrentCandidate()) return;

  const confirmed = await showConfirm(
    `将 Fabric Loader 从 ${currentLoaderVersion} 更新到 ${targetLoaderVersion}。\n更新前会备份版本配置，成功后自动删除备份。`,
    { title: '更新 Fabric Loader', confirmText: '开始更新' }
  );
  if (!confirmed) return;
  if (fabricUpgradeRunning || !isCurrentCandidate()) return;

  fabricUpgradeRunning = true;
  ++fabricUpgradeSeq;
  setFabricUpgradeButton({ hidden: false, disabled: true, text: '更新中...', target: targetLoaderVersion });

  let unlisten = null;
  try {
    const progressId = createUiTaskId('fabric');
    const tauri = await waitForTauri();
    unlisten = await tauri.event.listen('install-progress', (event) => {
      const payload = event.payload || {};
      if (payload.task_id !== progressId || !isCurrentCandidate()) return;
      if (!['fabric-upgrade', 'fabric-libs'].includes(payload.stage)) return;
      const current = Number(payload.current || 0);
      const total = Number(payload.total || 0);
      const text = total > 0 ? `更新 ${current}/${total}` : '更新中...';
      setFabricUpgradeButton({ hidden: false, disabled: true, text, target: targetLoaderVersion });
    });

    if (!isCurrentCandidate()) return;
    const result = await tauri.core.invoke('upgrade_fabric_loader', {
      progressId,
      gameDir: requestedGameDir,
      name: requestedInstance,
      expectedInstanceIdentity,
      mcVersion: requestedMcVersion,
      currentLoaderVersion,
      targetLoaderVersion,
      useMirror: localStorage.getItem('downloadSource') === 'bmcl',
    });
    applyFabricUpgradeResult(result, requestedGameDir, requestedInstance, requestedInfo);
    if (isCurrentCandidate()) {
      setFabricUpgradeButton({ hidden: true });
      showToast(`Fabric Loader 已更新到 ${result?.newLoaderVersion || targetLoaderVersion}`, 'success');
    }
  } catch (err) {
    if (isCurrentCandidate()) {
      showToast('Fabric Loader 更新失败: ' + err, 'error', 10000);
      setFabricUpgradeButton({ hidden: false, disabled: false, text: '更新', target: targetLoaderVersion });
    } else {
      console.warn(`Fabric Loader 更新失败 (${requestedInstance}):`, err);
    }
  } finally {
    try {
      Promise.resolve(unlisten?.()).catch(error => console.warn('清理 Fabric 更新监听失败:', error));
    } catch (error) {
      console.warn('清理 Fabric 更新监听失败:', error);
    }
    fabricUpgradeRunning = false;
    if (currentDetailInfo?.loader_type === 'fabric') refreshFabricUpgradeButton();
  }
}

function getInstanceJvmPresetKey() {
  if (!currentDetailInstance) return 'global';
  const saved = readDetailInstanceSetting('jvmPreset');
  if (saved && (saved === 'global' || OAOI_JVM_PRESETS?.[saved])) return saved;
  const value = readDetailInstanceSetting('jvmArgs');
  if (value === null) return 'global';
  return typeof getJvmArgsPresetByValue === 'function'
    ? getJvmArgsPresetByValue(value)
    : 'custom';
}

function updateInstanceJvmPresetUI() {
  const row = document.getElementById('instanceJvmPresetRow');
  const input = document.getElementById('instanceJvmArgsInput');
  if (!row || !input) return;
  const preset = instanceJvmPresetDraft || getInstanceJvmPresetKey();
  row.querySelectorAll('.instance-jvm-preset').forEach(btn => {
    btn.classList.toggle('active', btn.dataset.preset === preset);
  });
  input.disabled = preset === 'global' || preset === 'clean';
  input.placeholder = preset === 'global'
    ? '跟随全局 JVM 参数'
    : preset === 'clean'
      ? '纯净模式：不添加额外 JVM 参数'
      : '可继续编辑，编辑后变为自定义';
}

function setInstanceJvmPreset(preset) {
  const input = document.getElementById('instanceJvmArgsInput');
  if (!input) return;
  instanceJvmPresetDraft = preset;
  if (preset === 'global') {
    input.value = '';
  } else if (preset === 'clean') {
    input.value = '';
  } else if (preset !== 'custom' && OAOI_JVM_PRESETS?.[preset]) {
    input.value = OAOI_JVM_PRESETS[preset].args || '';
  }
  updateInstanceJvmPresetUI();
}

function reportInstanceDialogIssue(status, message, type = 'warn') {
  if (status?.closest?.('dialog[open]')) status.textContent = message;
  else showToast(message, type);
}

function closeInstanceSettingsModal() {
  if (instanceSettingsModal?.open) instanceSettingsModal.close();
  instanceSettingsModal?.remove();
  instanceSettingsModal = null;
  instanceSettingsContext = null;
  instanceJvmPresetDraft = null;
}

function getCurrentInstanceSettingsContext() {
  const context = instanceSettingsContext;
  if (context && context.sequence === instanceDetailContextSeq
      && isCurrentDetailContext(context.gameDir, context.instanceName)) return context;
  // 草稿属于打开弹窗时的实例和目录，切换后不能保存或清空新的实例设置。
  closeInstanceSettingsModal();
  return null;
}

function ensureInstanceSettingsModal() {
  if (instanceSettingsModal) return instanceSettingsModal;
  const modal = document.createElement('dialog');
  modal.id = 'instanceSettingsModal';
  modal.setAttribute('aria-labelledby', 'instanceSettingsTitle');
  modal.className = 'hidden instance-settings-modal oaoi-modal-host';
  modal.innerHTML = `
    <div class="modal-content oaoi-modal-card" data-no-drag>
      <div class="modal-header">
        <h2 id="instanceSettingsTitle">参数设置</h2>
        <button class="modal-close" id="instanceSettingsModalClose" type="button" aria-label="关闭参数设置">&times;</button>
      </div>
      <div class="modal-body">
        <div class="instance-settings-grid">
          <label class="instance-setting-field">
            <span>内存 MB</span>
            <input type="number" id="instanceMemInput" min="512" step="512" placeholder="跟随默认">
          </label>
          <label class="instance-setting-field">
            <span>Java</span>
            <select id="instanceJavaMode">
              <option value="global">跟随全局</option>
              <option value="auto">自动匹配</option>
              <option value="manual">指定路径</option>
            </select>
          </label>
          <label class="instance-setting-field instance-setting-wide" id="instanceJavaPathRow">
            <span>Java 路径</span>
            <div class="instance-path-row">
              <input type="text" id="instanceJavaPathInput" placeholder="留空则使用全局 Java 路径">
              <button type="button" id="instanceUseGlobalJavaBtn">使用全局</button>
            </div>
          </label>
          <label class="instance-setting-field instance-setting-wide">
            <span>JVM 参数</span>
            <div class="instance-jvm-preset-row" id="instanceJvmPresetRow">
              <button type="button" class="instance-jvm-preset active" data-preset="global">跟随全局</button>
              <button type="button" class="instance-jvm-preset" data-preset="recommended">推荐</button>
              <button type="button" class="instance-jvm-preset" data-preset="compat">兼容</button>
              <button type="button" class="instance-jvm-preset" data-preset="clean">纯净</button>
              <button type="button" class="instance-jvm-preset" data-preset="custom">自定义</button>
            </div>
            <textarea id="instanceJvmArgsInput" class="instance-jvm-args-textarea" spellcheck="false" placeholder="留空则跟随全局 JVM 参数"></textarea>
          </label>
        </div>
        <div class="instance-settings-actions">
          <button type="button" id="instanceSettingsSave">保存设置</button>
          <button type="button" id="instanceSettingsReset">恢复默认</button>
          <span id="instanceSettingsHint" role="status"></span>
        </div>
      </div>
    </div>
  `;
  document.body.appendChild(modal);
  instanceSettingsModal = modal;

  const close = () => {
    if (instanceSettingsModal === modal) closeInstanceSettingsModal();
  };
  bindAppModalCancel(modal, close);
  modal.querySelector('#instanceSettingsModalClose')?.addEventListener('click', close);
  modal.addEventListener('click', (e) => {
    if (e.target === modal) close();
  });
  modal.querySelector('#instanceJavaMode')?.addEventListener('change', updateInstanceJavaPathState);
  modal.querySelector('#instanceUseGlobalJavaBtn')?.addEventListener('click', () => {
    const input = modal.querySelector('#instanceJavaPathInput');
    if (input) input.value = localStorage.getItem('selectedJavaPath') || '';
  });
  modal.querySelector('#instanceSettingsSave')?.addEventListener('click', saveInstanceSettings);
  modal.querySelector('#instanceSettingsReset')?.addEventListener('click', resetInstanceSettings);
  modal.querySelectorAll('.instance-jvm-preset').forEach(btn => {
    btn.addEventListener('click', () => setInstanceJvmPreset(btn.dataset.preset));
  });
  modal.querySelector('#instanceJvmArgsInput')?.addEventListener('input', () => {
    instanceJvmPresetDraft = 'custom';
    updateInstanceJvmPresetUI();
  });
  return modal;
}

function showInstanceSettingsModal() {
  if (!currentDetailInstance) return;
  const modal = ensureInstanceSettingsModal();
  instanceSettingsContext = {
    instanceName: currentDetailInstance,
    gameDir: localStorage.getItem('gameDir') || '',
    sequence: instanceDetailContextSeq,
  };
  loadInstanceSettings();
  modal.classList.remove('hidden');
  openAppModal(modal);
}

function updateInstanceJavaPathState() {
  const mode = document.getElementById('instanceJavaMode')?.value || 'global';
  const pathInput = document.getElementById('instanceJavaPathInput');
  const useGlobalBtn = document.getElementById('instanceUseGlobalJavaBtn');
  const manual = mode === 'manual';
  if (pathInput) pathInput.disabled = !manual;
  if (useGlobalBtn) useGlobalBtn.disabled = !manual;
}

function loadInstanceSettings() {
  if (!currentDetailInstance) return;
  instanceJvmPresetDraft = getInstanceJvmPresetKey();
  const memInput = document.getElementById('instanceMemInput');
  const javaMode = document.getElementById('instanceJavaMode');
  const javaPath = document.getElementById('instanceJavaPathInput');
  const jvmArgs = document.getElementById('instanceJvmArgsInput');
  const hint = document.getElementById('instanceSettingsHint');
  const globalMem = parseInt(localStorage.getItem('memAlloc') || '4096') || 4096;
  const memoryMode = localStorage.getItem('memoryMode') || 'manual';
  const autoMemory = typeof getInstanceAutoMemory === 'function'
    ? getInstanceAutoMemory(currentDetailInfo)
    : null;
  const fallbackText = memoryMode === 'auto' && autoMemory
    ? `自动 ${autoMemory.memory} MB（${autoMemory.source}）`
    : `全局手动 ${globalMem} MB`;

  if (memInput) {
    memInput.value = readDetailInstanceSetting('mem') || '';
    memInput.placeholder = `留空使用${fallbackText}`;
  }
  if (javaMode) javaMode.value = readDetailInstanceSetting('javaMode') || 'global';
  if (javaPath) javaPath.value = readDetailInstanceSetting('javaPath') || '';
  if (jvmArgs) jvmArgs.value = readDetailInstanceSetting('jvmArgs') || '';
  if (hint) {
    hint.textContent = `留空会使用${fallbackText}，其它项跟随全局`;
  }
  updateInstanceSettingsSummary();
  updateInstanceJavaPathState();
  updateInstanceJvmPresetUI();
}

async function saveInstanceSettings() {
  const context = getCurrentInstanceSettingsContext();
  if (!context || context.pendingSave) return;
  const memInput = document.getElementById('instanceMemInput');
  const javaMode = document.getElementById('instanceJavaMode');
  const javaPath = document.getElementById('instanceJavaPathInput');
  const jvmArgs = document.getElementById('instanceJvmArgsInput');
  const hint = document.getElementById('instanceSettingsHint');

  const memValue = (memInput?.value || '').trim();
  const parsedMemory = memInput?.valueAsNumber;
  const maxMemory = Number(document.getElementById('memValue')?.max) || Number.MAX_SAFE_INTEGER;
  // 数字输入无法解析时 value 也是空串，只有用户实际留空才清除覆盖。
  if (memInput?.validity?.badInput
      || (memValue && (!Number.isInteger(parsedMemory) || parsedMemory < 512 || parsedMemory > maxMemory))) {
    reportInstanceDialogIssue(hint, `内存必须是 512 MB 到 ${maxMemory} MB 之间的整数`);
    return;
  }

  const modeValue = javaMode?.value || 'global';
  const enteredJavaPath = (javaPath?.value || '').trim();
  const jvmValue = (jvmArgs?.value || '').trim();
  const jvmPreset = instanceJvmPresetDraft || getInstanceJvmPresetKey();
  const resolvedPreset = ['global', 'clean'].includes(jvmPreset)
    ? jvmPreset
    : typeof getJvmArgsPresetByValue === 'function' ? getJvmArgsPresetByValue(jvmValue) : 'custom';
  const settings = {
    mem: memValue ? String(parsedMemory) : null,
    javaMode: modeValue === 'global' ? null : modeValue,
    javaPath: enteredJavaPath || null,
    jvmArgs: jvmPreset === 'global' ? null : jvmPreset === 'clean' ? '' : jvmValue,
    jvmPreset: resolvedPreset === 'global' ? null : resolvedPreset,
  };
  if (modeValue === 'manual' && enteredJavaPath) {
    const saveButton = document.getElementById('instanceSettingsSave');
    const attempt = {};
    context.pendingSave = attempt;
    if (saveButton) saveButton.disabled = true;
    // 探测可能晚于草稿修改、恢复默认或切换实例，原确认只对这次草稿有效。
    const isCurrent = () => instanceSettingsContext === context
      && context.pendingSave === attempt && context.sequence === instanceDetailContextSeq
      && isCurrentDetailContext(context.gameDir, context.instanceName)
      && javaMode.value === modeValue && (javaPath.value || '').trim() === enteredJavaPath
      && (memInput?.value || '').trim() === memValue && (jvmArgs?.value || '').trim() === jvmValue
      && (instanceJvmPresetDraft || getInstanceJvmPresetKey()) === jvmPreset;
    try {
      const verified = await confirmJavaExecutable(enteredJavaPath, isCurrent);
      if (!verified || !isCurrent()) return;
      settings.javaPath = verified.path;
      javaPath.value = verified.path;
    } catch (error) {
      if (isCurrent()) reportInstanceDialogIssue(hint, `无法确认实例 Java：${sanitizeUiError(error)}`, 'error');
      return;
    } finally {
      if (context.pendingSave === attempt) {
        context.pendingSave = null;
        if (saveButton) saveButton.disabled = false;
      }
    }
  }
  try {
    for (const [prefix, value] of Object.entries(settings)) {
      writeInstanceSetting(prefix, context.instanceName, context.gameDir, value);
    }
  } catch (error) {
    reportInstanceDialogIssue(hint, `部分启动参数未能保存：${sanitizeUiError(error)}`, 'error');
    return;
  }
  instanceJvmPresetDraft = resolvedPreset;

  if (hint) {
    hint.textContent = '已保存';
    setTimeout(() => { if (hint.textContent === '已保存') hint.textContent = '留空则使用全局设置'; }, 1800);
  }
  updateInstanceSettingsSummary();
}

function resetInstanceSettings() {
  const context = getCurrentInstanceSettingsContext();
  if (!context) return;
  context.pendingSave = null;
  const saveButton = document.getElementById('instanceSettingsSave');
  if (saveButton) saveButton.disabled = false;
  const cleared = removeInstanceSettings(context.instanceName, context.gameDir);
  instanceJvmPresetDraft = null;
  loadInstanceSettings();
  const hint = document.getElementById('instanceSettingsHint');
  if (!cleared) {
    reportInstanceDialogIssue(hint, '部分启动参数未能恢复默认，请重试', 'error');
    return;
  }
  if (hint) {
    hint.textContent = '已恢复默认';
    setTimeout(() => { if (hint.textContent === '已恢复默认') hint.textContent = '留空则使用全局设置'; }, 1800);
  }
}

function ensureModpackExportModal() {
  let modal = document.getElementById('modpackExportModal');
  if (modal) return modal;

  document.body.insertAdjacentHTML('beforeend', `
    <dialog class="hidden modpack-export-modal oaoi-modal-host" id="modpackExportModal" aria-label="导出整合包" data-no-drag>
      <div class="modal-content oaoi-modal-card" data-no-drag>
        <div class="modal-header">
          <button class="modal-close" id="modpackExportClose" type="button" aria-label="关闭导出整合包">&times;</button>
        </div>
        <div class="modal-body">
          <div class="export-top-row">
            <label class="export-format-card active">
              <input type="radio" name="modpackExportFormat" value="modrinth" checked>
              <span>Modrinth 标准包</span>
              <small>.mrpack</small>
            </label>
            <label class="export-format-card">
              <input type="radio" name="modpackExportFormat" value="curseforge">
              <span>CurseForge 标准包</span>
              <small>.zip</small>
            </label>
            <label class="export-name-row">
              <span>名称</span>
              <input type="text" id="modpackExportName" maxlength="80" placeholder="整合包名称">
            </label>
            <label class="export-version-row">
              <span>版本</span>
              <input type="text" id="modpackExportVersion" maxlength="40" placeholder="1.0.0">
            </label>
          </div>
          <div class="export-output-row">
            <span>保存到</span>
            <button type="button" id="modpackExportOutputBtn">选择目录</button>
            <em id="modpackExportOutputPath"></em>
          </div>
          <div class="export-toolbar">
            <span id="modpackExportSummary" role="status">扫描中...</span>
            <div>
              <button type="button" id="modpackExportDefault">推荐项</button>
              <button type="button" id="modpackExportAll">全选</button>
            </div>
          </div>
          <section class="export-format-warning" id="modpackExportFormatWarning" hidden>
            <p id="modpackExportFormatWarningText" role="status"></p>
            <pre id="modpackExportFormatWarningPaths" data-copyable-text tabindex="0" aria-label="缺少 .mrpack 下载地址的文件"></pre>
            <p>继续导出会尝试核对其他来源。也可以使用已有的 CurseForge 来源。</p>
            <button type="button" class="btn btn-secondary" id="modpackExportSwitchToZip">切换到 CurseForge ZIP</button>
          </section>
          <p class="export-format-warning" id="modpackExportPreviewWarning" role="status" hidden></p>
          <div class="export-progress hidden" id="modpackExportProgress">
            <div class="export-progress-head">
              <span id="modpackExportProgressText">准备导出...</span>
              <strong id="modpackExportProgressCount">0%</strong>
            </div>
            <div class="export-progress-track">
              <div class="export-progress-bar" id="modpackExportProgressBar"></div>
            </div>
          </div>
          <div class="export-item-list" id="modpackExportItems">
            <div class="mod-list-empty">正在扫描当前版本文件夹...</div>
          </div>
        </div>
        <div class="modal-footer">
          <button class="btn btn-secondary" id="modpackExportCancel">取消</button>
          <button class="btn btn-primary" id="modpackExportStart">开始导出</button>
        </div>
      </div>
    </dialog>
  `);
  return document.getElementById('modpackExportModal');
}

function renderModpackExportTaskState() {
  const modal = document.getElementById('modpackExportModal');
  if (!modal) return;
  const task = modpackExportTasks.get(modal.dataset.exportTaskKey || '');
  if (!task) return;
  const progressEl = document.getElementById('modpackExportProgress');
  const progressText = document.getElementById('modpackExportProgressText');
  const progressCount = document.getElementById('modpackExportProgressCount');
  const progressBar = document.getElementById('modpackExportProgressBar');
  const summaryEl = document.getElementById('modpackExportSummary');
  const startBtn = document.getElementById('modpackExportStart');
  const defaultBtn = document.getElementById('modpackExportDefault');
  const allBtn = document.getElementById('modpackExportAll');

  const progress = task.progress || {};
  const total = Number(progress.total || 0);
  const current = Number(progress.current || 0);
  const pct = total > 0 ? Math.max(0, Math.min(100, Math.round((current / total) * 100))) : 0;
  const detail = progress.detail || '正在导出...';

  const taskActive = isModpackExportTaskActive(task);
  if (progressEl) {
    progressEl.classList.toggle('hidden', !taskActive && !task.result && !task.error);
    progressEl.classList.toggle('has-error', Boolean(task.error));
  }
  if (progressText) progressText.textContent = task.error || detail;
  if (progressCount) progressCount.textContent = task.error ? '失败' : `${pct}%`;
  if (progressBar) progressBar.style.width = task.error ? '100%' : `${pct}%`;
  if (summaryEl && taskActive) summaryEl.textContent = `正在导出 ${task.format || ''}`;
  if (startBtn) {
    startBtn.disabled = taskActive;
    startBtn.textContent = taskActive ? '导出中...' : '开始导出';
  }
  if (defaultBtn) defaultBtn.disabled = taskActive;
  if (allBtn) allBtn.disabled = taskActive;
}

async function ensureModpackExportProgressListener(tauri) {
  if (modpackExportProgressUnlisten || !tauri?.event?.listen) return;
  if (modpackExportProgressBinding) return modpackExportProgressBinding;
  modpackExportProgressBinding = tauri.event.listen('modpack-export-progress', (event) => {
    const payload = event.payload || {};
    const taskKey = activeModpackExportTaskKeys.get(payload.name);
    const task = taskKey ? modpackExportTasks.get(taskKey) : null;
    if (!task) return;
    task.progress = {
      stage: payload.stage || '',
      current: Number(payload.current || 0),
      total: Number(payload.total || 0),
      detail: payload.detail || '',
    };
    if (payload.stage === 'done') {
      task.running = false;
    } else if (payload.stage === 'error') {
      task.running = false;
      task.error = payload.detail || '导出失败';
    }
    const modal = document.getElementById('modpackExportModal');
    if (modal?.dataset.exportTaskKey === task.key) renderModpackExportTaskState();
  });
  try {
    modpackExportProgressUnlisten = await modpackExportProgressBinding;
  } finally {
    modpackExportProgressBinding = null;
  }
}

function showModpackExportModal() {
  if (!currentDetailInstance) return;
  const requestedInstance = currentDetailInstance;
  const requestedInfo = currentDetailInfo;
  const expectedInstanceIdentity = requestedInfo?.instanceIdentity;
  if (!expectedInstanceIdentity) {
    showToast('无法确认实例身份，请刷新实例列表后重试', 'warn');
    return;
  }
  const gameDir = localStorage.getItem('gameDir') || '';
  const exportTask = getModpackExportTask(requestedInstance, gameDir);
  const modal = ensureModpackExportModal();
  if (modal.open) return;
  modal.dataset.exportInstance = requestedInstance;
  modal.dataset.exportGameDir = gameDir;
  modal.dataset.exportTaskKey = exportTask.key;
  const listEl = document.getElementById('modpackExportItems');
  const summaryEl = document.getElementById('modpackExportSummary');
  const startBtn = document.getElementById('modpackExportStart');
  const closeBtn = document.getElementById('modpackExportClose');
  const cancelBtn = document.getElementById('modpackExportCancel');
  const nameInput = document.getElementById('modpackExportName');
  const versionInput = document.getElementById('modpackExportVersion');
  const outputBtn = document.getElementById('modpackExportOutputBtn');
  const outputPathEl = document.getElementById('modpackExportOutputPath');
  const previewWarning = document.getElementById('modpackExportPreviewWarning');
  const formatWarning = document.getElementById('modpackExportFormatWarning');
  const formatWarningText = document.getElementById('modpackExportFormatWarningText');
  const formatWarningPaths = document.getElementById('modpackExportFormatWarningPaths');
  const switchToZip = document.getElementById('modpackExportSwitchToZip');
  let exportItems = null;
  let closed = false;
  const isCurrent = () => isCurrentDetailContext(gameDir, requestedInstance)
    && currentDetailInfo?.instanceIdentity === expectedInstanceIdentity;

  const close = () => {
    closed = true;
    if (modal.open) modal.close();
    modal.remove();
    releaseModpackExportTask(exportTask);
  };
  modal.classList.remove('hidden');
  bindAppModalCancel(modal, close);
  openAppModal(modal);
  if (previewWarning) previewWarning.hidden = true;
  listEl.innerHTML = '<div class="mod-list-empty">正在扫描当前版本文件夹...</div>';
  summaryEl.textContent = '扫描中...';
  startBtn.disabled = true;
  startBtn.textContent = '开始导出';
  if (nameInput) {
    const defaultName = cleanModpackArchiveName(requestedInfo?.name || requestedInstance);
    nameInput.value = defaultName || requestedInstance;
  }
  if (versionInput && !versionInput.value.trim()) {
    versionInput.value = '1.0.0';
  }
  const defaultOutputDir = localStorage.getItem('modpackExportOutputDir') || (gameDir ? `${gameDir}\\exports` : '');
  if (outputPathEl) {
    outputPathEl.textContent = defaultOutputDir || '默认 exports';
    outputPathEl.title = defaultOutputDir || '默认 exports';
    modal.dataset.exportOutputDir = defaultOutputDir;
  }
  if (outputBtn) {
    outputBtn.onclick = async () => {
      try {
        const tauri = await waitForTauri();
        const selected = await tauri.dialog.open({
          title: '选择整合包导出位置',
          directory: true,
        });
        if (selected) {
          modal.dataset.exportOutputDir = selected;
          localStorage.setItem('modpackExportOutputDir', selected);
          if (outputPathEl) {
            outputPathEl.textContent = selected;
            outputPathEl.title = selected;
          }
        }
      } catch (err) {
        console.warn('选择导出位置失败:', err);
        reportInstanceDialogIssue(summaryEl, '选择导出位置失败: ' + err, 'error');
      }
    };
  }
  if (!isModpackExportTaskActive(exportTask)) {
    exportTask.result = null;
    exportTask.error = null;
    document.getElementById('modpackExportProgress')?.classList.add('hidden');
  }

  closeBtn.onclick = close;
  cancelBtn.onclick = close;
  modal.onclick = (e) => {
    if (e.target === modal) close();
  };

  if (isModpackExportTaskActive(exportTask)) {
    if (formatWarning) formatWarning.hidden = true;
    listEl.innerHTML = '<div class="mod-list-empty">导出正在后台进行，关闭窗口不会取消任务。</div>';
    renderModpackExportTaskState();
    return;
  }

  const getFormat = () => modal.querySelector('input[name="modpackExportFormat"]:checked')?.value || 'modrinth';
  const refreshSummary = () => {
    if (!exportItems) return;
    const selected = Array.from(listEl.querySelectorAll('input[type="checkbox"]:checked'), input => input.value);
    const totalCount = exportItems.length;
    summaryEl.textContent = totalCount ? `已选 ${selected.length}/${totalCount}` : '没有可导出的文件';
    if (!formatWarning) return;
    if (getFormat() !== 'modrinth') {
      formatWarning.hidden = true;
      return;
    }
    const selectedPaths = new Set(selected);
    const blockedPaths = new Set(exportItems
      .filter(item => selectedPaths.has(item.path))
      .flatMap(item => item.mrpackBlockedPaths || []));
    formatWarning.hidden = blockedPaths.size === 0;
    formatWarningText.textContent = `有 ${blockedPaths.size} 个所选文件仅有已知的 CurseForge 来源`;
    formatWarningPaths.textContent = [...blockedPaths].join('\n');
  };

  const formatCards = Array.from(modal.querySelectorAll('.export-format-card'), card => [card, card.querySelector('input')]);
  const syncFormat = () => {
    for (const [card, input] of formatCards) card.classList.toggle('active', input.checked);
    refreshSummary();
  };
  for (const [, input] of formatCards) input.onchange = syncFormat;
  if (switchToZip) switchToZip.onclick = () => {
    const zipInput = formatCards.find(([, input]) => input.value === 'curseforge')?.[1];
    if (!zipInput) return;
    zipInput.checked = true;
    syncFormat();
    zipInput.focus();
  };

  const loadToken = `${requestedInstance}:${Date.now()}`;
  modal.dataset.exportLoadToken = loadToken;
  setTimeout(async () => {
    try {
    const tauri = await waitForTauri();
    await ensureModpackExportProgressListener(tauri);
    if (closed || !isCurrent()) return;
    const preview = await tauri.core.invoke('get_modpack_export_items', {
      gameDir,
      name: requestedInstance,
      expectedInstanceIdentity,
    });
    if (closed) return;
    if (modal.dataset.exportLoadToken !== loadToken
        || modal.dataset.exportTaskKey !== exportTask.key
        || !isCurrent()) return;
    exportItems = preview.items;
    if (previewWarning) {
      previewWarning.textContent = preview.warnings.join(' ');
      previewWarning.hidden = preview.warnings.length === 0;
    }

    if (!exportItems.length) {
      listEl.innerHTML = '<div class="mod-list-empty">这个版本空得很安静，没找到可导出的东西</div>';
      summaryEl.textContent = '没有可导出的文件';
      return;
    }

    listEl.innerHTML = exportItems.map(item => `
      <label class="export-item-row">
        <input type="checkbox" value="${escapeHtml(item.path)}" ${item.defaultChecked ? 'checked' : ''}>
        <span class="export-item-main">
          <strong>${escapeHtml(item.label || item.path)}</strong>
          <em>${escapeHtml(item.path)}</em>
        </span>
        <span class="export-item-meta">${item.kind === 'folder' ? `${item.count} 项` : '文件'} · ${formatFileSize(item.size || 0)}</span>
      </label>
    `).join('');

    listEl.querySelectorAll('input[type="checkbox"]').forEach(input => {
      input.addEventListener('change', refreshSummary);
    });
    document.getElementById('modpackExportDefault').onclick = () => {
      listEl.querySelectorAll('input[type="checkbox"]').forEach((input, idx) => {
        input.checked = !!exportItems[idx]?.defaultChecked;
      });
      refreshSummary();
    };
    document.getElementById('modpackExportAll').onclick = () => {
      const boxes = [...listEl.querySelectorAll('input[type="checkbox"]')];
      const shouldCheck = boxes.some(input => !input.checked);
      boxes.forEach(input => input.checked = shouldCheck);
      refreshSummary();
    };
    startBtn.disabled = false;
    refreshSummary();

    startBtn.onclick = async () => {
      if (!isCurrent()) {
        reportInstanceDialogIssue(summaryEl, '实例已变化，请重新打开导出窗口');
        return;
      }
      const includePaths = [...listEl.querySelectorAll('input[type="checkbox"]:checked')]
        .map(input => input.value);
      if (!includePaths.length) {
        reportInstanceDialogIssue(summaryEl, '至少选一个文件夹或文件，不然导出空气了');
        return;
      }
      const format = getFormat();
      const exportName = cleanModpackArchiveName(nameInput?.value || requestedInstance);
      const exportVersion = (versionInput?.value || '1.0.0').trim() || '1.0.0';
      if (!exportName) {
        reportInstanceDialogIssue(summaryEl, '整合包名称不能为空');
        nameInput?.focus();
        return;
      }
      const activeTaskKey = activeModpackExportTaskKeys.get(requestedInstance);
      if (activeTaskKey && activeTaskKey !== exportTask.key) {
        reportInstanceDialogIssue(summaryEl, '另一个目录中的同名实例正在导出，请等待它完成');
        return;
      }
      exportTask.running = true;
      exportTask.inFlight = true;
      exportTask.format = format === 'curseforge' ? 'CurseForge' : 'Modrinth';
      exportTask.result = null;
      exportTask.error = null;
      exportTask.progress = { stage: 'prepare', current: 0, total: 100, detail: 'Preparing export...' };
      modpackExportTasks.set(exportTask.key, exportTask);
      // 后端进度只携带实例名，同名实例同时导出时必须固定唯一接收者。
      activeModpackExportTaskKeys.set(requestedInstance, exportTask.key);
      startBtn.disabled = true;
      startBtn.textContent = '导出中...';
      renderModpackExportTaskState();
      try {
        const result = await tauri.core.invoke('export_modpack', {
          gameDir,
          name: requestedInstance,
          expectedInstanceIdentity,
          format,
          exportName,
          exportVersion,
          outputDir: modal.dataset.exportOutputDir || null,
          includePaths,
        });
        exportTask.running = false;
        exportTask.result = result;
        exportTask.progress = { stage: 'done', current: 100, total: 100, detail: 'Export complete' };
        renderModpackExportTaskState();
        const bundled = result.bundledFiles ? `，${result.bundledFiles} 个文件已内置打包` : '';
        const warnings = Array.isArray(result.warnings) && result.warnings.length
          ? `；${result.warnings.join('；')}`
          : '';
        showToast(`导出完成：${result.path}${bundled}${warnings}`, 'success', 10000);
        close();
      } catch (err) {
        exportTask.running = false;
        exportTask.error = String(err);
        exportTask.progress = { stage: 'error', current: 0, total: 0, detail: String(err) };
        renderModpackExportTaskState();
        reportInstanceDialogIssue(summaryEl, '导出失败: ' + err, 'error');
        startBtn.disabled = false;
        startBtn.textContent = '开始导出';
      } finally {
        finishModpackExportTask(exportTask);
      }
    };
    } catch (err) {
    if (closed || !isCurrent()) return;
    listEl.innerHTML = `<div class="mod-list-empty">扫描失败: ${escapeHtml(err)}</div>`;
    summaryEl.textContent = '扫描失败';
    }
  }, 250);
}

function formatAnalyzeIssues(items, formatter, limit = 8) {
  if (!Array.isArray(items) || items.length === 0) return '';
  const shown = items.slice(0, limit).map(formatter);
  const remain = items.length > limit ? `\n还有 ${items.length - limit} 项未显示` : '';
  return `${shown.join('\n')}${remain}`;
}

function formatAnalyzeModFileName(file) {
  return String(file || '')
    .split(/[\\/]/)
    .pop()
    .replace(/\.jar$/i, '');
}

function formatInstanceAnalyzeResult(result) {
  const scanned = Number(result?.scannedFiles || 0);
  const parsed = Number(result?.parsedMods || 0);
  const issueCount = Number(result?.issueCount || 0);
  const duplicates = result?.duplicates || [];
  const missing = result?.missingDependencies || [];
  const mismatches = result?.loaderMismatches || [];
  const warnings = result?.warnings || [];

  const parts = [
    `扫描文件：${scanned}`,
    `识别 Mod：${parsed}`,
    `发现问题：${issueCount}`,
  ];

  if (!issueCount) {
    parts.push('', '没有发现明显的重复 Mod、缺失前置或 Loader 不匹配。');
    // 扫描或写缓存失败的诊断不计入 Mod 兼容性问题数。
    if (!warnings.length) return parts.join('\n');
  }

  if (duplicates.length) {
    parts.push('', `重复 Mod：${duplicates.length}`);
    parts.push(formatAnalyzeIssues(duplicates, item => {
      return (item.files || []).map(file => formatAnalyzeModFileName(file.file)).join('\n');
    }));
  }

  if (missing.length) {
    parts.push('', `依赖与兼容性问题：${missing.length}`);
    parts.push(formatAnalyzeIssues(missing, item => {
      const req = item.versionReq ? ` ${item.versionReq}` : '';
      return `- ${item.modName || item.modId}：${item.dependencyId}${req}`;
    }));
  }

  if (mismatches.length) {
    parts.push('', `运行环境不匹配：${mismatches.length}`);
    parts.push(formatAnalyzeIssues(mismatches, item => {
      return `- ${item.modName || item.modId}: ${item.modLoader} 不能用于 ${item.instanceLoader}`;
    }));
  }

  if (warnings.length) {
    parts.push('', `无法识别/读取：${warnings.length}`);
    parts.push(formatAnalyzeIssues(warnings, item => `- ${item.file}: ${item.message}`, 6));
  }

  return parts.filter(part => part !== '').join('\n');
}

async function resolveModOperationJavaPath(tauri, instanceName, gameDir, info) {
  const selection = resolveInstanceJavaSelection(instanceName, gameDir, info?.mc_version, info?.java_major);
  if (selection.mode !== 'auto') return selection.path || null;
  try {
    return (await findInstalledJava(tauri, selection.requiredMajor, gameDir))?.path || null;
  } catch (err) {
    // 找不到自动运行库时仍检查其他依赖，Java 版本由后端标为未知。
    console.warn('[mod-analyzer] 无法确定自动选择的 Java:', err);
    return null;
  }
}

async function analyzeCurrentInstanceMods() {
  if (!currentDetailInstance) return;
  const requestSeq = ++modAnalyzeSeq;
  const requestedInstance = currentDetailInstance;
  const requestedInfo = currentDetailInfo;
  const expectedInstanceIdentity = requestedInfo?.instanceIdentity;
  if (!expectedInstanceIdentity) {
    showToast('无法确认实例身份，请刷新实例列表后重试', 'warn');
    return;
  }
  const requestedGameDir = localStorage.getItem('gameDir') || '';
  const isDetailVisible = () => document.getElementById('pageInstanceDetail')?.classList.contains('active');
  const btn = document.getElementById('instanceAnalyzeBtn');
  const originalText = btn?.textContent || 'MOD检测';
  if (btn) {
    btn.disabled = true;
    btn.textContent = '检测中...';
  }
  try {
    const tauri = await waitForTauri();
    if (requestSeq !== modAnalyzeSeq
        || !isCurrentDetailContext(requestedGameDir, requestedInstance)
        || currentDetailInfo !== requestedInfo) return;
    const javaPath = await resolveModOperationJavaPath(tauri, requestedInstance, requestedGameDir, requestedInfo);
    if (requestSeq !== modAnalyzeSeq
        || !isCurrentDetailContext(requestedGameDir, requestedInstance)
        || currentDetailInfo !== requestedInfo) return;
    const result = await tauri.core.invoke('analyze_instance_mods', {
      gameDir: requestedGameDir,
      name: requestedInstance,
      expectedInstanceIdentity,
      javaPath: javaPath || null,
    });
    if (requestSeq !== modAnalyzeSeq
        || !isCurrentDetailContext(requestedGameDir, requestedInstance)
        || currentDetailInfo?.instanceIdentity !== expectedInstanceIdentity || !isDetailVisible()) return;
    await showAlert(formatInstanceAnalyzeResult(result), {
      title: 'MOD检测结果',
      confirmText: '我知道了',
    });
  } catch (err) {
    if (requestSeq !== modAnalyzeSeq
        || !isCurrentDetailContext(requestedGameDir, requestedInstance)
        || currentDetailInfo?.instanceIdentity !== expectedInstanceIdentity || !isDetailVisible()) return;
    await showAlert(`检测失败：${err}`, {
      title: 'MOD检测失败',
      confirmText: '我知道了',
    });
  } finally {
    if (btn && requestSeq === modAnalyzeSeq
        && isCurrentDetailContext(requestedGameDir, requestedInstance)) {
      btn.disabled = false;
      btn.textContent = originalText;
    }
  }
}

function switchModTab(tab) {
  const localTabs = ['installed', 'disabled', 'enabled'];
  const nextTab = ['installed', 'disabled', 'enabled', 'updates', 'online'].includes(tab) ? tab : 'installed';
  document.querySelectorAll('.mod-tab').forEach(t => t.classList.toggle('active', t.dataset.tab === nextTab));
  document.getElementById('modTabInstalledContent')?.classList.toggle('active', localTabs.includes(nextTab));
  document.getElementById('modTabOnlineContent')?.classList.toggle('active', nextTab === 'online');
  document.getElementById('modTabUpdatesContent')?.classList.toggle('active', nextTab === 'updates');
  document.getElementById('onlineCategoryTabs')?.classList.toggle('visible', nextTab === 'online');
  if (localTabs.includes(nextTab)) {
    currentModListFilter = nextTab === 'disabled' ? 'disabled' : (nextTab === 'enabled' ? 'enabled' : 'all');
    updateModListSearchPlaceholder();
    renderModList(currentModList);
  }
  if (nextTab === 'updates' && currentDetailInstance) {
    loadModUpdateCache({ warm: modUpdateCheckedKey !== getModUpdateCheckKey() });
  }
  if (nextTab === 'online') {
    const listEl = document.getElementById('onlineModList');
    if (listEl && !listEl.dataset.searchRequestId) searchOnlineMods();
  }
}

function afterNextPaint() {
  return new Promise(resolve => requestAnimationFrame(() => setTimeout(resolve, 0)));
}

async function loadModList(instanceName = currentDetailInstance, { force = false } = {}) {
  if (!instanceName) return;
  const gameDir = localStorage.getItem('gameDir') || '';
  const contextSeq = instanceDetailContextSeq;
  const expectedInstanceIdentity = currentDetailInfo?.instanceIdentity;
  const isCurrent = () => contextSeq === instanceDetailContextSeq
    && isCurrentDetailContext(gameDir, instanceName);
  if (!isCurrent()) return;
  const listEl = document.getElementById('modList');
  if (!expectedInstanceIdentity) {
    if (listEl) listEl.innerHTML = '<div class="mod-list-empty">无法确认实例身份，请刷新实例列表后重试</div>';
    return;
  }
  const scanKey = `${gameDir}\u0000${instanceName}`;
  const running = modListScanRequests.get(scanKey);
  if (running) {
    if (running.contextSeq === contextSeq && running.requestId === modListStreamRequestId) {
      // 本地扫描结束后仍可能在查图标；文件变更必须排队重扫，多次请求合并为一次。
      if (force && running.started) running.pendingRefresh = true;
      return running.promise;
    }
    try {
      await running.promise;
    } catch {
    }
    if (!isCurrent()) return;
    return loadModList(instanceName, { force });
  }

  const scanTask = { contextSeq, requestId: '', started: false, pendingRefresh: false, promise: null };
  modListScanRequests.set(scanKey, scanTask);
  scanTask.promise = (async () => {
    try {
      do {
        scanTask.pendingRefresh = false;
        scanTask.started = false;
        const loadSeq = ++modListLoadSeq;
        const requestId = `${instanceName}|${loadSeq}|${Date.now()}`;
        scanTask.requestId = requestId;
        modListStreamRequestId = requestId;
        modListStreamGameDir = gameDir;
        modListStreamContextSeq = contextSeq;
        // 同一实例刷新也必须作废上一轮分块，扫描等待期间不能回填旧条目。
        modListRenderSeq++;
        currentModList = [];
        modListComplete = false;
        if (listEl) listEl.innerHTML = '<div class="mod-list-empty">加载中...</div>';
        updateLocalModCounts();
        try {
          await afterNextPaint();
          if (loadSeq !== modListLoadSeq || !isCurrent()) return;
          const tauri = await waitForTauri();
          await bindModListStreamEvents();
          if (loadSeq !== modListLoadSeq || !isCurrent()) return;
          scanTask.started = true;
          const total = await tauri.core.invoke('stream_mods', { gameDir, name: instanceName, requestId, expectedInstanceIdentity });
          if (loadSeq !== modListLoadSeq || !isCurrent()) return;
          if (Number.isSafeInteger(total) && total !== currentModList.length) {
            throw new Error(`流式 Mod 列表收到 ${currentModList.length}/${total} 项`);
          }
          // 条目齐全时用命令结果补齐终态；少分块时由普通列表重读。
          if (!modListComplete) {
            modListComplete = true;
            updateLocalModCounts();
            renderModList(currentModList, { final: true });
          }
        } catch (err) {
          if (loadSeq !== modListLoadSeq || !isCurrent()) return;
          scanTask.started = true;
          await loadModListFallback(instanceName, gameDir, loadSeq, err, contextSeq, expectedInstanceIdentity);
        }
      } while (scanTask.pendingRefresh && isCurrent());
    } finally {
      if (modListScanRequests.get(scanKey) === scanTask) {
        modListScanRequests.delete(scanKey);
      }
    }
  })();
  return scanTask.promise;
}

async function loadModListFallback(instanceName, gameDir, loadSeq, reason, contextSeq, expectedInstanceIdentity) {
  const isCurrent = () => loadSeq === modListLoadSeq && contextSeq === instanceDetailContextSeq
    && isCurrentDetailContext(gameDir, instanceName);
  if (!isCurrent()) return;
  console.warn('流式加载 Mod 列表失败，回退到普通列表:', reason);
  const listEl = document.getElementById('modList');
  // 流式结果已经失效，回退读取期间不能继续绘制旧分块。
  modListStreamContextSeq = -1;
  modListRenderSeq++;
  currentModList = [];
  modListComplete = false;
  updateLocalModCounts();
  if (listEl) listEl.innerHTML = '<div class="mod-list-empty">加载中...</div>';
  try {
    const tauri = await waitForTauri();
    if (!isCurrent()) return;
    const { mods, warning } = await tauri.core.invoke('list_mods', { gameDir, name: instanceName, expectedInstanceIdentity });
    if (!isCurrent()) return;
    currentModList = mods;
    modListComplete = true;
    updateLocalModCounts();
    renderModList(mods, { final: true });
    if (warning) showToast(sanitizeUiError(warning), 'warn');
  } catch (err) {
    if (!isCurrent()) return;
    console.warn('加载 Mod 列表失败:', err);
    modListRenderSeq++;
    currentModList = [];
    modListComplete = false;
    updateLocalModCounts();
    if (listEl) listEl.innerHTML = `<div class="mod-list-empty">加载失败：${escapeHtml(sanitizeUiError(err))}</div>`;
  }
}

async function bindModListStreamEvents() {
  if (modListStreamEventBound) return;
  if (modListStreamEventBinding) return modListStreamEventBinding;
  modListStreamEventBinding = (async () => {
    const tauri = await waitForTauri();
    await tauri.event.listen('mod-list-stream', (event) => {
      const payload = event.payload || {};
      if (payload.request_id !== modListStreamRequestId) return;
      if (modListStreamContextSeq !== instanceDetailContextSeq) return;
      if (payload.name !== currentDetailInstance) return;
      if ((localStorage.getItem('gameDir') || '') !== modListStreamGameDir) return;
      if (payload.status === 'warning' && payload.message) {
        showToast(sanitizeUiError(payload.message), 'warn');
        return;
      }
      if (payload.status === 'batch') {
        const incoming = Array.isArray(payload.mods) ? payload.mods : [];
        const seen = new Set(currentModList.map(item => item.file_name));
        incoming.forEach(item => {
          if (!item?.file_name || seen.has(item.file_name)) return;
          currentModList.push(item);
          seen.add(item.file_name);
        });
        updateLocalModCounts();
        renderModList(currentModList, { final: false });
        return;
      }
      if (payload.status === 'icon') {
        applyModIconPatches(payload.icons);
        return;
      }
      if (payload.status === 'done') {
        modListComplete = true;
        updateLocalModCounts();
        renderModList(currentModList, { final: true });
      }
    });
    modListStreamEventBound = true;
  })();
  try {
    await modListStreamEventBinding;
  } finally {
    modListStreamEventBinding = null;
  }
}

function modActionId(fileName) {
  return Array.from(String(fileName || ''))
    .map(character => character.codePointAt(0).toString(16))
    .join('-');
}

function normalizeModIconUrls(iconUrl, iconUrls = []) {
  const urls = Array.isArray(iconUrls) ? iconUrls : [];
  const out = [];
  [iconUrl, ...urls].forEach(url => {
    const text = String(url || '').trim();
    if (text && !out.includes(text)) out.push(text);
  });
  return out;
}

function handleModIconError(img) {
  if (!img) return;
  let urls = [];
  try {
    urls = JSON.parse(img.dataset.iconUrls || '[]');
  } catch (_) {
    urls = [];
  }
  const nextIndex = Number(img.dataset.iconIndex || '0') + 1;
  if (nextIndex < urls.length) {
    img.dataset.iconIndex = String(nextIndex);
    img.src = urls[nextIndex];
    return;
  }
  const placeholder = document.createElement('span');
  placeholder.className = `${img.className || ''} mod-icon-placeholder`.trim();
  if (img.id) placeholder.id = img.id;
  img.replaceWith(placeholder);
}

function renderModIcon(iconUrl, className, id = '', iconUrls = []) {
  const idAttr = id ? ` id="${escapeHtml(id)}"` : '';
  const urls = normalizeModIconUrls(iconUrl, iconUrls);
  if (urls.length) {
    const encodedUrls = escapeHtml(JSON.stringify(urls));
    return `<img${idAttr} class="${className}" src="${escapeHtml(urls[0])}" data-icon-index="0" data-icon-urls="${encodedUrls}" onerror="handleModIconError(this)" alt="">`;
  }
  return `<span${idAttr} class="${className} mod-icon-placeholder"></span>`;
}

function getInstalledMod(fileName) {
  return currentModList.find(item => item.file_name === fileName);
}

function getInstalledModIcon(fileName) {
  const mod = getInstalledMod(fileName);
  return mod?.icon_url || '';
}

function getInstalledModIconUrls(fileName) {
  const mod = getInstalledMod(fileName);
  return normalizeModIconUrls(mod?.icon_url || '', mod?.icon_urls || []);
}

function applyModIconPatches(icons) {
  if (!Array.isArray(icons) || !icons.length) return;
  let changed = false;
  for (const patch of icons) {
    const fileName = patch?.file_name || '';
    const iconUrls = normalizeModIconUrls(patch?.icon_url || '', patch?.icon_urls || []);
    const iconUrl = iconUrls[0] || '';
    if (!fileName || !iconUrls.length) continue;
    const mod = currentModList.find(item => item.file_name === fileName);
    if (!mod) continue;
    mod.icon_url = iconUrl;
    mod.icon_urls = iconUrls;
    changed = true;
    const iconEl = document.getElementById(`mod-icon-${modActionId(fileName)}`);
    if (iconEl) {
      iconEl.outerHTML = renderModIcon(iconUrl, 'mod-icon', `mod-icon-${modActionId(fileName)}`, iconUrls);
    }
  }
  if (changed && currentModUpdateList.length) {
    renderModUpdateList(currentModUpdateList);
    icons.forEach(patch => patchModBulkIcon(
      patch?.file_name || '',
      patch?.icon_url || '',
      patch?.icon_urls || []
    ));
  }
}

function patchModBulkIcon(fileName, iconUrl, iconUrls = []) {
  const urls = normalizeModIconUrls(iconUrl, iconUrls);
  if (!fileName || !urls.length || !modBulkUpdateModal || modBulkUpdateModal.classList.contains('hidden')) return;
  modBulkUpdateModal.querySelectorAll('.mod-bulk-update-item').forEach(item => {
    if (item.dataset.file !== fileName) return;
    const iconEl = item.querySelector('.mod-bulk-update-icon');
    if (iconEl) {
      iconEl.outerHTML = renderModIcon(urls[0], 'mod-bulk-update-icon', '', urls);
    }
  });
}

function renderModItem(mod) {
  const fileName = mod.file_name || '';
  const safeFileName = escapeHtml(fileName);
  const safeFileIdentity = escapeHtml(mod.fileIdentity || '');
  const baseName = fileName.replace(/\.jar\.disabled$/i, '').replace(/\.jar$/i, '');
  const displayName = mod.cn_name ? `${mod.cn_name} (${baseName})` : baseName;
  const actionId = modActionId(fileName);
  return `
    <div class="mod-item ${mod.enabled ? '' : 'disabled'}" data-file="${safeFileName}">
      <button class="mod-toggle ${mod.enabled ? 'active' : ''}" data-file="${safeFileName}" data-file-identity="${safeFileIdentity}" title="${mod.enabled ? '点击禁用' : '点击启用'}"></button>
      ${renderModIcon(mod.icon_url || '', 'mod-icon', `mod-icon-${actionId}`, mod.icon_urls || [])}
      <span class="mod-name" title="${safeFileName}">${escapeHtml(displayName)}</span>
      <span class="mod-actions" id="mod-actions-${actionId}">
        <button class="mod-delete-btn" data-file="${safeFileName}" data-file-identity="${safeFileIdentity}" title="删除">🗑</button>
      </span>
      <span class="mod-size">${mod.size_kb > 1024 ? (mod.size_kb / 1024).toFixed(1) + ' MB' : mod.size_kb + ' KB'}</span>
    </div>
  `;
}

function updateLocalModCounts() {
  const total = currentModList.length;
  const disabled = currentModList.filter(item => !item.enabled).length;
  const enabled = total - disabled;
  const totalEl = document.getElementById('modCount');
  const disabledEl = document.getElementById('modDisabledCount');
  const enabledEl = document.getElementById('modEnabledCount');
  const disabledTab = document.getElementById('modTabDisabled');
  const enabledTab = document.getElementById('modTabEnabled');
  if (totalEl) totalEl.textContent = String(total);
  if (disabledEl) disabledEl.textContent = String(disabled);
  if (enabledEl) enabledEl.textContent = String(enabled);
  if (disabledTab) {
    // 扫描中的空列表和部分结果不代表没有禁用 Mod，保留原标签直到拿到完整清单。
    if (!modListComplete && disabled === 0) return;
    disabledTab.hidden = disabled === 0;
    if (enabledTab) enabledTab.hidden = disabled === 0;
    if (disabled === 0
        && (disabledTab.classList.contains('active') || enabledTab?.classList.contains('active'))) {
      switchModTab('installed');
    }
  }
}

function localModListFilterLabel() {
  if (currentModListFilter === 'disabled') return '禁用 Mod';
  if (currentModListFilter === 'enabled') return '启用 Mod';
  return '全部 Mod';
}

function updateModListSearchPlaceholder() {
  const input = document.getElementById('modSearchInput');
  if (input) input.placeholder = `搜索${localModListFilterLabel()}...`;
}

function modMatchesLocalFilter(mod) {
  if (currentModListFilter === 'disabled') return !mod.enabled;
  if (currentModListFilter === 'enabled') return !!mod.enabled;
  return true;
}

function filterLocalModList(mods) {
  const searchVal = (document.getElementById('modSearchInput')?.value || '').toLowerCase();
  return mods
    .filter(modMatchesLocalFilter)
    .filter(m => !searchVal
      || m.file_name.toLowerCase().includes(searchVal)
      || (m.cn_name && m.cn_name.toLowerCase().includes(searchVal)));
}

function modVisibleInCurrentList(mod) {
  const searchVal = (document.getElementById('modSearchInput')?.value || '').toLowerCase();
  if (!modMatchesLocalFilter(mod)) return false;
  return !searchVal
    || mod.file_name.toLowerCase().includes(searchVal)
    || (mod.cn_name && mod.cn_name.toLowerCase().includes(searchVal));
}

function localModListEmptyText(mods) {
  const searchVal = (document.getElementById('modSearchInput')?.value || '').trim();
  if (mods.length === 0) return '暂无 Mod';
  if (searchVal) return '无匹配结果';
  if (currentModListFilter === 'disabled') return '暂无已禁用 Mod';
  if (currentModListFilter === 'enabled') return '暂无未禁用 Mod';
  return '暂无 Mod';
}

function renderModList(mods, options = {}) {
  const listEl = document.getElementById('modList');
  if (!listEl) return;
  const { final = true } = options;
  const renderSeq = ++modListRenderSeq;
  const contextSeq = instanceDetailContextSeq;
  const instanceName = currentDetailInstance;
  const gameDir = localStorage.getItem('gameDir') || '';
  // 分块会跨事件循环执行，序号之外还要核对实例、目录以及页面是否仍然打开。
  const isCurrent = () => renderSeq === modListRenderSeq
    && contextSeq === instanceDetailContextSeq
    && !!instanceName && isCurrentDetailContext(gameDir, instanceName)
    && document.getElementById('pageInstanceDetail')?.classList.contains('active');
  if (!isCurrent()) return;
  updateLocalModCounts();
  if (!isCurrent()) return;

  const filtered = filterLocalModList(mods);

  if (filtered.length === 0) {
    listEl.innerHTML = `<div class="mod-list-empty">${escapeHtml(localModListEmptyText(mods))}</div>`;
    if (final && modUpdateCheckedKey !== getModUpdateCheckKey()) {
      loadModUpdateCache({ warm: true });
    }
    return;
  }

  listEl.innerHTML = '';
  const chunkSize = 80;
  let index = 0;

  const renderChunk = () => {
    if (!isCurrent()) return;
    const html = filtered.slice(index, index + chunkSize).map(renderModItem).join('');
    listEl.insertAdjacentHTML('beforeend', html);
    index += chunkSize;
    if (index < filtered.length) {
      setTimeout(renderChunk, 0);
    } else {
      applyModSourceLinks(currentModSourceLinks);
      if (final && modUpdateCheckedKey !== getModUpdateCheckKey()) {
        loadModUpdateCache({ warm: true });
      }
    }
  };
  renderChunk();
}

function getModUpdateCheckKey() {
  const gameDir = localStorage.getItem('gameDir') || '';
  return JSON.stringify([gameDir, currentDetailInstance, currentDetailInfo?.instanceIdentity,
    currentDetailInfo?.mc_version, currentDetailInfo?.loader_type]);
}

function getModUpdateArgs() {
  return {
    gameDir: localStorage.getItem('gameDir') || '',
    name: currentDetailInstance,
    expectedInstanceIdentity: currentDetailInfo?.instanceIdentity,
    mcVersion: currentDetailInfo?.mc_version || '',
    loader: currentDetailInfo?.loader_type || '',
  };
}

function resetModUpdateState(statusText = '只显示需要更新的 Mod') {
  modUpdateSeq++;
  modUpdateCheckedKey = '';
  modUpdateLoadingKey = '';
  modUpdatePendingRefreshKey = '';
  currentModUpdateList = [];
  modUpdateFailure = null;
  currentModSourceLinks = [];
  currentOldModBackups = [];
  currentModRollbackRecords = [];
  modUpdateReady = false;
  modUpdatePlanGeneration = '';
  const retryBtn = document.getElementById('modUpdateRetryBtn');
  if (retryBtn) retryBtn.hidden = true;
  const countEl = document.getElementById('modUpdateCount');
  const statusEl = document.getElementById('modUpdateStatus');
  const listEl = document.getElementById('modUpdateList');
  if (countEl) countEl.textContent = '0';
  if (statusEl) statusEl.title = statusEl.textContent = statusText;
  if (listEl) listEl.innerHTML = `<div class="mod-list-empty">${escapeHtml(statusText)}</div>`;
}

async function loadModUpdateCache(options = {}) {
  if (!currentDetailInstance || !currentDetailInfo?.instanceIdentity) return;
  const { warm = false, fromEvent = false, retry = false } = options;
  const checkKey = getModUpdateCheckKey();
  const args = getModUpdateArgs();
  const seq = retry ? ++modUpdateSeq : modUpdateSeq;
  const loadingKey = `${checkKey}|${seq}`;
  if (modUpdateLoadingKey === loadingKey) {
    // 完成事件可能先于读取或预热返回，合并记录后再读取一次最新缓存。
    if (fromEvent) modUpdatePendingRefreshKey = loadingKey;
    return;
  }
  modUpdateLoadingKey = loadingKey;
  modUpdatePendingRefreshKey = '';
  try {
    await bindModUpdateCacheEvents();
    const tauri = await waitForTauri();
    const view = await tauri.core.invoke('get_mod_update_cache', args);
    if (seq !== modUpdateSeq || checkKey !== getModUpdateCheckKey()) return;
    let nextView = view;
    const retryFailure = modUpdateFailure?.checkKey === checkKey;
    if ((retry || (warm && (view?.stale || retryFailure))) && modUpdatePendingRefreshKey !== loadingKey) {
      modUpdateFailure = null;
      const refreshing = view.refreshing || await warmModUpdateCache(args, retry || retryFailure);
      nextView = { ...view, stale: view.stale || retryFailure, refreshing };
      if (retry && !refreshing && seq === modUpdateSeq && checkKey === getModUpdateCheckKey()) {
        showToast('暂时无法重试 Mod 更新检测，请稍后再试', 'error');
      }
    }
    if (seq !== modUpdateSeq || checkKey !== getModUpdateCheckKey()) return;
    if (modUpdatePendingRefreshKey !== loadingKey) {
      // 失败事件的原因不落盘，按目录重读后仍需保留本次检测失败状态。
      const failure = modUpdateFailure?.checkKey === checkKey ? modUpdateFailure : null;
      if (failure) nextView = { ...nextView, stale: true, refreshing: false };
      applyModUpdateCacheView(nextView, { failureMessage: failure?.message || '' });
    }
  } catch (err) {
    if (seq !== modUpdateSeq || checkKey !== getModUpdateCheckKey()) return;
    const statusEl = document.getElementById('modUpdateStatus');
    const listEl = document.getElementById('modUpdateList');
    if (retry) {
      showToast(`重试 Mod 更新检测失败：${sanitizeUiError(err)}`, 'error');
    } else {
      if (statusEl) statusEl.title = statusEl.textContent = '读取更新缓存失败';
      if (listEl) listEl.innerHTML = `<div class="mod-list-empty">读取缓存失败: ${escapeHtml(err)}</div>`;
    }
  } finally {
    if (modUpdateLoadingKey === loadingKey) {
      modUpdateLoadingKey = '';
      const refreshPending = modUpdatePendingRefreshKey === loadingKey;
      modUpdatePendingRefreshKey = '';
      if (refreshPending && seq === modUpdateSeq && checkKey === getModUpdateCheckKey()) {
        // 完成事件只重读缓存，不再次预热，避免刷新事件与预热互相触发。
        await loadModUpdateCache();
      }
    }
  }
}

async function warmModUpdateCache(args = getModUpdateArgs(), forceUpdate = false) {
  if (!args.name || !args.expectedInstanceIdentity) return;
  try {
    const tauri = await waitForTauri();
    await tauri.core.invoke('warm_mod_update_cache', {
      ...args,
      forceUpdate,
    });
    return true;
  } catch (err) {
    console.warn('预热 Mod 更新缓存失败:', err);
    return false;
  }
}

function applyModUpdateCacheView(view, options = {}) {
  if (!view || view.name !== currentDetailInstance) return;
  if (view.mcVersion !== (currentDetailInfo?.mc_version || '')) return;
  if (view.loader !== (currentDetailInfo?.loader_type || '')) return;

  currentModUpdateList = Array.isArray(view.updates) ? view.updates : [];
  currentModSourceLinks = Array.isArray(view.links) ? view.links : [];
  modUpdatePlanGeneration = typeof view.planGeneration === 'string' ? view.planGeneration : '';
  modUpdateReady = !view.refreshing && !view.stale && Boolean(modUpdatePlanGeneration);
  const retryBtn = document.getElementById('modUpdateRetryBtn');
  if (retryBtn) {
    retryBtn.hidden = !view.refreshing && !view.stale && !view.refreshWarning;
    retryBtn.dataset.action = view.refreshing ? 'recheck' : 'retry';
    retryBtn.textContent = view.refreshing ? '刷新结果' : '重试检测';
  }
  modUpdateCheckedKey = view.stale && !view.refreshing ? '' : getModUpdateCheckKey();
  applyModSourceLinks(currentModSourceLinks);
  const statusEl = document.getElementById('modUpdateStatus');
  const idleText = options.failureMessage
    ? `检测失败：${options.failureMessage}，点击“可更新”重试`
    : '缓存已过期，点击“可更新”重新检测';
  const emptyText = view.refreshing
    ? '正在后台检测更新...'
    : (view.stale ? idleText : '暂无需要更新的 Mod');
  renderModUpdateList(currentModUpdateList, emptyText);

  if (statusEl) {
    const checked = view.checkedAt ? `，上次 ${formatModUpdateTime(view.checkedAt)}` : '';
    if (view.refreshing) {
      statusEl.textContent = currentModUpdateList.length
        ? `先显示缓存结果${checked}，后台刷新中...`
        : '正在后台检测 Mod 更新...';
    } else if (view.stale) {
      statusEl.textContent = currentModUpdateList.length
        ? `${idleText}；缓存结果 ${currentModUpdateList.length} 个${checked}`
        : idleText;
    } else if (currentModUpdateList.length) {
      statusEl.textContent = `发现 ${currentModUpdateList.length} 个需要更新的 Mod${checked}`;
    } else {
      statusEl.textContent = `暂无需要更新的 Mod${checked}`;
    }
    if (!view.refreshing && !view.stale && view.refreshWarning) {
      statusEl.textContent += '。' + sanitizeUiError(view.refreshWarning);
    }
    statusEl.title = statusEl.textContent;
  }
  if (modBulkUpdateModal && !modBulkUpdateModal.classList.contains('hidden')
      && modBulkUpdateModal.dataset.running !== 'true'
      && isModBulkInstanceCurrent(modBulkUpdateModal, currentDetailInstance)) {
    renderModBulkUpdateChoices(modBulkUpdateModal, { preserveSelection: true });
  }
}

function formatModUpdateTime(seconds) {
  const date = new Date(Number(seconds) * 1000);
  if (Number.isNaN(date.getTime())) return '';
  return date.toLocaleString('zh-CN', {
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  });
}

async function bindModUpdateCacheEvents() {
  if (modUpdateCacheEventBound) return;
  if (modUpdateCacheEventBinding) return modUpdateCacheEventBinding;
  modUpdateCacheEventBinding = (async () => {
    try {
      const tauri = await waitForTauri();
      await tauri.event.listen('mod-update-cache', (event) => {
        const payload = event.payload || {};
        if (!payload.instanceIdentity || payload.instanceIdentity !== currentDetailInfo?.instanceIdentity
            || payload.name !== currentDetailInstance) return;
        if (payload.mcVersion !== (currentDetailInfo?.mc_version || '')) return;
        if (payload.loader !== (currentDetailInfo?.loader_type || '')) return;
        const gameDir = localStorage.getItem('gameDir') || '';
        const gameDirIdentity = instanceGameDirIdentities.get(normalizeInstanceGameDir(gameDir))?.key;
        const hasDirectory = Boolean(payload.gameDir || payload.gameDirIdentity);
        if (hasDirectory && !matchesRuntimeGameDirectory(gameDir, gameDirIdentity, payload.gameDir, payload.gameDirIdentity)) return;
        if (payload.status === 'working') {
          if (hasDirectory) {
            const status = document.getElementById('modUpdateStatus');
            if (status) status.textContent = payload.message || '正在后台检测更新...';
          }
          return;
        }
        // 无目录的兼容事件仅作重读信号，失败原因必须确认目录匹配才可展示。
        if (hasDirectory) {
          modUpdateFailure = payload.status === 'failed'
            ? { checkKey: getModUpdateCheckKey(), message: payload.message || '后台检测失败' }
            : null;
          if (gameDirIdentity && payload.gameDirIdentity === gameDirIdentity
              && payload.view?.name === payload.name && payload.view.mcVersion === payload.mcVersion
              && payload.view.loader === payload.loader) {
            // 终态视图已由同一任务校验，不再读取整包缓存。丢弃之前仍在等待的读请求。
            modUpdateSeq++;
            modUpdateLoadingKey = '';
            modUpdatePendingRefreshKey = '';
            const view = modUpdateFailure ? { ...payload.view, stale: true, refreshing: false } : payload.view;
            applyModUpdateCacheView(view, { failureMessage: modUpdateFailure?.message || '' });
            return;
          }
        }
        loadModUpdateCache({ fromEvent: true }).catch(err => console.warn('刷新 Mod 更新缓存失败:', err));
      });
      modUpdateCacheEventBound = true;
    } catch (err) {
      console.warn('监听 Mod 更新缓存事件失败:', err);
    }
  })();
  try {
    await modUpdateCacheEventBinding;
  } finally {
    modUpdateCacheEventBinding = null;
  }
}

function renderModUpdateList(updates, emptyText = '暂无需要更新的 Mod') {
  const listEl = document.getElementById('modUpdateList');
  const countEl = document.getElementById('modUpdateCount');
  const bulkBtn = document.getElementById('modBulkUpdateBtn');
  if (countEl) countEl.textContent = String(updates.length);
  if (bulkBtn) bulkBtn.disabled = !currentDetailInstance;
  if (!listEl) return;
  if (!updates.length) {
    listEl.innerHTML = `<div class="mod-list-empty">${escapeHtml(emptyText)}</div>`;
    return;
  }

  listEl.innerHTML = updates.map(update => {
    const iconHtml = renderModIcon(
      getInstalledModIcon(update.fileName || ''),
      'mod-update-icon',
      '',
      getInstalledModIconUrls(update.fileName || '')
    );
    const linksHtml = [
      update.mrUrl ? `<a href="#" class="mod-link mr" data-url="${escapeHtml(update.mrUrl)}" title="Modrinth">MR</a>` : '',
      update.cfUrl ? `<a href="#" class="mod-link cf" data-url="${escapeHtml(update.cfUrl)}" title="CurseForge">CF</a>` : '',
    ].filter(Boolean).join('');
    return `
      <div class="mod-update-item">
        ${iconHtml}
        <div class="mod-update-main">
          <div class="mod-update-file" title="${escapeHtml(update.fileName || '')}">
            当前版本：${escapeHtml(update.fileName || '')}
          </div>
          <div class="mod-update-file" title="${escapeHtml(update.latestFileName || '')}">
            最新版：${escapeHtml(update.latestFileName || '')}
          </div>
        </div>
        <div class="mod-update-meta">
          ${linksHtml ? `<div class="mod-update-links">${linksHtml}</div>` : ''}
        </div>
      </div>
    `;
  }).join('');
}

function ensureModBulkUpdateModal() {
  if (modBulkUpdateModal) return modBulkUpdateModal;
  const modal = document.createElement('dialog');
  modal.id = 'modBulkUpdateModal';
  modal.setAttribute('aria-labelledby', 'modBulkUpdateTitle');
  modal.className = 'hidden mod-bulk-update-modal oaoi-modal-host oaoi-modal-compact';
  modal.innerHTML = `
    <div class="modal oaoi-modal-card" data-no-drag>
      <div class="modal-header">
        <h3 id="modBulkUpdateTitle">一键更新 Mod</h3>
        <button class="modal-close" id="modBulkUpdateClose" type="button" aria-label="关闭 Mod 更新">&times;</button>
      </div>
      <div class="modal-body mod-bulk-update-body">
        <div class="mod-bulk-tabs" role="tablist" aria-label="Mod 更新操作">
          <button class="mod-bulk-tab active" type="button" data-mod-bulk-tab="updates">
            待更新 <span id="modBulkUpdateTabCount">0</span>
          </button>
          <button class="mod-bulk-tab" type="button" data-mod-bulk-tab="rollback">
            可回档 <span id="modBulkRollbackTabCount">0</span>
          </button>
          <button class="mod-bulk-tab" type="button" data-mod-bulk-tab="old">
            旧版 <span id="modBulkOldTabCount">0</span>
          </button>
        </div>
        <div class="mod-bulk-panel active" data-mod-bulk-panel="updates">
          <div class="mod-bulk-update-head">
            <label class="mod-bulk-check-all">
              <input type="checkbox" id="modBulkUpdateSelectAll" checked>
              <span>全选</span>
            </label>
            <span id="modBulkUpdateSummary">已选择 0 个</span>
          </div>
          <div class="mod-bulk-update-list" id="modBulkUpdateList"></div>
        </div>
        <div class="mod-bulk-panel" data-mod-bulk-panel="rollback">
          <div class="mod-bulk-maintenance-list mod-bulk-rollback-list" id="modBulkRollbackList">
            <div class="mod-list-empty">正在读取回档记录...</div>
          </div>
        </div>
        <div class="mod-bulk-panel" data-mod-bulk-panel="old">
          <div class="mod-bulk-maintenance-list mod-bulk-old-list" id="modBulkOldList">
            <div class="mod-list-empty">正在读取旧版列表...</div>
          </div>
        </div>
        <div class="mod-bulk-update-status" id="modBulkUpdateStatus" role="status"></div>
      </div>
      <div class="modal-footer">
        <button class="btn btn-secondary" id="modBulkUpdateCancel">取消</button>
        <button class="btn btn-secondary hidden" id="modBulkRollback" type="button">一键回档</button>
        <button class="btn btn-secondary hidden" id="modBulkDeleteOld" type="button">删除旧版</button>
        <button class="btn btn-primary" id="modBulkUpdateStart">开始更新</button>
      </div>
    </div>
  `;
  document.body.appendChild(modal);
  modBulkUpdateModal = modal;

  const close = () => {
    if (modal.dataset.committing === 'true') return;
    // 等待和下载时可以退出模态层，已提交的后台请求仍保留原实例及会话。
    if (modal.open) modal.close();
    modal.classList.add('hidden');
  };
  bindAppModalCancel(modal, close);
  modal.querySelector('#modBulkUpdateClose')?.addEventListener('click', close);
  modal.querySelector('#modBulkUpdateCancel')?.addEventListener('click', close);
  modal.addEventListener('click', (e) => {
    if (e.target === modal) close();
  });
  modal.querySelector('#modBulkUpdateSelectAll')?.addEventListener('change', (e) => {
    modal.querySelectorAll('.mod-bulk-update-check').forEach(input => {
      input.checked = e.target.checked;
    });
    updateModBulkSelectionSummary(modal);
  });
  modal.querySelector('#modBulkUpdateList')?.addEventListener('change', (e) => {
    if (!e.target?.classList?.contains('mod-bulk-update-check')) return;
    syncModBulkSelectAll(modal);
    updateModBulkSelectionSummary(modal);
  });
  modal.querySelector('.mod-bulk-tabs')?.addEventListener('click', (e) => {
    const tab = e.target?.closest?.('[data-mod-bulk-tab]');
    if (!tab || !modal.contains(tab)) return;
    switchModBulkTab(modal, tab.dataset.modBulkTab || 'updates');
  });
  modal.querySelector('#modBulkUpdateStart')?.addEventListener('click', () => runSelectedModUpdates(modal));
  modal.querySelector('#modBulkDeleteOld')?.addEventListener('click', () => deleteOldModBackups(modal));
  modal.querySelector('#modBulkRollback')?.addEventListener('click', () => rollbackModUpdates(modal));
  return modal;
}

function showModBulkUpdateModal() {
  if (!currentDetailInstance) return;
  const instanceIdentity = currentDetailInfo?.instanceIdentity;
  if (!instanceIdentity) {
    showToast('无法确认实例身份，请刷新实例列表后重试', 'warn');
    return;
  }
  const modal = ensureModBulkUpdateModal();
  if (modal.dataset.running === 'true') {
    if (isModBulkInstanceCurrent(modal, currentDetailInstance, true)) {
      modal.classList.remove('hidden');
      openAppModal(modal);
    } else {
      showToast('已有 Mod 维护任务正在处理其他实例，请稍后重试', 'warn');
    }
    return;
  }
  modal.dataset.running = 'false';
  modal.dataset.instanceName = currentDetailInstance || '';
  modal.dataset.instanceIdentity = instanceIdentity;
  modal.dataset.gameDir = localStorage.getItem('gameDir') || '';
  modal.dataset.detailContext = String(instanceDetailContextSeq);
  modal.dataset.session = String(Number(modal.dataset.session || '0') + 1);
  modal.classList.remove('hidden');
  openAppModal(modal);
  refreshModRollbackRecords(modal);
  refreshOldModBackups(modal);
  switchModBulkTab(modal, 'updates');
  renderModBulkUpdateChoices(modal);
}

function renderModBulkUpdateChoices(modal, options = {}) {
  const listEl = modal.querySelector('#modBulkUpdateList');
  const statusEl = modal.querySelector('#modBulkUpdateStatus');
  const startBtn = modal.querySelector('#modBulkUpdateStart');
  const selectAll = modal.querySelector('#modBulkUpdateSelectAll');
  const previousSelections = new Map(options.preserveSelection
    ? Array.from(modal.querySelectorAll('.mod-bulk-update-check'), input => [input.value, input.checked])
    : []);
  // 保存本次实际展示的制品；后台换代时提交仍须对应用户看到的列表。
  renderedModUpdatePlans.set(modal, {
    generation: modUpdatePlanGeneration,
    artifacts: new Map(currentModUpdateList.map(({ fileName, source, projectId, latestVersionId, latestFileName }) => [
      fileName,
      { fileName, source, projectId, latestVersionId, latestFileName },
    ])),
  });
  const waitingText = modUpdateReady ? '' : (document.getElementById('modUpdateStatus')?.textContent || '请等待更新检测完成');
  if (statusEl) statusEl.textContent = waitingText;
  if (startBtn) {
    startBtn.disabled = !modUpdateReady || currentModUpdateList.length === 0;
    startBtn.textContent = '开始更新';
  }
  if (selectAll) selectAll.checked = true;
  if (!listEl) return;
  if (!currentModUpdateList.length) {
    listEl.innerHTML = `<div class="mod-list-empty">${escapeHtml(waitingText || '暂无需要更新的 Mod')}</div>`;
    syncModBulkSelectAll(modal);
    updateModBulkSelectionSummary(modal);
    return;
  }
  listEl.innerHTML = currentModUpdateList.map(update => `
    <label class="mod-bulk-update-item" data-file="${escapeHtml(update.fileName || '')}">
      <input class="mod-bulk-update-check" type="checkbox" value="${escapeHtml(update.fileName || '')}"${previousSelections.get(update.fileName || '') === false ? '' : ' checked'}>
      ${renderModIcon(
        getInstalledModIcon(update.fileName || ''),
        'mod-bulk-update-icon',
        '',
        getInstalledModIconUrls(update.fileName || '')
      )}
      <span class="mod-bulk-update-lines">
        <span title="${escapeHtml(update.fileName || '')}">当前版本：${escapeHtml(update.fileName || '')}</span>
        <span title="${escapeHtml(update.latestFileName || '')}">最新版：${escapeHtml(update.latestFileName || '')}</span>
      </span>
    </label>
  `).join('');
  syncModBulkSelectAll(modal);
  updateModBulkSelectionSummary(modal);
  syncModBulkTabState(modal);
}

function selectedModUpdateFileNames(modal) {
  return Array.from(modal.querySelectorAll('.mod-bulk-update-check:checked'))
    .map(input => input.value)
    .filter(Boolean);
}

function updateModBulkSelectionSummary(modal) {
  const summary = modal.querySelector('#modBulkUpdateSummary');
  const total = modal.querySelectorAll('.mod-bulk-update-check').length;
  const selected = selectedModUpdateFileNames(modal).length;
  if (summary) summary.textContent = `已选择 ${selected} / ${total} 个`;
  syncModBulkTabState(modal);
}

function switchModBulkTab(modal, tabName) {
  const allowed = ['updates', 'rollback', 'old'];
  const nextTab = allowed.includes(tabName) ? tabName : 'updates';
  currentModBulkTab = nextTab;
  if (modal) modal.dataset.activeTab = nextTab;
  modal?.querySelectorAll('[data-mod-bulk-tab]').forEach(tab => {
    tab.classList.toggle('active', tab.dataset.modBulkTab === nextTab);
  });
  modal?.querySelectorAll('[data-mod-bulk-panel]').forEach(panel => {
    panel.classList.toggle('active', panel.dataset.modBulkPanel === nextTab);
  });
  syncModBulkTabState(modal);
}

function syncModBulkTabState(modal) {
  if (!modal) return;
  const tabName = modal.dataset.activeTab || currentModBulkTab || 'updates';
  const running = modal.dataset.running === 'true';
  const isCurrent = isModBulkInstanceCurrent(modal, modal.dataset.instanceName);
  const updateCount = isCurrent ? currentModUpdateList.length : 0;
  const rollbackCount = isCurrent ? currentModRollbackRecords.length : 0;
  const oldCount = isCurrent ? currentOldModBackups.length : 0;
  const updateTabCount = modal.querySelector('#modBulkUpdateTabCount');
  const rollbackTabCount = modal.querySelector('#modBulkRollbackTabCount');
  const oldTabCount = modal.querySelector('#modBulkOldTabCount');
  if (updateTabCount) updateTabCount.textContent = String(updateCount);
  if (rollbackTabCount) rollbackTabCount.textContent = String(rollbackCount);
  if (oldTabCount) oldTabCount.textContent = String(oldCount);

  const startBtn = modal.querySelector('#modBulkUpdateStart');
  const rollbackBtn = modal.querySelector('#modBulkRollback');
  const deleteBtn = modal.querySelector('#modBulkDeleteOld');
  const selected = selectedModUpdateFileNames(modal).length;
  if (startBtn) {
    startBtn.classList.toggle('hidden', tabName !== 'updates');
    startBtn.disabled = running || !isCurrent || !modUpdateReady || selected === 0;
  }
  if (rollbackBtn) {
    rollbackBtn.classList.toggle('hidden', tabName !== 'rollback');
    rollbackBtn.disabled = running || rollbackCount === 0;
  }
  if (deleteBtn) {
    deleteBtn.classList.toggle('hidden', tabName !== 'old');
    deleteBtn.disabled = running || oldCount === 0;
  }
}

function setModBulkOperationRunning(modal, running, committing = false) {
  if (!modal) return;
  modal.dataset.running = running ? 'true' : 'false';
  modal.dataset.committing = running && committing ? 'true' : 'false';
  const bulkBtn = document.getElementById('modBulkUpdateBtn');
  if (bulkBtn) bulkBtn.disabled = !currentDetailInstance;
  const cancelBtn = modal.querySelector('#modBulkUpdateCancel');
  if (cancelBtn) {
    cancelBtn.disabled = committing;
    cancelBtn.textContent = running ? '返回' : '取消';
    cancelBtn.title = running && !committing ? '返回页面，已开始的操作会继续运行' : '';
  }
  const closeBtn = modal.querySelector('#modBulkUpdateClose');
  if (closeBtn) closeBtn.disabled = committing;
  modal.querySelectorAll('.mod-bulk-update-check, #modBulkUpdateSelectAll')
    .forEach(input => { input.disabled = running; });
  syncModBulkTabState(modal);
}

function isModBulkInstanceCurrent(modal, instanceName, allowHidden = false) {
  return !!instanceName
    && modal?.dataset.instanceName === instanceName
    && modal.dataset.detailContext === String(instanceDetailContextSeq)
    && modal.dataset.instanceIdentity === currentDetailInfo?.instanceIdentity
    && isCurrentDetailContext(modal.dataset.gameDir, instanceName)
    && (allowHidden || !modal.classList.contains('hidden'));
}

function captureModBulkContext(modal) {
  const { instanceName, gameDir, session, instanceIdentity } = modal.dataset;
  const isBound = () => modal.dataset.session === session
    && modal.dataset.gameDir === gameDir
    && isModBulkInstanceCurrent(modal, instanceName, true);
  return {
    instanceName,
    gameDir,
    expectedInstanceIdentity: instanceIdentity,
    isBound,
    isCurrent: () => isBound() && !modal.classList.contains('hidden'),
  };
}

function syncModBulkSelectAll(modal) {
  const selectAll = modal.querySelector('#modBulkUpdateSelectAll');
  if (!selectAll) return;
  const checks = Array.from(modal.querySelectorAll('.mod-bulk-update-check'));
  selectAll.checked = checks.length > 0 && checks.every(input => input.checked);
}

async function refreshModRollbackRecords(modal) {
  const { instanceName, gameDir, expectedInstanceIdentity, isCurrent } = captureModBulkContext(modal);
  if (!isCurrent()) return;
  const requestSeq = ++modRollbackListSeq;
  const listEl = modal.querySelector('#modBulkRollbackList');
  currentModRollbackRecords = [];
  syncModBulkTabState(modal);
  if (listEl) listEl.innerHTML = '<div class="mod-list-empty">正在读取回档记录...</div>';
  const isCurrentRequest = () => requestSeq === modRollbackListSeq && isCurrent();
  try {
    const tauri = await waitForTauri();
    if (!isCurrentRequest()) return;
    const records = await tauri.core.invoke('list_mod_update_rollbacks', { gameDir, name: instanceName, expectedInstanceIdentity });
    if (!isCurrentRequest()) return;
    renderModRollbackRecords(modal, records);
  } catch (err) {
    if (!isCurrentRequest()) return;
    if (listEl) listEl.innerHTML = `<div class="mod-list-empty">读取回档记录失败: ${escapeHtml(err)}</div>`;
  }
}

function renderModRollbackRecords(modal, records) {
  currentModRollbackRecords = Array.isArray(records) ? records : [];
  const listEl = modal.querySelector('#modBulkRollbackList');
  syncModBulkTabState(modal);
  if (!listEl) return;
  if (!currentModRollbackRecords.length) {
    listEl.innerHTML = '<div class="mod-list-empty">暂无可回档 Mod</div>';
    return;
  }
  listEl.innerHTML = currentModRollbackRecords.map(record => `
    <div class="mod-bulk-rollback-item" title="${escapeHtml(record.newFileName || '')}">
      <span>${escapeHtml(record.displayName || record.newFileName || '')}</span>
      <small>${escapeHtml(record.newFileName || '')} → ${escapeHtml(record.oldFileName || '')}</small>
    </div>
  `).join('');
}

async function rollbackModUpdates(modal) {
  if (!currentModRollbackRecords.length || modal.dataset.running === 'true') return;
  const { instanceName, gameDir, expectedInstanceIdentity, isBound, isCurrent } = captureModBulkContext(modal);
  if (!isCurrent()) return;
  const requestedInfo = currentDetailInfo;
  const statusEl = modal.querySelector('#modBulkUpdateStatus');
  const listSeq = modRollbackListSeq;
  const recordIds = currentModRollbackRecords.map(item => item.id).filter(Boolean);
  if (!recordIds.length) return;
  let refreshUpdates = false;
  setModBulkOperationRunning(modal, true);
  if (statusEl) statusEl.textContent = `正在回档 ${recordIds.length} 个 Mod...`;
  try {
    const tauri = await waitForTauri();
    if (!isCurrent() || listSeq !== modRollbackListSeq) return;
    const javaPath = await resolveModOperationJavaPath(tauri, instanceName, gameDir, requestedInfo);
    if (!isCurrent() || listSeq !== modRollbackListSeq) return;
    setModBulkOperationRunning(modal, true, true);
    const result = await tauri.core.invoke('rollback_mod_updates', {
      gameDir,
      name: instanceName,
      expectedInstanceIdentity,
      recordIds,
      javaPath,
    }).finally(() => setModBulkOperationRunning(modal, true));
    if (!isBound()) return;
    const succeeded = Array.isArray(result?.succeeded) ? result.succeeded : [];
    const failed = Array.isArray(result?.failed) ? result.failed : [];
    refreshUpdates = succeeded.length > 0;
    if (refreshUpdates) {
      // 回档不会发送缓存事件，成功恢复文件后主动失效旧请求并重新检测。
      resetModUpdateState('正在读取更新缓存...');
      await loadModUpdateCache({ warm: true });
      if (!isBound()) return;
      await loadModList(instanceName, { force: true });
    } else if (isCurrent()) {
      await loadModList(instanceName, { force: false });
    }
    if (!isCurrent()) return;
    await refreshOldModBackups(modal);
    if (!isCurrent()) return;
    await refreshModRollbackRecords(modal);
    if (!isCurrent()) return;
    if (statusEl) {
      statusEl.textContent = failed.length
        ? `已回档 ${succeeded.length} 个，失败 ${failed.length} 个`
        : `已回档 ${succeeded.length} 个 Mod`;
    }
    if (failed.length) {
      const details = failed
        .map(item => `${item?.displayName || item?.id || '未知 Mod'}: ${item?.error || '未知错误'}`)
        .join('\n');
      await showAlert?.(details, { title: succeeded.length ? '部分回档失败' : '回档失败' });
    }
    if (isCurrent() && result?.cacheWarning) {
      await showAlert?.(result.cacheWarning, { title: 'Mod 来源缓存待同步' });
    }
  } catch (err) {
    if (!isCurrent()) return;
    if (statusEl) statusEl.textContent = `回档失败：${err}`;
    await showAlert?.(String(err), { title: '回档失败' });
  } finally {
    setModBulkOperationRunning(modal, false);
    if (refreshUpdates && isCurrent()) {
      const statusText = statusEl?.textContent;
      renderModBulkUpdateChoices(modal, { preserveSelection: true });
      if (statusEl) statusEl.textContent = statusText;
    }
  }
}

async function refreshOldModBackups(modal) {
  const { instanceName, gameDir, expectedInstanceIdentity, isCurrent } = captureModBulkContext(modal);
  if (!isCurrent()) return;
  const requestSeq = ++oldModBackupListSeq;
  const listEl = modal.querySelector('#modBulkOldList');
  currentOldModBackups = [];
  syncModBulkTabState(modal);
  if (listEl) listEl.innerHTML = '<div class="mod-list-empty">正在读取旧版列表...</div>';
  const isCurrentRequest = () => requestSeq === oldModBackupListSeq && isCurrent();
  try {
    const tauri = await waitForTauri();
    if (!isCurrentRequest()) return;
    const backups = await tauri.core.invoke('list_old_mod_backups', { gameDir, name: instanceName, expectedInstanceIdentity });
    if (!isCurrentRequest()) return;
    renderOldModBackups(modal, backups);
  } catch (err) {
    if (!isCurrentRequest()) return;
    if (listEl) listEl.innerHTML = `<div class="mod-list-empty">读取旧版列表失败: ${escapeHtml(err)}</div>`;
  }
}

function renderOldModBackups(modal, backups) {
  currentOldModBackups = Array.isArray(backups) ? backups : [];
  const listEl = modal.querySelector('#modBulkOldList');
  syncModBulkTabState(modal);
  if (!listEl) return;
  if (!currentOldModBackups.length) {
    listEl.innerHTML = '<div class="mod-list-empty">暂无旧版 Mod</div>';
    return;
  }
  listEl.innerHTML = currentOldModBackups.map(item => {
    const modified = item.modifiedMs ? formatModBackupTime(item.modifiedMs) : '';
    const size = formatFileSize(item.size || 0);
    return `
      <div class="mod-bulk-old-item" title="${escapeHtml(item.fileName || '')}">
        <span>${escapeHtml(item.fileName || '')}</span>
        <small>${escapeHtml([size, modified].filter(Boolean).join(' · '))}</small>
      </div>
    `;
  }).join('');
}

function formatModBackupTime(ms) {
  const date = new Date(Number(ms));
  if (Number.isNaN(date.getTime())) return '';
  return date.toLocaleString('zh-CN', {
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  });
}

async function deleteOldModBackups(modal) {
  if (!currentOldModBackups.length || modal.dataset.running === 'true') return;
  const { instanceName, gameDir, expectedInstanceIdentity, isCurrent } = captureModBulkContext(modal);
  if (!isCurrent()) return;
  const statusEl = modal.querySelector('#modBulkUpdateStatus');
  const listSeq = oldModBackupListSeq;
  const expectedFiles = currentOldModBackups.map(({ fileName, fileIdentity }) => ({ fileName, fileIdentity }));
  if (expectedFiles.some(file => !file.fileName || !file.fileIdentity)) {
    reportInstanceDialogIssue(statusEl, '无法确认旧版备份身份，请重新打开旧版列表');
    return;
  }
  setModBulkOperationRunning(modal, true);
  try {
    const confirmed = await showConfirm(
      `永久删除实例 ${instanceName} 中列出的 ${expectedFiles.length} 个旧版 Mod 备份？删除后将无法使用这些备份回档。`,
      { title: '删除旧版 Mod 备份', confirmText: '永久删除', kind: 'danger' }
    );
    // 确认期间换了实例或刷新了备份列表，须按新列表重新确认。
    if (!confirmed || !isCurrent() || listSeq !== oldModBackupListSeq) return;
    if (statusEl) statusEl.textContent = `正在删除 ${expectedFiles.length} 个旧版 Mod...`;
    const tauri = await waitForTauri();
    if (!isCurrent() || listSeq !== oldModBackupListSeq) return;
    setModBulkOperationRunning(modal, true, true);
    const backups = await tauri.core.invoke('delete_old_mod_backups', {
      gameDir,
      name: instanceName,
      expectedInstanceIdentity,
      expectedFiles,
    }).finally(() => setModBulkOperationRunning(modal, true));
    if (!isCurrent()) return;
    ++oldModBackupListSeq;
    renderOldModBackups(modal, backups);
    await refreshModRollbackRecords(modal);
    if (!isCurrent()) return;
    await loadModList(instanceName);
    if (!isCurrent()) return;
    if (statusEl) statusEl.textContent = '旧版 Mod 已删除';
  } catch (err) {
    if (!isCurrent()) return;
    // 分批删除可能已经移除部分备份；重读两个列表后重试只操作仍存在的文件。
    await Promise.all([refreshOldModBackups(modal), refreshModRollbackRecords(modal)]);
    if (!isCurrent()) return;
    if (statusEl) statusEl.textContent = `删除旧版失败：${err}`;
    await showAlert?.(String(err), { title: '删除旧版失败' });
  } finally {
    setModBulkOperationRunning(modal, false);
  }
}

async function runSelectedModUpdates(modal) {
  if (!modUpdateReady || modal.dataset.running === 'true') return;
  const { instanceName, gameDir, isBound, isCurrent } = captureModBulkContext(modal);
  if (!isCurrent()) return;
  const requestedArgs = getModUpdateArgs();
  const requestedInfo = currentDetailInfo;
  if (requestedArgs.name !== instanceName || requestedArgs.gameDir !== gameDir) return;
  const selectedFileNames = selectedModUpdateFileNames(modal);
  if (!selectedFileNames.length) return;
  const plan = renderedModUpdatePlans.get(modal);
  const expectedPlanGeneration = plan?.generation;
  const selectedArtifacts = selectedFileNames.map(fileName => plan?.artifacts.get(fileName));
  if (!expectedPlanGeneration || expectedPlanGeneration !== modUpdatePlanGeneration
      || selectedArtifacts.some(artifact => !artifact)) {
    reportInstanceDialogIssue(modal.querySelector('#modBulkUpdateStatus'), 'Mod 更新计划已变化，请重新选择');
    await loadModUpdateCache();
    return;
  }
  const requestSeq = modUpdateSeq;
  const startBtn = modal.querySelector('#modBulkUpdateStart');
  const statusEl = modal.querySelector('#modBulkUpdateStatus');
  let resultStatus = '';
  let resultType = 'success';
  let unlisten = null;
  let invocationSettled = false;
  setModBulkOperationRunning(modal, true);
  if (startBtn) {
    startBtn.disabled = true;
    startBtn.textContent = '更新中...';
  }
  if (statusEl) statusEl.textContent = `正在准备更新 ${selectedFileNames.length} 个 Mod...`;

  try {
    const tauri = await waitForTauri();
    if (!isCurrent()) return;
    const javaPath = await resolveModOperationJavaPath(tauri, instanceName, gameDir, requestedInfo);
    if (!isCurrent()) return;
    const progressId = createUiTaskId('mod-bulk-update');
    unlisten = await tauri.event.listen('mod-update-execution', ({ payload }) => {
      if (payload?.progressId !== progressId || invocationSettled) return;
      if (payload.stage === 'committing') {
        setModBulkOperationRunning(modal, true, true);
        if (statusEl) statusEl.textContent = '正在提交更新...';
      } else if (payload.stage === 'ready' && modal.dataset.committing !== 'true' && statusEl) {
        statusEl.textContent = `正在下载和校验 ${selectedFileNames.length} 个 Mod...`;
      }
    });
    if (!isCurrent()) return;
    const result = await tauri.core.invoke('update_mods_from_cache', {
      ...requestedArgs,
      progressId,
      selectedFileNames,
      expectedPlanGeneration,
      selectedArtifacts,
      javaPath,
    }).finally(() => {
      invocationSettled = true;
      setModBulkOperationRunning(modal, true);
    });
    const failed = Array.isArray(result?.failed) ? result.failed : [];
    const warnings = Array.isArray(result?.warnings) ? result.warnings : [];
    const updated = result?.updated ?? (failed.length ? 0 : selectedFileNames.length);
    resultType = failed.length || warnings.length ? 'warn' : 'success';
    resultStatus = failed.length
      ? `已更新 ${updated} 个，失败 ${failed.length} 个`
      : warnings.length
        ? `已更新 ${updated} 个 Mod，有 ${warnings.length} 条提示`
        : `已更新 ${updated} 个 Mod`;
    if (!isBound()) return;
    if (result?.view && requestSeq === modUpdateSeq && expectedPlanGeneration === modUpdatePlanGeneration) {
      applyModUpdateCacheView(result.view, { fromEvent: true });
    } else if (result?.view) {
      await loadModUpdateCache();
      if (!isBound()) return;
    }
    await loadModList(instanceName, { force: (result?.updated || 0) > 0 });
    if (!isCurrent()) return;
    if (statusEl) statusEl.textContent = resultStatus;
    if (Array.isArray(result?.oldBackups)) {
      ++oldModBackupListSeq;
      renderOldModBackups(modal, result.oldBackups);
    } else {
      await refreshOldModBackups(modal);
    }
    if (!isCurrent()) return;
    if (Array.isArray(result?.rollbackRecords)) {
      ++modRollbackListSeq;
      renderModRollbackRecords(modal, result.rollbackRecords);
    } else {
      await refreshModRollbackRecords(modal);
    }
    if (!isCurrent()) return;
    if (failed.length) {
      await showAlert?.(failed.join('\n'), { title: '部分更新失败' });
    }
    if (warnings.length && isCurrent()) {
      await showAlert?.(warnings.join('\n'), { title: '更新完成，但有提示' });
    }
  } catch (err) {
    resultStatus = `更新失败：${err}`;
    resultType = 'error';
    if (!isCurrent()) return;
    if (statusEl) statusEl.textContent = resultStatus;
    if (String(err).includes('请刷新后重新选择')) {
      modUpdateSeq++;
      await loadModUpdateCache();
      if (!isCurrent()) return;
    }
    await showAlert?.(String(err), { title: '更新失败' });
  } finally {
    invocationSettled = true;
    try {
      Promise.resolve(unlisten?.()).catch(error => console.warn('清理 Mod 更新监听失败:', error));
    } catch (error) {
      console.warn('清理 Mod 更新监听失败:', error);
    }
    setModBulkOperationRunning(modal, false);
    if (startBtn) startBtn.textContent = '开始更新';
    if (isCurrent()) {
      renderModBulkUpdateChoices(modal, { preserveSelection: true });
      if (statusEl && resultStatus) statusEl.textContent = resultStatus;
    } else if (resultStatus) {
      showToast(`${instanceName}：${resultStatus}`, resultType, 8000);
    }
  }
}

function applyModSourceLinks(links) {
  document.querySelectorAll('#modList .mod-link.mr, #modList .mod-link.cf')
    .forEach(link => link.remove());
  for (const info of links) {
    if (!info || !info.fileName || (!info.mrUrl && !info.cfUrl)) continue;
    _applyModUrls({
      file_name: info.fileName,
      mr_url: info.mrUrl || '',
      cf_url: info.cfUrl || '',
    });
  }
}

function _applyModUrls(info) {
  const actionsEl = document.getElementById('mod-actions-' + modActionId(info.file_name));
  if (!actionsEl) return;

  const deleteBtn = actionsEl.querySelector('.mod-delete-btn');
  let linksHtml = '';
  if (info.mr_url && !actionsEl.querySelector('.mod-link.mr')) {
    linksHtml += `<a href="#" class="mod-link mr" data-url="${escapeHtml(info.mr_url)}" title="Modrinth">MR</a>`;
  }
  if (info.cf_url && !actionsEl.querySelector('.mod-link.cf')) {
    linksHtml += `<a href="#" class="mod-link cf" data-url="${escapeHtml(info.cf_url)}" title="CurseForge">CF</a>`;
  }

  if (linksHtml && deleteBtn) {
    deleteBtn.insertAdjacentHTML('beforebegin', linksHtml);
  }

  actionsEl.querySelectorAll('.mod-link').forEach(link => {
    if (link.dataset.bound === 'true') return;
    link.dataset.bound = 'true';
    link.addEventListener('click', async (e) => {
      e.preventDefault();
      e.stopPropagation();
      await openExternalUrl(link.dataset.url);
    });
  });
}

function toggledModFileName(fileName, enabled) {
  if (enabled) return String(fileName || '').replace(/\.disabled$/i, '');
  return /\.disabled$/i.test(fileName) ? fileName : `${fileName}.disabled`;
}

function sameLocalModFileName(left, right) {
  const a = String(left || '');
  const b = String(right || '');
  if (a === b) return true;
  return a.replace(/\.disabled$/i, '') === b.replace(/\.disabled$/i, '');
}

function applyLocalModToggle(oldFileName, enabled) {
  const index = currentModList.findIndex(item => item.file_name === oldFileName);
  if (index === -1) return;
  const nextFileName = toggledModFileName(oldFileName, enabled);
  const mod = {
    ...currentModList[index],
    file_name: nextFileName,
    enabled,
  };
  currentModList[index] = mod;
  updateLocalModCounts();

  const itemEl = Array.from(document.querySelectorAll('#modList .mod-item'))
    .find(item => item.dataset.file === oldFileName);
  if (!itemEl) {
    renderModList(currentModList);
    return;
  }
  if (!modVisibleInCurrentList(mod)) {
    itemEl.remove();
    if (!document.querySelector('#modList .mod-item')) {
      renderModList(currentModList);
    }
    return;
  }
  itemEl.outerHTML = renderModItem(mod);
  applyModSourceLinks(currentModSourceLinks);
}

function applyLocalModDelete(fileName) {
  const target = String(fileName || '');
  if (!target) return;
  currentModList = currentModList.filter(item => item.file_name !== target);
  const remainingFiles = new Set(currentModList.map(item => item.file_name));
  // 启用和禁用副本可以共存；保留仍对应实际文件的记录，清理切换状态遗留的别名。
  const keepRelatedFile = name => !sameLocalModFileName(name, target) || remainingFiles.has(name);
  currentModUpdateList = currentModUpdateList.filter(item => keepRelatedFile(item.fileName));
  currentModSourceLinks = currentModSourceLinks.filter(info => keepRelatedFile(info.fileName || info.file_name));
  renderModList(currentModList, { final: false });
  renderModUpdateList(currentModUpdateList);
  if (modBulkUpdateModal && !modBulkUpdateModal.classList.contains('hidden')) {
    renderModBulkUpdateChoices(modBulkUpdateModal);
  }
}

function bindModListEvents() {
  const listEl = document.getElementById('modList');
  if (!listEl || listEl.dataset.bound === 'true') return;
  listEl.dataset.bound = 'true';
  listEl.addEventListener('click', async (e) => {
    const target = e.target?.closest ? e.target : e.target?.parentElement;
    if (!target) return;
    const link = target.closest('.mod-link');
    if (link && listEl.contains(link)) {
      e.preventDefault();
      e.stopPropagation();
      await openExternalUrl(link.dataset.url);
      return;
    }

    const toggle = target.closest('.mod-toggle');
    const control = toggle || target.closest('.mod-delete-btn');
    if (!control || !listEl.contains(control) || control.disabled) return;
    e.stopPropagation();
    const gameDir = localStorage.getItem('gameDir') || '';
    const name = currentDetailInstance;
    const { file: fileName, fileIdentity: expectedFileIdentity } = control.dataset;
    const expectedInstanceIdentity = currentDetailInfo?.instanceIdentity;
    const contextSeq = instanceDetailContextSeq;
    const isCurrent = () => contextSeq === instanceDetailContextSeq && isCurrentDetailContext(gameDir, name);
    if (!name || !fileName) return;
    if (!expectedInstanceIdentity || !expectedFileIdentity) {
      showToast('无法确认实例或文件身份，请刷新实例列表后重试', 'warn');
      return;
    }
    if (!toggle) {
      const resetDeleteConfirmation = () => {
        clearTimeout(Number(control.dataset.timerId));
        delete control.dataset.timerId;
        delete control.dataset.confirming;
        control.textContent = '🗑';
        control.classList.remove('confirming');
      };
      if (!control.dataset.confirming) {
        control.dataset.confirming = 'true';
        control.textContent = '确认?';
        control.classList.add('confirming');
        control.dataset.timerId = String(setTimeout(resetDeleteConfirmation, 2000));
        return;
      }
      resetDeleteConfirmation();
    }
    control.disabled = true;
    try {
      const tauri = await waitForTauri();
      if (!isCurrent()) return;
      const result = await tauri.core.invoke(toggle ? 'toggle_mod' : 'delete_mod', {
        gameDir, name, fileName, expectedInstanceIdentity, expectedFileIdentity,
      });
      if (!isCurrent()) return;
      if (!currentModList.some(mod => mod.file_name === fileName && mod.fileIdentity === expectedFileIdentity)) {
        void loadModList(name, { force: true });
      } else if (toggle) {
        resetModUpdateState('正在读取更新缓存...');
        applyLocalModToggle(fileName, !!result);
        loadModUpdateCache({ warm: true });
      } else {
        applyLocalModDelete(fileName);
      }
    } catch (err) {
      const title = toggle ? '切换 Mod 状态失败' : '删除 Mod 失败';
      console.warn(title, err);
      if (isCurrent()) {
        await showAlert(String(err), { title });
      }
    } finally {
      control.disabled = false;
    }
  });
}

function bindModUpdateListEvents() {
  const listEl = document.getElementById('modUpdateList');
  if (!listEl || listEl.dataset.bound === 'true') return;
  listEl.dataset.bound = 'true';
  listEl.addEventListener('click', async (e) => {
    const link = e.target?.closest?.('.mod-link');
    if (!link || !listEl.contains(link)) return;
    e.preventDefault();
    e.stopPropagation();
    await openExternalUrl(link.dataset.url);
  });
}

let currentOnlineCategory = 'mod';

const CACHE_KEY = 'onlineSearchCache_v3';
const CACHE_TTL = 3 * 24 * 60 * 60 * 1000;

function getOnlineSearchCacheKey(instanceInfo, projectType, query = '') {
  const loader = instanceInfo?.loader_type || '';
  // 仅旧版 NeoForge 的 Mod 搜索兼容 Forge，不能复用现代 NeoForge 的搜索缓存。
  const compatibility = projectType === 'mod'
    && loader.toLowerCase() === 'neoforge'
    && instanceInfo?.mc_version?.trim() === '1.20.1' ? 'forge-1.20.1' : 'native';
  return `all:${loader}:${compatibility}:${projectType}:${query}`;
}

function isFreshOnlineSearchCacheEntry(entry, now = Date.now()) {
  return entry?.complete && Array.isArray(entry._data) && Number.isFinite(entry._ts)
    && now - entry._ts <= CACHE_TTL;
}

function _loadCache() {
  try {
    const raw = localStorage.getItem(CACHE_KEY);
    if (!raw) return {};
    const data = JSON.parse(raw);
    // 旧缓存没有完整性标记，无法区分正常结果与曾经的单源失败。
    const now = Date.now();
    for (const k of Object.keys(data)) {
      if (!isFreshOnlineSearchCacheEntry(data[k], now)) delete data[k];
    }
    return data || {};
  } catch { return {}; }
}

function _saveCache(cache) {
  try {
    const keys = Object.keys(cache);
    if (keys.length > 150) {
      keys.sort((a, b) => (cache[a]?._ts || 0) - (cache[b]?._ts || 0));
      keys.slice(0, keys.length - 150).forEach(k => delete cache[k]);
    }
    const json = JSON.stringify(cache);
    if (json.length > 3 * 1024 * 1024) {
      const sorted = Object.keys(cache).sort((a, b) => (cache[a]?._ts || 0) - (cache[b]?._ts || 0));
      sorted.slice(0, Math.floor(sorted.length / 2)).forEach(k => delete cache[k]);
    }
    localStorage.setItem(CACHE_KEY, JSON.stringify(cache));
  } catch (e) {
    console.warn('[cache] 缓存写入失败:', e);
  }
}

function clearInstanceCache(mcVersion, loader) {
  const prefix = `${mcVersion || ''}:${loader || ''}:`;
  const allVersionPrefix = `all:${loader || ''}:`;
  let changed = false;
  for (const key of Object.keys(onlineSearchCache)) {
    if (key.startsWith(prefix) || key.startsWith(allVersionPrefix)) {
      delete onlineSearchCache[key];
      changed = true;
    }
  }
  if (changed) _saveCache(onlineSearchCache);
}

const onlineSearchCache = _loadCache();

function readOnlineSearchCache(key) {
  const entry = onlineSearchCache[key];
  if (isFreshOnlineSearchCacheEntry(entry)) return entry._data;
  if (entry !== undefined) {
    delete onlineSearchCache[key];
    _saveCache(onlineSearchCache);
  }
  return null;
}

function clearStaleOnlineSearch(searchId) {
  const listEl = document.getElementById('onlineModList');
  if (!listEl || listEl.dataset.searchRequestId !== String(searchId)) return;
  delete listEl.dataset.searchRequestId;
  const typeLabel = { mod: 'Mod', resourcepack: '材质包', shader: '光影包' }[currentOnlineCategory] || 'Mod';
  listEl.innerHTML = `<div class="mod-list-empty">输入关键词搜索 Modrinth + CurseForge 上的全部 ${typeLabel} 版本</div>`;
}

const onlineCatContainer = document.getElementById('onlineCategoryTabs');
if (onlineCatContainer) {
  onlineCatContainer.addEventListener('click', (e) => {
    const btn = e.target.closest('.online-cat-btn');
    if (!btn) return;
    onlineCatContainer.querySelectorAll('.online-cat-btn').forEach(b => b.classList.remove('active'));
    btn.classList.add('active');
    currentOnlineCategory = btn.dataset.type;
    const searchInput = document.getElementById('onlineModSearch');
    const typeLabel = { mod: 'Mod', resourcepack: '材质包', shader: '光影包' }[currentOnlineCategory];
    if (searchInput) {
      searchInput.placeholder = `搜索 ${typeLabel}...`;
      searchInput.value = '';
    }
    searchOnlineMods();
  });
}

async function searchOnlineMods() {
  const searchId = ++_onlineSearchId;
  const requestedInstance = currentDetailInstance;
  const query = document.getElementById('onlineModSearch')?.value?.trim() || '';
  const listEl = document.getElementById('onlineModList');
  if (!listEl) return;
  const loader = currentDetailInfo?.loader_type || '';
  const compatibilityMcVersion = currentDetailInfo?.mc_version || '';
  const projectType = currentOnlineCategory;

  const cacheKey = getOnlineSearchCacheKey(currentDetailInfo, projectType, query);
  const cached = readOnlineSearchCache(cacheKey);
  if (cached) {
    const currentQuery = document.getElementById('onlineModSearch')?.value?.trim() || '';
    if (searchId === _onlineSearchId
        && currentDetailInstance === requestedInstance
        && currentOnlineCategory === projectType
        && currentQuery === query) {
      delete listEl.dataset.searchRequestId;
      renderOnlineResults(cached, query);
    }
    return;
  }

  listEl.innerHTML = '<div class="mod-list-empty">搜索中...</div>';
  listEl.dataset.searchRequestId = String(searchId);

  try {
    const tauri = await waitForTauri();
    const mcVersion = '';
    const { results, sourceErrors } = await tauri.core.invoke('search_online_mods', {
      query, mcVersion, compatibilityMcVersion, loader, projectType, includePageInfo: true,
    });
    const currentQuery = document.getElementById('onlineModSearch')?.value?.trim() || '';
    if (searchId !== _onlineSearchId
        || currentDetailInstance !== requestedInstance
        || currentOnlineCategory !== projectType
        || currentQuery !== query) {
      clearStaleOnlineSearch(searchId);
      return;
    }
    delete listEl.dataset.searchRequestId;
    if (!sourceErrors.length) {
      onlineSearchCache[cacheKey] = { _data: results, _ts: Date.now(), complete: true };
      _saveCache(onlineSearchCache);
      renderOnlineResults(results, query);
    } else {
      if (results.length) renderOnlineResults(results, query);
      else listEl.innerHTML = '';
      // 保留可用结果，但单源失败不写缓存，同一关键词可以直接重试。
      listEl.insertAdjacentHTML('afterbegin', `<div class="mod-list-empty">部分来源搜索失败（${escapeHtml(formatSearchSourceErrors(sourceErrors))}）
        <button type="button" class="btn-secondary online-search-retry">重试</button></div>`);
      listEl.querySelector('.online-search-retry')?.addEventListener('click', searchOnlineMods);
    }
  } catch (err) {
    const currentQuery = document.getElementById('onlineModSearch')?.value?.trim() || '';
    if (searchId !== _onlineSearchId
        || currentDetailInstance !== requestedInstance
        || currentOnlineCategory !== projectType
        || currentQuery !== query) {
      clearStaleOnlineSearch(searchId);
      return;
    }
    delete listEl.dataset.searchRequestId;
    listEl.innerHTML = `<div class="mod-list-empty">搜索失败: ${escapeHtml(err)}</div>`;
  }
}

function ensureOnlineModVersionModal() {
  let modal = document.getElementById('onlineModVersionModal');
  if (modal) return modal;

  document.body.insertAdjacentHTML('beforeend', `
    <dialog class="modal-overlay hidden online-mod-version-modal oaoi-modal-host" id="onlineModVersionModal" aria-labelledby="onlineModVersionTitle" hidden>
      <div class="modal-content" data-no-drag style="max-width: 620px;">
        <div class="modal-header">
          <h2 id="onlineModVersionTitle">选择版本</h2>
        </div>
        <div class="modal-body">
          <div id="onlineModVersionList" class="online-mod-version-list">
            <div class="mod-list-empty">加载中...</div>
          </div>
        </div>
        <div class="modal-footer">
          <input class="mod-search-input online-mod-version-filter" id="onlineModVersionFilter" placeholder="筛选 Minecraft 版本或文件名" aria-label="筛选 Minecraft 版本或文件名" autofocus>
          <button id="onlineModVersionCancel" class="btn btn-secondary" type="button">取消</button>
        </div>
      </div>
    </dialog>
  `);
  modal = document.getElementById('onlineModVersionModal');
  bindAppModalCancel(modal, () => activeOnlineModVersionModalClose?.(null));
  return modal;
}

let activeOnlineModVersionModalClose = null;

function closeOnlineModVersionModal() {
  activeOnlineModVersionModalClose?.(null);
  const modal = document.getElementById('onlineModVersionModal');
  if (modal) {
    if (modal.open) modal.close();
    modal.classList.add('hidden');
    modal.hidden = true;
  }
}

if (typeof window !== 'undefined') window.closeOnlineModVersionModal = closeOnlineModVersionModal;

function showOnlineModVersionModal(mod, operationContext, opener = document.activeElement) {
  const modal = ensureOnlineModVersionModal();
  const titleEl = document.getElementById('onlineModVersionTitle');
  const filterEl = document.getElementById('onlineModVersionFilter');
  const listEl = document.getElementById('onlineModVersionList');
  const cancelBtn = document.getElementById('onlineModVersionCancel');
  if (!modal || !listEl) return null;
  activeOnlineModVersionModalClose?.(null);
  const requestedLoader = operationContext.instanceInfo?.loader_type || '';
  const requestedProjectType = operationContext.projectType;
  const requestedMcVersion = operationContext.instanceInfo?.mc_version || '';

  const title = mod.cn_title ? `${mod.cn_title} (${mod.title})` : mod.title;
  if (titleEl) titleEl.textContent = `${title} - 选择下载版本`;
  if (filterEl) filterEl.value = '';
  listEl.innerHTML = '<div class="mod-list-empty">正在加载版本列表...</div>';
  modal.hidden = false;
  modal.classList.remove('hidden');

  return new Promise((resolve) => {
    let resolved = false;
    let loading = true;
    let versions = [];
    let loadError = '';

    const close = (value) => {
      if (resolved) return;
      resolved = true;
      const ownsModal = activeOnlineModVersionModalClose === close;
      if (ownsModal) {
        activeOnlineModVersionModalClose = null;
        if (modal.open) modal.close();
        modal.classList.add('hidden');
        modal.hidden = true;
      }
      cancelBtn?.removeEventListener('click', onCancel);
      modal.removeEventListener('click', onOverlayClick);
      filterEl?.removeEventListener('input', render);
      resolve(value);
      if (ownsModal) void Promise.resolve().then(() => {
        if (modal.hidden && opener?.isConnected && !opener.disabled) opener.focus();
      });
    };

    const onCancel = () => close(null);
    const onOverlayClick = (e) => {
      if (e.target === modal) close(null);
    };

    const render = () => {
      if (loading) {
        listEl.innerHTML = '<div class="mod-list-empty">正在加载版本列表...</div>';
        return;
      }
      if (loadError) {
        listEl.innerHTML = `<div class="mod-list-empty">加载失败: ${escapeHtml(loadError)}</div>`;
        return;
      }

      const term = (filterEl?.value || '').trim().toLowerCase();
      const currentMc = requestedMcVersion;
      const filtered = term
        ? versions.filter(v => {
            const text = `${v.version_name} ${v.mc_versions} ${v.loaders} ${v.file_name}`.toLowerCase();
            return text.includes(term);
          })
        : versions;

      if (filtered.length === 0) {
        listEl.innerHTML = '<div class="mod-list-empty">暂无可用版本</div>';
        return;
      }

      listEl.innerHTML = filtered.map((v, idx) => {
        const mcList = String(v.mc_versions || '').split(',').map(s => s.trim()).filter(Boolean);
        const isCurrent = currentMc && mcList.includes(currentMc);
        const size = formatFileSize(v.file_size || 0);
        return `
          <div class="online-mod-version-row ${isCurrent ? 'recommended' : ''}">
            <div class="online-mod-version-info">
              <div class="online-mod-version-name" title="${escapeHtml(v.version_name || v.file_name || '')}">
                ${escapeHtml(v.version_name || v.file_name || '未命名版本')}
              </div>
              <div class="online-mod-version-meta">
                <span>MC ${escapeHtml(v.mc_versions || '未知')}</span>
                ${v.loaders ? `<span>${escapeHtml(v.loaders)}</span>` : ''}
                ${size ? `<span>${size}</span>` : ''}
                ${v.date ? `<span>${escapeHtml(v.date)}</span>` : ''}
                ${isCurrent ? '<span class="online-mod-version-current">当前版本</span>' : ''}
              </div>
              <div class="online-mod-version-file" title="${escapeHtml(v.file_name || '')}">
                ${escapeHtml(v.file_name || '')}
              </div>
            </div>
            <button class="online-mod-version-pick" data-index="${idx}">下载</button>
          </div>
        `;
      }).join('');

      listEl.querySelectorAll('.online-mod-version-pick').forEach(btn => {
        btn.addEventListener('click', () => {
          close(filtered[Number(btn.dataset.index)]);
        });
      });
    };

    activeOnlineModVersionModalClose = close;
    cancelBtn?.addEventListener('click', onCancel);
    modal.addEventListener('click', onOverlayClick);
    filterEl?.addEventListener('input', render);

    render();
    openAppModal(modal);
    filterEl?.focus();
    (async () => {
      try {
        const tauri = await waitForTauri();
        const result = await tauri.core.invoke('get_online_mod_versions', {
          projectId: mod.project_id,
          loader: requestedLoader,
          mcVersion: requestedMcVersion,
          projectType: requestedProjectType,
        });
        if (resolved) return;
        versions = (Array.isArray(result) ? result : []).filter(version => {
          if (!requestedMcVersion) return true;
          return String(version.mc_versions || '')
            .split(',')
            .map(item => item.trim())
            .includes(requestedMcVersion);
        });
      } catch (err) {
        if (resolved) return;
        loadError = String(err);
      }
      loading = false;
      render();
    })();
  });
}

function onlineModDownloadKey(gameDir, instanceName, projectType, projectId, instanceIdentity) {
  return `${gameDir}\u0000${instanceName}\u0000${projectType}\u0000${projectId}\u0000${instanceIdentity}`;
}

function isOnlineModOperationContextCurrent(context) {
  const info = currentDetailInfo || {};
  return context.contextSeq === instanceDetailContextSeq
    && isCurrentDetailContext(context.gameDir, context.instanceName)
    && currentOnlineCategory === context.projectType
    && info.instanceIdentity === context.instanceInfo?.instanceIdentity
    && String(info.mc_version || '') === String(context.instanceInfo?.mc_version || '')
    && String(info.loader_type || '') === String(context.instanceInfo?.loader_type || '')
    && String(info.loader_version || '') === String(context.instanceInfo?.loader_version || '');
}

function getActiveOnlineModDownload(gameDir, instanceName, projectType, projectId, instanceIdentity) {
  return activeOnlineModDownloads.get(
    onlineModDownloadKey(gameDir, instanceName, projectType, projectId, instanceIdentity)
  ) || null;
}

function updateOnlineModDownloadButtons(task, text, disabled = false, done = false) {
  // 下载任务必须和当前资源类别一致，避免旧 Mod 任务改写材质包/光影包按钮。
  if (!task || !task.projectType || !isCurrentDetailContext(task.gameDir, task.instanceName)
      || task.instanceIdentity !== currentDetailInfo?.instanceIdentity
      || currentOnlineCategory !== task.projectType) return;
  document.querySelectorAll('#onlineModList .online-mod-dl-btn').forEach(btn => {
    if (btn.dataset.project !== task.projectId) return;
    btn.textContent = text;
    btn.disabled = disabled;
    btn.classList.toggle('done', done);
  });
}

function renderOnlineResults(results, query) {
  const listEl = document.getElementById('onlineModList');
  if (!listEl) return;
  const renderedContext = {
    contextSeq: instanceDetailContextSeq,
    gameDir: localStorage.getItem('gameDir') || '',
    instanceName: currentDetailInstance,
    projectType: currentOnlineCategory,
    instanceInfo: currentDetailInfo ? { ...currentDetailInfo } : null,
  };
  const { gameDir, instanceName, projectType, instanceInfo } = renderedContext;
  const instanceIdentity = instanceInfo?.instanceIdentity;

  if (results.length === 0) {
    const isChinese = /[\u4e00-\u9fa5]/.test(query);
    const safeQuery = escapeHtml(query || '');
    listEl.innerHTML = `<div class="mod-list-empty">
      未找到匹配的结果${isChinese ? '<br><span style="font-size:11px;margin-top:4px;display:inline-block;">中文搜索推荐 <a href="#" class="mcmod-search-link" style="color:var(--pink-700);font-weight:600;">在MC百科搜索「' + safeQuery + '」</a></span>' : ''}
    </div>`;
    if (isChinese) {
      listEl.querySelector('.mcmod-search-link')?.addEventListener('click', (e) => {
        e.preventDefault();
        openExternalUrl(`https://search.mcmod.cn/s?key=${encodeURIComponent(query)}&filter=1`);
      });
    }
    return;
  }


  listEl.innerHTML = results.map(mod => {
    const dlCount = escapeHtml(formatDownloads(mod.downloads));
    const src = getSourceInfo(mod);
    const sourceLabel = escapeHtml(src.label);
    const sourceClass = src.cssClass === 'both' || src.cssClass === 'cf' ? src.cssClass : 'mr';
    const hasMR = src.hasMR;
    const hasCF = src.hasCF;
    const displayTitle = mod.cn_title ? `${mod.cn_title} (${mod.title})` : mod.title;
    const iconUrl = escapeHtml(mod.icon_url || '');
    const mrUrl = escapeHtml(mod.mr_url || '');
    const cfUrl = escapeHtml(mod.cf_url || '');
    const projectId = escapeHtml(mod.project_id || '');
    const title = escapeHtml(mod.title || '');
    const activeDownload = getActiveOnlineModDownload(
      gameDir,
      instanceName,
      projectType,
      String(mod.project_id || ''),
      instanceIdentity
    );
    const downloadText = activeDownload
      ? (activeDownload.committing ? '收尾中...' : (activeDownload.cancelRequested ? '取消中...' : '取消'))
      : '下载';
    const downloadDisabled = activeDownload?.committing || activeDownload?.cancelRequested ? ' disabled' : '';
    return `
      <div class="online-mod-card">
        <img class="online-mod-icon" src="${iconUrl}" alt="" onerror="this.style.display='none'">
        <div class="online-mod-info">
          <div class="online-mod-title" title="${escapeHtml(displayTitle)}">
            <span class="mod-source-tag ${sourceClass}">${sourceLabel}</span> ${escapeHtml(displayTitle)}
          </div>
          <div class="online-mod-desc" title="${escapeHtml(mod.description)}">${escapeHtml(mod.description)}</div>
          <div class="online-mod-meta">${escapeHtml(mod.author || '')} · ${dlCount} 下载</div>
        </div>
        <div class="online-mod-actions">
          <div class="mod-link-row">
            ${hasMR ? `<button class="mod-link-btn mr" data-url="${mrUrl}" aria-label="在 Modrinth 查看">MR</button>` : ''}
            ${hasCF ? `<button class="mod-link-btn cf" data-url="${cfUrl}" aria-label="在 CurseForge 查看">CF</button>` : ''}
          </div>
          <button class="online-mod-dl-btn" data-project="${projectId}" data-title="${title}"${downloadDisabled}>${downloadText}</button>
        </div>
      </div>
    `;
  }).join('');

  listEl.querySelectorAll('.mod-link-btn').forEach(btn => {
    btn.addEventListener('click', async (e) => {
      e.stopPropagation();
      e.preventDefault();
      await openExternalUrl(btn.dataset.url);
    });
  });

  listEl.querySelectorAll('.online-mod-dl-btn').forEach(btn => {
    btn.addEventListener('click', async (e) => {
      e.stopPropagation();
      e.preventDefault();
      const projectId = btn.dataset.project;
      const operationContext = {
        ...renderedContext,
        instanceInfo: { ...instanceInfo, loader_version: currentDetailInfo?.loader_version },
      };
      if (!isOnlineModOperationContextCurrent(operationContext)) return;
      if (!instanceIdentity) {
        showToast('无法确认实例身份，请刷新实例列表后重试', 'warn');
        return;
      }
      const taskIdentity = { gameDir, instanceName, projectType, projectId, instanceIdentity };
      const runningTask = getActiveOnlineModDownload(gameDir, instanceName, projectType, projectId, instanceIdentity);
      if (runningTask) {
        await runningTask.cancel();
        return;
      }
      if (btn.disabled) return;
      const taskKey = onlineModDownloadKey(gameDir, instanceName, projectType, projectId, instanceIdentity);
      const previousReset = onlineModDownloadResetTimers.get(taskKey);
      if (previousReset !== undefined) {
        clearTimeout(previousReset);
        onlineModDownloadResetTimers.delete(taskKey);
      }
      btn.disabled = true;
      const originalText = previousReset === undefined ? btn.textContent : '下载';
      btn.textContent = '选择版本...';
      let startedTask = null;
      let progressUnlisten = null;

      try {
        const mod = results.find(item => item.project_id === btn.dataset.project);
        if (!mod) throw new Error('未找到 Mod 信息');
        const selectedVersion = await showOnlineModVersionModal(mod, operationContext, btn);
        if (!selectedVersion || !isOnlineModOperationContextCurrent(operationContext)) return;

        const versionId = selectedVersion.version_id || '';
        const taskName = `online-mod:${instanceName}:${projectId}:${versionId}`;
        const tauri = await waitForTauri();
        if (!isOnlineModOperationContextCurrent(operationContext)) return;
        const javaPath = projectType === 'mod'
          ? await resolveModOperationJavaPath(tauri, instanceName, gameDir, operationContext.instanceInfo)
          : null;
        const task = {
          key: taskKey,
          id: createUiTaskId('online-mod'),
          ...taskIdentity,
          taskName,
          cancelRequested: false,
          committing: false,
          settled: false,
          cancel: null,
        };
        startedTask = task;
        task.cancel = async () => {
          if (task.settled || task.committing || task.cancelRequested || activeOnlineModDownloads.get(task.key) !== task) return;
          task.cancelRequested = true;
          updateOnlineModDownloadButtons(task, '取消中...', true);
          try {
            await tauri.core.invoke('cancel_modpack_install', { fileName: taskName, gameDir, progressId: task.id });
          } catch (err) {
            if (task.settled || activeOnlineModDownloads.get(task.key) !== task) return;
            task.cancelRequested = false;
            task.committing ||= String(err).includes('正在提交');
            updateOnlineModDownloadButtons(task, task.committing ? '收尾中...' : '取消', task.committing);
            console.warn('取消下载失败:', err);
          }
        };
        try {
          progressUnlisten = await tauri.event?.listen('online-mod-download-progress', ({ payload }) => {
            if (payload?.taskId !== task.id || payload.stage !== 'committing'
                || task.settled || activeOnlineModDownloads.get(taskKey) !== task) return;
            task.committing = true;
            updateOnlineModDownloadButtons(task, '收尾中...', true);
          });
        } catch (error) {
          console.warn('监听 Mod 下载收尾失败:', error);
        }
        if (!isOnlineModOperationContextCurrent(operationContext) || activeOnlineModDownloads.has(taskKey)) return;
        activeOnlineModDownloads.set(taskKey, task);
        updateOnlineModDownloadButtons(task, '取消');
        if (btn.isConnected && document.body && document.activeElement === document.body) btn.focus();
        const result = await tauri.core.invoke('download_online_mod', {
          progressId: task.id,
          gameDir,
          name: instanceName,
          projectId,
          mcVersion: instanceInfo?.mc_version || '',
          loader: instanceInfo?.loader_type || '',
          projectType,
          versionId,
          expectedInstanceIdentity: instanceIdentity,
          javaPath,
        });
        task.settled = true;
        if (activeOnlineModDownloads.get(taskKey) === task) {
          activeOnlineModDownloads.delete(taskKey);
        }
        updateOnlineModDownloadButtons(task, '已下载', false, true);
        if (result?.warning) showToast(sanitizeUiError(result.warning), 'warn', 8000);
        if (isCurrentDetailContext(gameDir, instanceName) && currentDetailInfo?.instanceIdentity === instanceIdentity) {
          resetModUpdateState('正在读取更新缓存...');
          loadModList(instanceName, { force: true });
        }
      } catch (err) {
        const errMsg = sanitizeUiError(err);
        // 回滚失败可能提到取消，使用后端终态区分可安全重试和需要处理的失败。
        const wasCancelled = err?.kind === 'cancelled'
          || (typeof err === 'string' && startedTask?.cancelRequested
            && /^(?:用户(?:已)?取消(?:下载)?|已取消下载|cancelled)$/i.test(errMsg));
        if (startedTask) {
          startedTask.settled = true;
          if (activeOnlineModDownloads.get(startedTask.key) === startedTask) {
            activeOnlineModDownloads.delete(startedTask.key);
          }
        }
        if (wasCancelled) {
          updateOnlineModDownloadButtons(taskIdentity, '已取消');
        } else if (err?.kind !== 'rollback-failed' && (errMsg.includes('没有找到') || errMsg.includes('无可用'))) {
          updateOnlineModDownloadButtons(taskIdentity, '无此版本');
        } else {
          updateOnlineModDownloadButtons(taskIdentity, '失败');
        }
        if (!wasCancelled) reportDownloadFailure(startedTask?.id || createUiTaskId('mod-download'),
          '下载 ' + (btn.dataset.title || 'Mod') + ' 失败', err, err?.retainedPath);
        const resetTimer = setTimeout(() => {
          if (onlineModDownloadResetTimers.get(taskKey) !== resetTimer) return;
          onlineModDownloadResetTimers.delete(taskKey);
          if (!activeOnlineModDownloads.has(taskKey)) {
            updateOnlineModDownloadButtons(taskIdentity, '下载');
          }
        }, 3000);
        onlineModDownloadResetTimers.set(taskKey, resetTimer);
        if (!wasCancelled) console.warn('下载 Mod 未完成:', errMsg);
      } finally {
        if (btn.textContent === '选择版本...') {
          btn.disabled = false;
          btn.textContent = originalText;
        }
        try {
          await progressUnlisten?.();
        } catch (error) {
          console.warn('清理 Mod 下载监听失败:', error);
        }
      }
    });
  });
}

function initInstanceDetailPage() {
  ensureModpackExportModal();
  bindModListEvents();
  bindModUpdateListEvents();
  bindModUpdateCacheEvents();
  window.addEventListener('resize', scheduleQuickAccessFit);

  const backBtn = document.getElementById('instanceBackBtn');
  if (backBtn) {
    backBtn.addEventListener('click', () => {
      closeInstanceSettingsModal();
      closeOnlineModVersionModal();
      const pages = document.querySelectorAll('.page');
      const navItems = document.querySelectorAll('.nav-item');
      pages.forEach(p => p.classList.remove('active'));
      navItems.forEach(n => n.classList.remove('active'));
      document.getElementById('pageDownload').classList.add('active');
      const dlNav = document.querySelector('[data-page="download"]');
      if (dlNav) dlNav.classList.add('active');
      instanceDetailContextSeq++;
      modListRenderSeq++;
      currentDetailInstance = null;
      currentDetailInfo = null;
      currentModList = [];
      modListComplete = false;
      resetModUpdateState('正在读取更新缓存...');
    });
  }

  document.querySelectorAll('.instance-folder-btn[data-sub]').forEach(btn => {
    btn.addEventListener('click', async () => {
      if (!currentDetailInstance) return;
      const name = currentDetailInstance;
      const gameDir = localStorage.getItem('gameDir') || '';
      const expectedInstanceIdentity = currentDetailInfo?.instanceIdentity;
      if (!expectedInstanceIdentity) {
        showToast('无法确认实例目录身份，请刷新实例列表后重试。', 'warn');
        return;
      }
      const contextSeq = instanceDetailContextSeq;
      const isCurrent = () => contextSeq === instanceDetailContextSeq && isCurrentDetailContext(gameDir, name)
        && currentDetailInfo?.instanceIdentity === expectedInstanceIdentity;
      try {
        const tauri = await waitForTauri();
        if (!isCurrent()) return;
        await tauri.core.invoke('open_folder', { gameDir, name, subDir: btn.dataset.sub, expectedInstanceIdentity });
      } catch (err) {
        if (isCurrent()) {
          showToast(`打开目录失败：${err?.message || err}`, 'error');
        }
      }
    });
  });
  document.getElementById('instanceExportBtn')?.addEventListener('click', showModpackExportModal);
  document.getElementById('instanceAnalyzeBtn')?.addEventListener('click', analyzeCurrentInstanceMods);
  document.getElementById('instanceFabricUpdateBtn')?.addEventListener('click', upgradeCurrentFabricLoader);

  document.querySelectorAll('.mod-tab').forEach(tab => {
    tab.addEventListener('click', () => switchModTab(tab.dataset.tab));
  });

  document.getElementById('modSearchInput')?.addEventListener('input', () => renderModList(currentModList));
  document.getElementById('modRefreshBtn')?.addEventListener('click', () => {
    resetModUpdateState('正在读取更新缓存...');
    loadModList(currentDetailInstance, { force: true });
  });
  document.getElementById('modUpdateRetryBtn')?.addEventListener('click', async (event) => {
    const button = event.currentTarget;
    button.disabled = true;
    try {
      await loadModUpdateCache({ retry: button.dataset.action !== 'recheck' });
    } finally {
      button.disabled = false;
    }
  });
  document.getElementById('modBulkUpdateBtn')?.addEventListener('click', showModBulkUpdateModal);

  document.getElementById('instanceConfigBtn')?.addEventListener('click', showInstanceSettingsModal);

  document.getElementById('onlineModSearchBtn')?.addEventListener('click', searchOnlineMods);
  const onlineSearchInput = document.getElementById('onlineModSearch');
  onlineSearchInput?.addEventListener('input', () => {
    const listEl = document.getElementById('onlineModList');
    const pendingId = Number(listEl?.dataset.searchRequestId || 0);
    if (!pendingId) return;
    _onlineSearchId++;
    clearStaleOnlineSearch(pendingId);
  });
  onlineSearchInput?.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') searchOnlineMods();
  });

  const launchDetailInstance = (fullRepair = false) => {
    if (!currentDetailInstance) return;
    const targetInstance = currentDetailInstance;
    const targetIdentity = currentDetailInfo?.instanceIdentity;
    if (!targetIdentity) {
      showToast('无法确认实例身份，请重新打开详情后启动', 'warn');
      return;
    }
    const sel = document.getElementById('versionSelector');
    if (sel) {
      sel.value = targetInstance;
      localStorage.setItem('selectedVersion', targetInstance);
      syncVersionDropdown(instancesCache, targetInstance);
    }
    const pages = document.querySelectorAll('.page');
    const navItems = document.querySelectorAll('.nav-item');
    pages.forEach(p => p.classList.remove('active'));
    navItems.forEach(n => n.classList.remove('active'));
    document.getElementById('pageHome').classList.add('active');
    document.querySelector('[data-page="home"]')?.classList.add('active');
    if (typeof window.launchMinecraftInstance === 'function') {
      void window.launchMinecraftInstance(targetInstance, targetIdentity, { fullRepair });
    } else {
      showToast('启动功能尚未初始化，请稍后重试', 'warn');
    }
  };
  document.getElementById('instanceLaunchBtn')?.addEventListener('click', () => launchDetailInstance());
  document.getElementById('instanceFullRepairBtn')?.addEventListener('click', () => launchDetailInstance(true));

  document.getElementById('instanceDeleteBtn')?.addEventListener('click', async () => {
    if (!currentDetailInstance) return;
    const instanceName = currentDetailInstance;
    const instanceInfo = currentDetailInfo ? { ...currentDetailInfo } : null;
    const expectedInstanceIdentity = instanceInfo?.instanceIdentity;
    if (!expectedInstanceIdentity) {
      showToast('无法确认实例身份，请刷新实例列表后重试', 'warn');
      return;
    }
    const detailContextSeq = instanceDetailContextSeq;
    try {
      const gameDir = localStorage.getItem('gameDir') || '';
      const confirmed = await showConfirm(
        `确定删除版本 ${instanceName} 吗？此操作不可恢复。`,
        { title: '删除确认', kind: 'danger' }
      );
      if (!confirmed) return;
      const tauri = await waitForTauri();
      await ensureInstanceGameDirIdentity(gameDir);
      const result = await tauri.core.invoke('delete_version', { gameDir, name: instanceName, expectedInstanceIdentity });
      removeInstanceSettings(instanceName, gameDir);
      // 仅在最后一个同版本、同 Loader 的实例删除后清理共享缓存。
      const mcV = instanceInfo?.mc_version;
      const ldr = instanceInfo?.loader_type;
      const othersSame = (typeof instancesCache !== 'undefined' ? instancesCache : [])
        .filter(v => v.name !== instanceName && v.mc_version === mcV && v.loader_type === ldr);
      if (othersSame.length === 0) {
        clearInstanceCache(mcV, ldr);
      }
      if (detailContextSeq === instanceDetailContextSeq
          && currentDetailInfo?.instanceIdentity === expectedInstanceIdentity
          && isCurrentDetailContext(gameDir, instanceName)
          && document.getElementById('pageInstanceDetail')?.classList.contains('active')) {
        document.getElementById('instanceBackBtn')?.click();
      }
      loadInstalledVersions({ fresh: true });
      if (result?.cleanup_warning) {
        showAlert(result.cleanup_warning, {
          title: '实例清理未完成',
          kind: 'warning',
          copyableText: result.cleanup_path ?? '',
        });
      }
    } catch (err) {
      showToast('删除失败: ' + err, 'error');
    }
  });
}
