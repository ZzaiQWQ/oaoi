function resolveManualJavaPath(instanceName, gameDir, instanceMode) {
  const globalPath = localStorage.getItem('selectedJavaPath');
  return instanceMode === 'manual'
    ? readInstanceSetting('javaPath', instanceName, gameDir) || globalPath
    : globalPath;
}

function resolveInstanceJavaSelection(instanceName, gameDir, mcVersion, javaMajor) {
  const instanceMode = readInstanceSetting('javaMode', instanceName, gameDir) || 'global';
  const mode = instanceMode === 'global' ? (localStorage.getItem('javaMode') || 'auto') : instanceMode;
  // 启动和 Mod 检测共用覆盖规则及版本映射，避免把推荐 Java 当成手动运行时。
  return {
    mode,
    // 官方元数据适用于周快照和特殊版本，版本名映射仅作缺失字段的回退。
    requiredMajor: getRequiredJavaMajor(mcVersion || instanceName.split('-')[0], javaMajor),
    path: mode === 'auto' ? null : resolveManualJavaPath(instanceName, gameDir, instanceMode),
  };
}

const MC_NEWS_API = 'https://launchercontent.mojang.com/v2/javaPatchNotes.json';
const MC_IMG_BASE = 'https://launchercontent.mojang.com';
const MC_NEWS_CACHE_KEY = 'mcOfficialNewsCache';

(async function loadNews() {
  const container = document.getElementById('newsCards');
  if (!container) return;

  function readCachedNews() {
    try {
      const cached = JSON.parse(localStorage.getItem(MC_NEWS_CACHE_KEY) || '[]');
      return Array.isArray(cached) ? cached : [];
    } catch {
      return [];
    }
  }

  async function fetchJsonWithTimeout(url, timeoutMs) {
    const controller = typeof AbortController === 'undefined' ? null : new AbortController();
    let timer;
    const timeout = new Promise((_, reject) => {
      timer = setTimeout(() => {
        reject(new Error('官方资讯请求超时'));
        controller?.abort();
      }, timeoutMs);
    });
    try {
      // 正文读取也要计入超时；不支持中止请求时仍能及时回退缓存。
      return await Promise.race([
        (async () => {
          const resp = await fetch(url, controller ? { signal: controller.signal } : undefined);
          if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
          return await resp.json();
        })(),
        timeout,
      ]);
    } finally {
      clearTimeout(timer);
    }
  }

  function renderNewsCards(items) {
    container.innerHTML = items.map(n => `
      <article class="news-card">
        <div class="news-card-img"><img src="${escapeHtml(n.img)}" alt="" onerror="this.src='assets/bg-2.webp'"></div>
        <div class="news-card-content">
          <h3>${n.link
            ? `<button type="button" class="news-card-link" data-link="${escapeHtml(n.link)}">${escapeHtml(n.title)}</button>`
            : escapeHtml(n.title)}</h3>
          <p>${escapeHtml(n.desc)}</p>
        </div>
      </article>`).join('');
    container.querySelectorAll('.news-card-link').forEach(card => {
      card.addEventListener('click', () => openExternalUrl(card.dataset.link));
    });
    initNewsHoverEffects(container);
  }

  try {
    const data = await fetchJsonWithTimeout(MC_NEWS_API, 8000);

    const posts = (data.entries || [])
      .sort((a, b) => new Date(b.date) - new Date(a.date))
      .slice(0, 4);

    if (!posts.length) {
      const cached = readCachedNews();
      if (cached.length) renderNewsCards(cached);
      else container.innerHTML = '<div class="news-empty"><p>官方资讯暂时没有内容</p></div>';
      return;
    }

    const items = posts.map(post => {
      const slug = (post.title || '')
        .toLowerCase()
        .replace(/[:]/g, '')
        .replace(/[.\s]+/g, '-')
        .replace(/-+/g, '-')
        .replace(/^-|-$/g, '');
      return {
        title: post.title || '无标题',
        desc: (post.shortText || '').slice(0, 80),
        img: post.image?.url ? MC_IMG_BASE + post.image.url : 'assets/bg-2.webp',
        link: `https://www.minecraft.net/en-us/article/${slug}`,
      };
    });

    try {
      localStorage.setItem(MC_NEWS_CACHE_KEY, JSON.stringify(items));
    } catch (cacheError) {
      console.warn('[news] 无法保存官方资讯缓存:', cacheError);
    }
    renderNewsCards(items);
  } catch (e) {
    console.warn('[news] Minecraft 官方资讯加载失败:', e);
    const cached = readCachedNews();
    if (cached.length) {
      renderNewsCards(cached);
    } else {
      container.innerHTML = '<div class="news-empty"><p>官方资讯加载失败，请稍后重试</p></div>';
    }
  }
})();


function getRequiredJavaMajor(mcVersion, javaMajor) {
  if (Number.isInteger(javaMajor) && javaMajor > 0 && javaMajor <= 0xffffffff) return javaMajor;
  if (!mcVersion) return 21;
  const version = String(mcVersion).trim().toLowerCase();
  const snapshot = version.match(/^(\d+)w(\d+)/);
  if (snapshot) {
    const year = parseInt(snapshot[1], 10);
    const week = parseInt(snapshot[2], 10);
    if (year >= 26) return 25;
    if (year > 24 || (year === 24 && week >= 14)) return 21;
    if (year > 21 || (year === 21 && week >= 19)) return 17;
    if (year >= 14) return 8;
    return 7;
  }
  if (version === '1.rv-pre1' || version === '3d shareware v1.34') return 8;
  const parts = version.split('.');
  const major = parseInt(parts[0]) || 1;
  const minor = parseInt(parts[1]) || 0;
  const patch = parseInt(parts[2]) || 0;
  if (major >= 26) return 25;
  if (minor >= 21 || (minor === 20 && patch >= 5)) return 21;
  if (minor >= 17) return 17;
  // 1.7.10 继续用 Java 8，只有更老版本走 Java 7。
  if (minor < 7 || (minor === 7 && patch < 10)) return 7;
  return 8;
}

let instancesCache = [];
let instancesCacheGameDir = '';
let isLaunching = false;
let javaDownloadModalTimer = null;
let launchRepairModalTimer = null;
let installedVersionsRequestSeq = 0;
let activeLaunchTask = null;
let activeJavaDownloadUiTask = null;
let crashAnalysisSeq = 0;
let activeCrashAnalysisTask = null;
const reportedLaunchCrashes = new Set();

const INSTANCE_SETTING_PREFIXES = ['mem', 'javaMode', 'javaPath', 'jvmArgs', 'jvmPreset'];
const instanceGameDirIdentities = new Map();
const instanceGameDirIdentityLoads = new Map();
const installedVersionRequests = new Map();

function createLaunchTaskId() {
  // 页面重载后旧游戏仍会回传事件，随机标识防止新页面复用旧任务编号。
  const bytes = new Uint8Array(16);
  globalThis.crypto.getRandomValues(bytes);
  return Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('');
}

function normalizeInstanceGameDir(gameDir) {
  // 查询身份前保留路径的大小写，避免把 Windows 敏感目录并入同一个缓存。
  const directory = String(gameDir || '').replace(/\//g, '\\');
  // C:\\ 是盘符根目录，C: 则依赖该盘的工作目录。
  return /^[a-z]:\\+$/i.test(directory) ? directory.slice(0, 3) : directory.replace(/\\+$/, '');
}

function resolveMinecraftGameDir(gameDir) {
  const path = String(gameDir || '').replace(/\//g, '\\');
  if (!path) return '';
  const base = path.replace(/\\+$/, '');
  if (/(^|\\|^[a-z]:)\.minecraft$/i.test(base)) return base;
  return base + (/^[a-z]:$/i.test(path) ? '' : '\\') + '.minecraft';
}

function matchesRuntimeGameDirectory(gameDir, gameDirIdentity, eventGameDir, eventIdentity) {
  if (gameDirIdentity && eventIdentity) return gameDirIdentity === eventIdentity;
  return Boolean(eventGameDir)
    && normalizeInstanceGameDir(resolveMinecraftGameDir(eventGameDir))
      === normalizeInstanceGameDir(resolveMinecraftGameDir(gameDir));
}

function requestInstalledVersions(tauri, gameDir, fresh = false) {
  const identity = instanceGameDirIdentities.get(normalizeInstanceGameDir(gameDir))?.key;
  const key = identity
    ? 'id:' + identity
    : 'path:' + normalizeInstanceGameDir(resolveMinecraftGameDir(gameDir));
  const state = installedVersionRequests.get(key) || { inFlight: 0, latest: null };
  if (state.latest?.active && !fresh) return state.latest.promise;

  const scan = { active: true, promise: null };
  state.latest = scan;
  state.inFlight += 1;
  installedVersionRequests.set(key, state);
  const finish = (success, value) => {
    scan.active = false;
    state.inFlight -= 1;
    if (state.inFlight === 0) installedVersionRequests.delete(key);
    if (scan !== state.latest) return state.latest.promise;
    if (!success) throw value;
    return value;
  };
  scan.promise = Promise.resolve()
    .then(() => tauri.core.invoke('list_installed_versions', { gameDir, includeDamaged: true }))
    .then(result => finish(true, result), error => finish(false, error));
  return scan.promise;
}

async function ensureInstanceGameDirIdentity(gameDir) {
  const lookupKey = normalizeInstanceGameDir(gameDir);
  if (!lookupKey) throw new Error('请先选择游戏目录');
  if (instanceGameDirIdentities.has(lookupKey)) return instanceGameDirIdentities.get(lookupKey).key;
  if (instanceGameDirIdentityLoads.has(lookupKey)) return instanceGameDirIdentityLoads.get(lookupKey);
  const pending = (async () => {
    const tauri = await waitForTauri();
    const readIdentity = async directory => {
      const key = await tauri.core.invoke('get_game_directory_identity', { gameDir: directory });
      if (typeof key !== 'string' || !key) throw new Error('无法确认游戏目录身份');
      return key;
    };
    const key = await readIdentity(gameDir);
    const legacyDir = String(gameDir || '').trim().replace(/\//g, '\\').replace(/\\+$/, '').toLowerCase();
    // 敏感目录的历史折叠键归属不明；其余旧键也须经后端确认。
    const canMigrateLegacy = !key.startsWith('case-sensitive:') && Boolean(legacyDir)
      && (legacyDir === lookupKey || await readIdentity(legacyDir).then(identity => identity === key, () => false));
    const identity = { key, legacyDir, canMigrateLegacy };
    instanceGameDirIdentities.set(lookupKey, identity);
    if (canMigrateLegacy) instanceGameDirIdentities.set(legacyDir, identity);
    return key;
  })();
  instanceGameDirIdentityLoads.set(lookupKey, pending);
  try {
    return await pending;
  } finally {
    instanceGameDirIdentityLoads.delete(lookupKey);
  }
}

function getInstanceGameDirIdentity(gameDir) {
  const identity = instanceGameDirIdentities.get(normalizeInstanceGameDir(gameDir));
  if (!identity) throw new Error('游戏目录身份尚未就绪，请稍后重试');
  return identity;
}

function getInstanceSettingStorageKey(prefix, instanceName, gameDir = localStorage.getItem('gameDir') || '') {
  const identity = getInstanceGameDirIdentity(gameDir);
  return `instanceSetting:v2:${encodeURIComponent(identity.key)}:${encodeURIComponent(instanceName || '')}:${prefix}`;
}

function getLegacyInstanceSettingKeys(prefix, instanceName, gameDir) {
  const identity = getInstanceGameDirIdentity(gameDir);
  // 无目录的历史设置无法确认归属，保留原键，避免误用于另一游戏目录的同名实例。
  if (!identity.canMigrateLegacy) return [];
  return [`instanceSetting:${encodeURIComponent(identity.legacyDir)}:${encodeURIComponent(instanceName)}:${prefix}`];
}

function readInstanceSetting(prefix, instanceName, gameDir = localStorage.getItem('gameDir') || '') {
  const value = localStorage.getItem(getInstanceSettingStorageKey(prefix, instanceName, gameDir));
  if (value !== null) return value;
  for (const key of getLegacyInstanceSettingKeys(prefix, instanceName, gameDir)) {
    const legacyValue = localStorage.getItem(key);
    if (legacyValue !== null) return legacyValue;
  }
  return null;
}

function migrateInstanceSettings(instanceName, gameDir = localStorage.getItem('gameDir') || '') {
  if (!instanceName || !normalizeInstanceGameDir(gameDir)) return;
  for (const prefix of INSTANCE_SETTING_PREFIXES) {
    const newKey = getInstanceSettingStorageKey(prefix, instanceName, gameDir);
    const legacyKeys = getLegacyInstanceSettingKeys(prefix, instanceName, gameDir);
    try {
      const legacyValue = legacyKeys.map(key => localStorage.getItem(key)).find(value => value !== null);
      if (legacyValue === undefined) continue;
      if (localStorage.getItem(newKey) === null) localStorage.setItem(newKey, legacyValue);
      legacyKeys.forEach(key => localStorage.removeItem(key));
    } catch (error) {
      console.warn('[instance] 迁移启动设置失败:', error);
    }
  }
}

function writeInstanceSetting(prefix, instanceName, gameDir, value) {
  const key = getInstanceSettingStorageKey(prefix, instanceName, gameDir);
  // 新值写入成功后再清旧键；清空时先移除回退值，防止旧设置重新生效。
  if (value !== null) localStorage.setItem(key, value);
  for (const legacyKey of getLegacyInstanceSettingKeys(prefix, instanceName, gameDir)) {
    localStorage.removeItem(legacyKey);
  }
  if (value === null) localStorage.removeItem(key);
}

function removeInstanceSettings(instanceName, gameDir = localStorage.getItem('gameDir') || '') {
  if (!instanceName) return false;
  let removed = true;
  for (const prefix of INSTANCE_SETTING_PREFIXES) {
    try {
      writeInstanceSetting(prefix, instanceName, gameDir, null);
    } catch (error) {
      removed = false;
      console.warn('[instance] 清理实例启动设置失败:', error);
    }
  }
  return removed;
}

function getCachedJavaList(gameDir = localStorage.getItem('gameDir') || '') {
  try {
    const cached = JSON.parse(localStorage.getItem('javaSearchResults'));
    // 旧缓存只有路径，重新扫描才能确定其中受管 Java 属于哪个游戏目录。
    return cached?.gameDir === normalizeInstanceGameDir(gameDir) && Array.isArray(cached.javas)
      ? cached.javas : [];
  } catch {
    return [];
  }
}

function saveCachedJavaList(javas, gameDir = localStorage.getItem('gameDir') || '') {
  const directory = normalizeInstanceGameDir(gameDir);
  if (Array.isArray(javas) && directory === normalizeInstanceGameDir(localStorage.getItem('gameDir'))) {
    localStorage.setItem('javaSearchResults', JSON.stringify({ gameDir: directory, javas }));
  }
}

async function findInstalledJava(tauri, requiredMajor, gameDir, search) {
  if (search?.stopped) return null;
  const options = { gameDir, expectedMajor: requiredMajor };
  if (search) options.searchId = search.id;
  // 缓存只提供路径线索，版本、位数和信任状态以本次后端验证为准。
  const candidatePaths = new Set();
  for (const java of getCachedJavaList(gameDir)) {
    if (typeof java?.path !== 'string' || !java.path.trim()) continue;
    const cachedMajor = Number(java.major);
    if (cachedMajor === requiredMajor || !Number.isInteger(cachedMajor) || cachedMajor <= 0) {
      candidatePaths.add(java.path);
    }
  }
  if (candidatePaths.size) options.candidatePaths = [...candidatePaths];

  let matched = await tauri.core.invoke('find_automatic_java', options);
  if (search?.stopped) return null;
  if (matched === null && search?.beginDeepScan) {
    search.beginDeepScan();
    matched = await tauri.core.invoke('find_automatic_java', { ...options, deepScan: true });
  }
  if (search?.stopped || matched === null) return null;
  if (!matched || matched.requires_confirmation || Number(matched.major) !== requiredMajor
      || typeof matched.path !== 'string' || !matched.path.trim() || matched.is_64_bit !== true) {
    throw new Error('自动查找返回了未验证或不匹配的 Java');
  }
  try {
    saveCachedJavaList([matched, ...getCachedJavaList(gameDir).filter(java => java?.path && java.path !== matched.path)], gameDir);
    if (search && typeof CustomEvent === 'function') {
      document.dispatchEvent(new CustomEvent('oaoi:java-runtime-selected', { detail: { gameDir } }));
    }
  } catch (error) {
    console.warn('[java] 保存查找结果失败:', error);
  }
  return matched;
}

function ensureJavaDownloadModal() {
  let modal = document.getElementById('javaDownloadModal');
  if (modal) return modal;

  document.body.insertAdjacentHTML('beforeend', `
    <div class="modal-overlay hidden java-download-modal" id="javaDownloadModal" data-no-drag>
      <div class="java-download-card">
        <div class="java-download-header">
          <div>
            <div class="java-download-title" id="javaDownloadTitle">下载 Java</div>
            <div class="java-download-subtitle" id="javaDownloadSubtitle">准备中...</div>
          </div>
          <div class="java-download-actions">
            <div class="java-download-percent" id="javaDownloadPercent">0%</div>
            <button class="java-download-cancel" id="javaDownloadCancel" type="button" disabled>准备中</button>
          </div>
        </div>
        <div class="java-download-bar-wrap">
          <div class="java-download-bar" id="javaDownloadBar"></div>
        </div>
        <div class="java-download-detail" id="javaDownloadDetail">正在连接下载源...</div>
      </div>
    </div>
  `);
  modal = document.getElementById('javaDownloadModal');
  document.getElementById('javaDownloadCancel')?.addEventListener('click', async () => {
    const btn = document.getElementById('javaDownloadCancel');
    const detailEl = document.getElementById('javaDownloadDetail');
    const major = Number(modal?.dataset.major || 0);
    const task = activeJavaDownloadUiTask;
    if (!major || !task || task.major !== major || !task.cancelReady || task.settled || task.cancelRequested) return;
    // 先保存取消意图，桥接返回前到达的成功事件不能继续启动游戏。
    task.cancelRequested = true;
    task.onCancelStarted?.();
    if (btn) {
      btn.disabled = true;
      btn.textContent = '取消中';
    }
    if (detailEl) detailEl.textContent = '正在取消下载...';
    try {
      const tauri = await waitForTauri();
      if (task.settled || activeJavaDownloadUiTask !== task) return;
      const beforeStart = task.preparing === true;
      await tauri.core.invoke('cancel_java_download', { major, gameDir: task.gameDir, taskId: task.id, beforeStart });
      task.onCancelAccepted?.(beforeStart);
    } catch (err) {
      if (task.settled || activeJavaDownloadUiTask !== task) return;
      task.cancelRequested = false;
      if (task.committing || String(err || '').includes('正在提交')) {
        markJavaDownloadCommitting(task);
      } else {
        if (btn) {
          btn.disabled = false;
          btn.textContent = '取消';
        }
        if (detailEl) detailEl.textContent = `取消失败: ${err}`;
      }
      task.onCancelFailed?.();
    }
  });
  return modal;
}

function showJavaDownloadModal(major, gameDir) {
  if (javaDownloadModalTimer) {
    clearTimeout(javaDownloadModalTimer);
    javaDownloadModalTimer = null;
  }
  const modal = ensureJavaDownloadModal();
  const task = {
    id: createUiTaskId('java-download'),
    major,
    gameDir,
    cancelReady: false,
    cancelRequested: false,
    cancelAccepted: false,
    committing: false,
    settled: false,
  };
  activeJavaDownloadUiTask = task;
  modal.dataset.major = String(major);
  modal.classList.remove('hidden');
  document.getElementById('javaDownloadTitle').textContent = `下载 Java ${major}`;
  document.getElementById('javaDownloadSubtitle').textContent = '准备下载运行环境';
  document.getElementById('javaDownloadPercent').textContent = '0%';
  const bar = document.getElementById('javaDownloadBar');
  bar.style.width = '0%';
  bar.classList.remove('error');
  document.getElementById('javaDownloadDetail').textContent = '正在连接下载源...';
  const cancelBtn = document.getElementById('javaDownloadCancel');
  if (cancelBtn) {
    cancelBtn.disabled = true;
    cancelBtn.textContent = '准备中';
    cancelBtn.style.display = '';
  }
  return task;
}

function enableJavaDownloadCancel(task) {
  if (!task || task.settled || task.committing || task.cancelRequested || activeJavaDownloadUiTask?.id !== task.id) return;
  task.cancelReady = true;
  const cancelBtn = document.getElementById('javaDownloadCancel');
  if (cancelBtn) {
    cancelBtn.disabled = false;
    cancelBtn.textContent = '取消';
  }
}

function markJavaDownloadCommitting(task, detail) {
  task.committing = true;
  task.cancelReady = false;
  updateJavaDownloadModal({ stage: 'committing', major: task.major, detail });
}

function settleJavaDownloadUiTask(task) {
  if (!task) return;
  task.settled = true;
  task.cancelReady = false;
  task.onCancelStarted = null;
  task.onCancelAccepted = null;
  task.onCancelFailed = null;
  if (activeJavaDownloadUiTask?.id === task.id) activeJavaDownloadUiTask = null;
}

function updateJavaDownloadModal(payload) {
  const modal = ensureJavaDownloadModal();
  if (modal.classList.contains('hidden')) modal.classList.remove('hidden');

  const major = payload.major || '';
  const titleEl = document.getElementById('javaDownloadTitle');
  const subtitleEl = document.getElementById('javaDownloadSubtitle');
  const percentEl = document.getElementById('javaDownloadPercent');
  const barEl = document.getElementById('javaDownloadBar');
  const detailEl = document.getElementById('javaDownloadDetail');

  if (payload.stage === 'committing') {
    if (subtitleEl) subtitleEl.textContent = '正在收尾';
    if (detailEl) detailEl.textContent = payload.detail || '正在提交运行环境，请等待任务完成';
    const cancelBtn = document.getElementById('javaDownloadCancel');
    if (cancelBtn) {
      cancelBtn.disabled = true;
      cancelBtn.textContent = '收尾中';
    }
    return;
  }

  if (titleEl) titleEl.textContent = `下载 Java ${major}`;

  if (payload.stage === 'waiting') {
    if (subtitleEl) subtitleEl.textContent = '等待共用的 Java 安装任务';
    if (detailEl) detailEl.textContent = payload.detail;
    return;
  }

  if (payload.stage === 'extracting') {
    if (subtitleEl) subtitleEl.textContent = '正在解压';
    if (percentEl) percentEl.textContent = '100%';
    if (barEl) barEl.style.width = '100%';
    if (detailEl) detailEl.textContent = payload.detail || '下载完成，正在解压 Java 文件...';
    return;
  }

  if (payload.stage === 'done') {
    if (subtitleEl) subtitleEl.textContent = '安装完成';
    if (percentEl) percentEl.textContent = '100%';
    if (barEl) barEl.style.width = '100%';
    if (detailEl) detailEl.textContent = 'Java 已安装完成，准备启动游戏。';
    return;
  }

  const downloaded = Number(payload.downloaded || 0);
  const total = Number(payload.total || 0);
  const source = payload.source ? `${payload.source}源` : '下载源';
  if (subtitleEl) subtitleEl.textContent = `正在从${source}下载`;

  if (downloaded > 0 && total > 0) {
    const percent = Math.min(100, Math.round(downloaded / total * 100));
    if (percentEl) percentEl.textContent = `${percent}%`;
    if (barEl) barEl.style.width = `${percent}%`;
    if (detailEl) detailEl.textContent = `${formatFileSize(downloaded)} / ${formatFileSize(total)}`;
  } else if (downloaded > 0) {
    if (percentEl) percentEl.textContent = '--';
    if (barEl) barEl.style.width = '12%';
    if (detailEl) detailEl.textContent = `已下载 ${formatFileSize(downloaded)}`;
  } else if (detailEl && payload.detail) {
    detailEl.textContent = String(payload.detail);
  }
}

function finishJavaDownloadModal(success, message, cancelled = false) {
  const modal = ensureJavaDownloadModal();
  modal.classList.remove('hidden');
  document.getElementById('javaDownloadSubtitle').textContent = success ? '安装完成' : (cancelled ? '已取消' : '下载失败');
  document.getElementById('javaDownloadPercent').textContent = success ? '100%' : (cancelled ? '已取消' : '失败');
  const bar = document.getElementById('javaDownloadBar');
  if (!cancelled) bar.style.width = '100%';
  bar.classList.toggle('error', !success && !cancelled);
  document.getElementById('javaDownloadDetail').textContent = message;
  const cancelBtn = document.getElementById('javaDownloadCancel');
  if (cancelBtn) cancelBtn.style.display = 'none';

  javaDownloadModalTimer = setTimeout(() => {
    modal.classList.add('hidden');
    document.getElementById('javaDownloadBar')?.classList.remove('error');
  }, success ? 900 : 3500);
}

function ensureLaunchRepairModal() {
  let modal = document.getElementById('launchRepairModal');
  if (modal) return modal;

  document.body.insertAdjacentHTML('beforeend', `
    <div class="modal-overlay hidden java-download-modal" id="launchRepairModal" data-no-drag>
      <div class="java-download-card">
        <div class="java-download-header">
          <div>
            <div class="java-download-title" id="launchRepairTitle">正在修复缺失文件</div>
            <div class="java-download-subtitle" id="launchRepairSubtitle">准备检查文件...</div>
          </div>
          <div class="java-download-actions">
            <div class="java-download-percent" id="launchRepairPercent">0%</div>
            <button class="java-download-cancel" id="launchRepairCancel" type="button" hidden>取消检查</button>
          </div>
        </div>
        <div class="java-download-bar-wrap">
          <div class="java-download-bar" id="launchRepairBar"></div>
        </div>
        <div class="java-download-detail" id="launchRepairDetail">正在检查缺失文件...</div>
      </div>
    </div>
  `);
  return document.getElementById('launchRepairModal');
}

function updateLaunchRepairModal(version, payload, launchTask, onCancel) {
  if (launchRepairModalTimer !== null) {
    clearTimeout(launchRepairModalTimer);
    launchRepairModalTimer = null;
  }
  const modal = ensureLaunchRepairModal();
  modal.classList.remove('hidden');
  const stage = payload.stage || 'repair';
  const label = stage === 'assets-preflight' ? '预检资源路径' : (STAGE_LABELS[stage] || stage);
  const current = Number(payload.current || 0);
  const total = Number(payload.total || 0);
  const titleEl = document.getElementById('launchRepairTitle');
  const subtitleEl = document.getElementById('launchRepairSubtitle');
  const percentEl = document.getElementById('launchRepairPercent');
  const barEl = document.getElementById('launchRepairBar');
  const detailEl = document.getElementById('launchRepairDetail');

  if (titleEl) titleEl.textContent = launchTask?.fullRepair ? '正在完整修复游戏文件' : '正在修复游戏文件';
  if (subtitleEl) subtitleEl.textContent = version || '当前版本';
  if (barEl) barEl.classList.remove('error');

  if (total > 0) {
    const percent = Math.min(100, Math.round((current / Math.max(total, 1)) * 100));
    if (percentEl) percentEl.textContent = `${percent}%`;
    if (barEl) barEl.style.width = `${percent}%`;
    if (detailEl) detailEl.textContent = `${label} ${formatStageProgress(current, total, stage)}`;
  } else {
    if (percentEl) percentEl.textContent = '--';
    if (barEl) barEl.style.width = '12%';
    if (detailEl) detailEl.textContent = String(payload.detail || label);
  }

  const cancelBtn = document.getElementById('launchRepairCancel');
  if (!cancelBtn) return;
  cancelBtn.hidden = !onCancel;
  cancelBtn.disabled = !!launchTask?.repairCancelRequested;
  cancelBtn.textContent = cancelBtn.disabled ? '正在取消...' : '取消检查';
  cancelBtn.onclick = onCancel || null;
}

function finishLaunchRepairModal(success, message, cancelled = false) {
  const modal = document.getElementById('launchRepairModal');
  if (!modal || modal.classList.contains('hidden')) return;
  const subtitleEl = document.getElementById('launchRepairSubtitle');
  const percentEl = document.getElementById('launchRepairPercent');
  const barEl = document.getElementById('launchRepairBar');
  const detailEl = document.getElementById('launchRepairDetail');
  const cancelBtn = document.getElementById('launchRepairCancel');
  if (cancelBtn) {
    cancelBtn.hidden = true;
    cancelBtn.onclick = null;
  }
  if (subtitleEl) subtitleEl.textContent = cancelled ? '已取消' : (success ? '检查完成' : '检查失败');
  if (percentEl) percentEl.textContent = cancelled ? '--' : (success ? '100%' : '失败');
  if (barEl) {
    barEl.style.width = cancelled ? '0%' : '100%';
    barEl.classList.toggle('error', !success && !cancelled);
  }
  if (detailEl) detailEl.textContent = message || (success ? '文件检查完成，正在启动游戏。' : '启动前修复失败。');
  if (launchRepairModalTimer !== null) clearTimeout(launchRepairModalTimer);
  launchRepairModalTimer = setTimeout(() => {
    launchRepairModalTimer = null;
    modal.classList.add('hidden');
    document.getElementById('launchRepairBar')?.classList.remove('error');
  }, success || cancelled ? 700 : 3500);
}

function parseMemoryMb(value) {
  const memory = parseInt(value, 10);
  return Number.isFinite(memory) && memory > 0 ? memory : null;
}

function estimateMemoryByModCount(modCount) {
  const count = parseInt(modCount, 10) || 0;
  if (count === 0) return 2048;
  if (count <= 50) return 4096;
  if (count <= 150) return 6144;
  if (count <= 250) return 8192;
  return 10240;
}

function getInstanceAutoMemory(instance) {
  if (!instance) return null;
  const packMemory = parseMemoryMb(instance.packRecommendedMemory);
  if (packMemory) {
    return { memory: packMemory, source: '整合包内部' };
  }

  const estimatedMemory = parseMemoryMb(instance.estimatedMemory) || estimateMemoryByModCount(instance.modCount);
  if (estimatedMemory) {
    return { memory: estimatedMemory, source: '按 Mod 数估算' };
  }
  return null;
}

async function getSafeAutoMemory(instance, fallbackMemory) {
  const recommendation = getInstanceAutoMemory(instance);
  const tauri = await waitForTauri();
  const totalMemory = Math.floor(Number(await tauri.core.invoke('get_system_memory')));
  if (!Number.isFinite(totalMemory) || totalMemory < 512) {
    throw new Error('无法读取当前物理内存，请检查内存设置后重试');
  }
  const reservedMemory = Math.max(1024, Math.floor(totalMemory / 4));
  const limit = Math.max(512, totalMemory - reservedMemory);
  const requested = recommendation?.memory || parseMemoryMb(fallbackMemory) || 2048;
  return { memory: Math.min(Math.max(512, requested), limit), source: recommendation?.source || '全局备用值' };
}

function sanitizeCrashLog(value, maxLength = 60000, { keepTail = false } = {}) {
  let text = String(value || '').replace(/\r\n?/g, '\n');
  // 同时处理普通日志、JSON 和带引号的启动参数，避免凭据随崩溃日志发送。
  text = text
    .replace(/((?:authorization|proxy-authorization|x-api-key|api-key)["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\\r\n])*"|'(?:\\.|[^'\\\r\n])*'|(?:Bearer|Basic)\s+[^\s"'<>]+|[^\s"'<>]+)/gi, '$1[已脱敏]')
    .replace(/((?:access[_-]?token|refresh[_-]?token|client[_-]?token|auth[_-]?session|session)["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\\r\n])*"|'(?:\\.|[^'\\\r\n])*'|[^\s"'<>]+)/gi, '$1[已脱敏]')
    .replace(/(--(?:accessToken|refreshToken|clientToken|authSession|session)(?:["']?\s*,[ \t]*|[ \t]+|=))(?:"(?:\\.|[^"\\\r\n])*"|'(?:\\.|[^'\\\r\n])*'|[^\s,"'<>\]]+)/gi, '$1[已脱敏]')
    .replace(/\bBearer\s+[A-Za-z0-9._~+\/-]+=*/gi, 'Bearer [已脱敏]')
    .replace(/\btoken:[^\s:]+(?::[^\s]*)?/gi, 'token:[已脱敏]')
    // 原版连接日志用逗号分隔主机和端口，域名没有 URL 或字段名作为前缀。
    .replace(/(\bConnecting to[ \t]+)[^\s,"'<>]+(?:,[ \t]*\d{1,5}\b)?/gi, '$1[服务器地址]')
    .replace(/\bhttps?:\/\/[^\s<>'"]+/gi, '[URL]')
    // 用浏览器的 IPv6 解析校验候选地址，保留日志里的时间戳。
    .replace(/\[([a-f0-9:.]{2,45})(?:%[\w.-]+)?\](?::\d{1,5})?|(?<![\w:])([a-f0-9:.]{0,43}:[a-f0-9:.]{1,44})(?:%[\w.-]+)?(?![\w:])/gi,
      (match, bracketed, bare) => {
        const address = bracketed || bare.replace(/\.+$/, '');
        try {
          new URL(`http://[${address}]/`);
          return '[服务器地址]' + (bare ? bare.slice(address.length) : '');
        } catch {
          return match;
        }
      })
    .replace(/\b(?:\d{1,3}\.){3}\d{1,3}(?::\d{1,5})?\b/g, '[服务器地址]')
    .replace(/((?:server(?:Address|Ip|Port)?|host(?:name)?|address)\s*[:=]\s*)([^\s"'<>]+)/gi, '$1[服务器地址]')
    .replace(/\b(?:[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}|[0-9a-f]{32})\b/gi, '[UUID]')
    // 双引号可确定 Windows 路径边界，未引用路径中的空格和撇号不能当作边界。
    .replace(/"(?:[A-Za-z]:[\\/]+|\\\\)[^\r\n"]*"/g, '"[本地路径]"')
    .replace(/\b[A-Za-z]:[\\/]+Users[\\/]+[^\r\n"<>]+/gi, '[用户路径]')
    .replace(/(?<![A-Za-z0-9])(?:[A-Za-z]:[\\/]|\\\\)[^\r\n"<>]+/g, '[本地路径]');
  // 崩溃报告把摘要放在开头，运行日志需要保留退出前的内容。
  if (text.length > maxLength) {
    text = keepTail
      ? `[日志已截断]\n${text.slice(text.length - maxLength).replace(/^[\uDC00-\uDFFF]/, '')}`
      : `${text.slice(0, maxLength).replace(/[\uD800-\uDBFF]$/, '')}\n[日志已截断]`;
  }
  return text;
}

function showCrashModal(version, content, loading = false, isLocal = false, onDismiss = null) {
  const modal = document.getElementById('crashModal');
  const body = document.getElementById('crashModalBody');
  const ver = document.getElementById('crashModalVersion');
  const closeBtn = document.getElementById('crashModalClose');
  const titleEl = modal ? modal.querySelector('.crash-modal-title') : null;
  if (!modal || !body || !ver || !closeBtn) return;
  if (titleEl) titleEl.textContent = isLocal ? '本地崩溃检测' : 'AI 崩溃分析';
  ver.textContent = loading
    ? `${version} · AI 分析中...`
    : isLocal ? `${version} · 本地检测` : `${version} · 退出码异常`;
  let html = escapeHtml(String(content || ''))
    .replace(/\*\*(.+?)\*\*/g, '<strong>$1</strong>')
    .replace(/`([^`]+)`/g, '<code>$1</code>')
    .replace(/^### (.+)$/gm, '<h4>$1</h4>')
    .replace(/^## (.+)$/gm, '<h4>$1</h4>')
    .replace(/^\d+\.\s*(.+)$/gm, '<h4>$1</h4>')
    .replace(/^[\-\*]\s+(.+)$/gm, '<li>$1</li>')
    .replace(/\n{2,}/g, '<br>')
    .replace(/\n/g, '<br>');
  html = html.replace(/(<li>.*?<\/li>)(?:<br>)*(<li>)/g, '$1$2');
  html = html.replace(/((?:<li>.*?<\/li>)+)/g, '<ul>$1</ul>');
  if (loading) {
    html += '<div style="margin-top:16px;text-align:center"><div class="crash-loading-dot"></div></div>';
  }
  if (isLocal) {
    html += '<div style="margin-top:12px;padding:8px 12px;background:var(--theme-accent-soft, rgba(232,69,116,0.06));border-radius:8px;font-size:11px;color:var(--pink-700, #be185d);">💡 当前为本地检测，前往 <strong>设置 → AI 崩溃分析</strong> 配置 API 可获得更精准的分析结果。</div>';
  }
  body.innerHTML = html;
  const dismiss = () => {
    if (!modal.open) return;
    onDismiss?.();
    modal.close();
  };
  modal.onclick = event => {
    if (event.target === modal) dismiss();
  };
  modal.oncancel = event => {
    event.preventDefault();
    dismiss();
  };
  modal.onkeydown = event => {
    if (event.key === 'Escape') event.stopPropagation();
    if (event.key !== 'Tab') return;
    // 原生对话框走出首尾时可能将焦点交给窗口，循环焦点使正文始终可用键盘滚动。
    const boundary = event.shiftKey ? body : closeBtn;
    if (document.activeElement !== boundary) return;
    event.preventDefault();
    const target = event.shiftKey ? closeBtn : body;
    target.focus();
  };
  closeBtn.textContent = loading ? '取消分析' : '我知道了';
  closeBtn.onclick = dismiss;
  openAppModal(modal);
}

async function handleGameCrash(payload) {
  const { version, launch_task_id, exit_code, diagnosis, log_tail, crash_report } = payload || {};
  if (launch_task_id) {
    // 窗口前的结构化错误与运行时事件共用任务编号，重复通知不重开分析。
    if (reportedLaunchCrashes.has(launch_task_id)) return;
    reportedLaunchCrashes.add(launch_task_id);
    if (reportedLaunchCrashes.size > 128) reportedLaunchCrashes.delete(reportedLaunchCrashes.values().next().value);
  }
  console.log(`[CRASH DEBUG] 游戏崩溃: ${version}, 退出码: ${exit_code}, diagnosis长度: ${(diagnosis || '').length}`);

  const crashTaskId = ++crashAnalysisSeq;
  if (activeCrashAnalysisTask?.controller) activeCrashAnalysisTask.controller.abort();
  activeCrashAnalysisTask = null;

  const btn = document.getElementById('launchBtn');
  if (launch_task_id && activeLaunchTask?.id === launch_task_id) {
    if (btn) resetLaunchBtn(btn);
    finishLaunchRepairModal(false, String(diagnosis || '游戏异常退出').split('\n')[0]);
    isLaunching = false;
    activeLaunchTask = null;
  }

  const aiKey = localStorage.getItem('ai_api_key') || '';
  const aiUrl = localStorage.getItem('ai_api_url') || '';
  const aiModel = localStorage.getItem('ai_model') || '';
  const aiEnabled = localStorage.getItem('ai_enabled') !== 'false';

  if (aiKey && aiUrl && aiEnabled) {
    const logForAi = [
      crash_report ? `=== Crash Report ===\n${sanitizeCrashLog(crash_report)}` : '',
      log_tail ? `=== Game Log (last 150 lines) ===\n${sanitizeCrashLog(log_tail, 60000, { keepTail: true })}` : '',
    ].filter(Boolean).join('\n\n');

    if (!logForAi) {
      if (crashTaskId === crashAnalysisSeq) showCrashModal(version, diagnosis);
      return;
    }

    const aiAbort = new AbortController();
    activeCrashAnalysisTask = { id: crashTaskId, controller: aiAbort };
    const dismissAnalysis = () => {
      aiAbort.abort();
      if (activeCrashAnalysisTask?.id === crashTaskId) {
        activeCrashAnalysisTask = null;
      }
    };
    showCrashModal(
      version,
      '⏳ **AI 正在分析崩溃日志，请稍候...**\n\n这可能需要几秒钟时间。',
      true,
      false,
      dismissAnalysis
    );

    try {
      // version 是实例名；Java 提示复用真实版本边界的映射，不能直接解析自定义名称。
      const aiResult = await callAiApi(aiKey, aiUrl, aiModel,
        `你是 Minecraft 崩溃分析助手。请参考启动器的 Java 推荐规则：\n` +
        `- Minecraft 26.x 及以上使用 Java ${getRequiredJavaMajor('26.1')}\n` +
        `- Minecraft 1.20.5~1.21.x 使用 Java ${getRequiredJavaMajor('1.20.5')}\n` +
        `- Minecraft 1.17~1.20.4 使用 Java ${getRequiredJavaMajor('1.17')}\n` +
        `- Minecraft 1.7.10~1.16.x 使用 Java ${getRequiredJavaMajor('1.7.10')}\n` +
        `- Minecraft 1.7.10 以前按启动器兼容策略使用 Java ${getRequiredJavaMajor('1.7.9')}\n\n` +
        `实例“${version}”崩溃了，退出码: ${exit_code}。实例名称可能是自定义名称，请根据日志确认实际 Minecraft 版本，分析原因并给出解决方案：\n\n${logForAi}`,
        aiAbort.signal
      );
      if (!aiAbort.signal.aborted && crashTaskId === crashAnalysisSeq) {
        showCrashModal(version, aiResult || diagnosis);
      }
    } catch (e) {
      if (aiAbort.signal.aborted || crashTaskId !== crashAnalysisSeq) return;
      console.warn('AI 分析失败，降级到本地分析:', e);
      const errorMessage = typeof e === 'string' ? e : (e?.message || String(e));
      showCrashModal(version, `${diagnosis}\n\n**AI 分析失败:** ${errorMessage}`);
    } finally {
      if (activeCrashAnalysisTask?.id === crashTaskId) activeCrashAnalysisTask = null;
    }
  } else {
    if (crashTaskId === crashAnalysisSeq) {
      showCrashModal(version, diagnosis || `Minecraft ${version} 异常退出，退出码: ${exit_code}`, false, true);
    }
  }
}

async function initGameLifecycleListeners() {
  const crashEventUnlisteners = [];
  try {
    const tauri = await waitForTauri();
    crashEventUnlisteners.push(await tauri.event.listen('game-crashed', event => handleGameCrash(event.payload)));
    crashEventUnlisteners.push(await tauri.event.listen('game-exited', async (event) => {
      const launchTaskId = event.payload?.launch_task_id;
      if (!activeLaunchTask || activeLaunchTask.id !== launchTaskId) return;
      const btn = document.getElementById('launchBtn');
      if (btn) resetLaunchBtn(btn);
      isLaunching = false;
      activeLaunchTask = null;
    }));
  } catch (error) {
    // 注册到一半失败时撤回已经注册的事件，并把原失败交给启动健康检查。
    const cleanup = await Promise.allSettled(crashEventUnlisteners.map(async unlisten => unlisten()));
    for (const result of cleanup) {
      if (result.status === 'rejected') console.warn('[crash] 清理监听器失败:', result.reason);
    }
    throw error;
  }
}

function resetLaunchBtn(btn) {
  btn.style.pointerEvents = '';
  btn.style.background = '';
  btn.innerHTML = `<span>启动游戏</span>`;
}

function getSelectedInstanceName() {
  const sel = document.getElementById('versionSelector');
  // 选项来自实际目录名，全角空白也是名称的一部分。
  return sel?.value || '';
}

function updateOpenInstanceButton() {
  const btn = document.getElementById('openSelectedInstanceBtn');
  if (!btn) return;
  btn.disabled = !getSelectedInstanceName();
}

function initOpenSelectedInstanceButton() {
  const btn = document.getElementById('openSelectedInstanceBtn');
  if (!btn || btn.dataset.bound === '1') return;
  btn.dataset.bound = '1';
  btn.addEventListener('click', () => {
    const selectedVersion = getSelectedInstanceName();
    if (!selectedVersion) {
      showToast('先选一个版本，再打开设置', 'warn');
      return;
    }
    if (typeof showInstanceDetail === 'function') {
      showInstanceDetail(selectedVersion);
    }
  });
  updateOpenInstanceButton();
}

async function loadInstalledVersions({ fresh = false } = {}) {
  const requestSeq = ++installedVersionsRequestSeq;
  const sel = document.getElementById('versionSelector');
  const installedList = document.getElementById('installedList');
  const installedCount = document.getElementById('installedCount');
  const gameDir = localStorage.getItem('gameDir') || '';
  if (typeof loadInterruptedInstances === 'function') loadInterruptedInstances();
  if (typeof loadRetiredInstances === 'function') loadRetiredInstances();

  if (instancesCacheGameDir !== gameDir) {
    instancesCache = [];
    instancesCacheGameDir = '';
    if (sel) sel.innerHTML = '<option value="">-- 选择版本 --</option>';
    syncVersionDropdown([], '');
    if (installedList) installedList.innerHTML = '<div class="installed-empty">正在读取当前目录...</div>';
    if (installedCount) installedCount.textContent = '0';
  }
  try {
    const tauri = await waitForTauri();
    if (!gameDir) {
      instancesCache = [];
      instancesCacheGameDir = '';
      if (installedList) installedList.innerHTML = '<div class="installed-empty">请先在设置页选择游戏目录</div>';
      if (installedCount) installedCount.textContent = '0';
      return;
    }
    await ensureInstanceGameDirIdentity(gameDir);
    if ((localStorage.getItem('gameDir') || '') !== gameDir) return;
    const entries = await requestInstalledVersions(tauri, gameDir, fresh);
    if (requestSeq !== installedVersionsRequestSeq) return;
    if ((localStorage.getItem('gameDir') || '') !== gameDir) return;
    // 损坏实例仍可在下载页处理，启动与 Java 推荐只使用可读取的实例。
    const instances = entries.filter(version => !version.config_issue);
    instancesCache = instances;
    instancesCacheGameDir = gameDir;

    if (sel) {
      const prev = sel.value;
      sel.innerHTML = '<option value="">-- 选择版本 --</option>';
      instances.forEach(v => {
        const opt = document.createElement('option');
        opt.value = opt.textContent = v.name;
        opt.dataset.instanceIdentity = v.instanceIdentity || '';
        sel.appendChild(opt);
      });
      const saved = localStorage.getItem('selectedVersion');
      if (saved && instances.find(v => v.name === saved)) sel.value = saved;
      else if (prev && instances.find(v => v.name === prev)) sel.value = prev;

      syncVersionDropdown(instances, sel.value);
    }

    document.dispatchEvent(new CustomEvent('oaoi:instances-loaded', {
      detail: { gameDir },
    }));

    if (installedList) {
      if (installedCount) installedCount.textContent = entries.length;
      if (entries.length === 0) {
        installedList.innerHTML = '<div class="installed-empty">暂无已安装版本，请在下方下载</div>';
      } else {
        installedList.innerHTML = entries.map(v => {
          const name = escapeHtml(v.name || '');
          const mcVersion = escapeHtml(v.mc_version || '');
          const rawLoader = v.loader_type || 'vanilla';
          const loader = rawLoader !== 'vanilla' ? `| ${escapeHtml(rawLoader)}` : '';
          const description = v.config_issue
            ? '配置损坏 · 查看原因'
            : `MC ${mcVersion} <span style="text-transform:capitalize;">${loader}</span>`;
          const actionLabel = v.config_issue ? '保留并移出损坏实例' : '删除此版本';
          return `
            <div class="installed-card" data-ver="${name}">
              <button type="button" class="installed-detail-btn" aria-label="${v.config_issue ? '查看配置问题' : '打开实例详情'} ${name}">
                <span class="ver-name">${name}</span>
                <span class="installed-detail-issue">${description}</span>
              </button>
              <button type="button" class="ver-delete" title="${actionLabel}" aria-label="${actionLabel} ${name}" data-ver="${name}">${v.config_issue ? '移出' : '🗑️'}</button>
            </div>
          `;
        }).join('');
        installedList.querySelectorAll('.ver-delete').forEach(btn => {
          btn.addEventListener('click', async (e) => {
            e.stopPropagation();
            const ver = btn.dataset.ver;
            const instance = entries.find(entry => entry.name === ver);
            const expectedInstanceIdentity = instance?.instanceIdentity;
            if (!expectedInstanceIdentity) {
              showToast('无法确认实例身份，请刷新实例列表后重试', 'warn');
              return;
            }
            const damaged = Boolean(instance.config_issue);
            const confirmed = damaged
              ? await showConfirm(`将“${ver}”移出已安装列表？存档和 Mod 都会保留，可从“实例保留与清理”还原。`, {
                title: '保留损坏实例',
                confirmText: '保留并移出',
              })
              : await showConfirm(`确定删除版本 ${ver} 吗？`, { title: '删除确认', kind: 'danger' });
            if (!confirmed || (localStorage.getItem('gameDir') || '') !== gameDir) return;
            try {
              const tauri = await waitForTauri();
              await ensureInstanceGameDirIdentity(gameDir);
              if ((localStorage.getItem('gameDir') || '') !== gameDir) return;
              const command = damaged ? 'isolate_damaged_instance' : 'delete_version';
              const result = await tauri.core.invoke(command, { gameDir, name: ver, expectedInstanceIdentity });
              if (damaged) {
                loadInstalledVersions({ fresh: true });
                await showAlert(result.state_warning || `“${ver}”已移出，全部实例文件保存在以下路径。`, {
                  title: '实例已保留',
                  copyableText: result.retained_path,
                });
                return;
              }
              removeInstanceSettings(ver, gameDir);
              loadInstalledVersions({ fresh: true });
              if (result?.cleanup_warning) {
                showAlert(result.cleanup_warning, {
                  title: '实例清理未完成',
                  kind: 'warning',
                  copyableText: result.cleanup_path ?? '',
                });
              }
            } catch (err) {
              showToast((damaged ? '移出失败: ' : '删除失败: ') + err, 'error');
            }
          });
        });
        installedList.querySelectorAll('.installed-card').forEach(card => {
          card.style.cursor = 'pointer';
          card.addEventListener('click', async () => {
            const ver = card.dataset.ver;
            const instance = entries.find(version => version.name === ver);
            const issue = instance?.config_issue;
            if (issue) {
              const open = await showConfirm(issue.message || issue.path, {
                title: '实例配置损坏',
                confirmText: '打开实例目录',
                cancelText: '关闭',
              });
              if (open) {
                try {
                  await tauri.core.invoke('open_folder', {
                    gameDir, name: ver, subDir: '', expectedInstanceIdentity: instance.instanceIdentity || null,
                  });
                } catch (error) {
                  showToast('打开实例目录失败: ' + error, 'error');
                }
              }
              return;
            }
            if (ver && typeof showInstanceDetail === 'function') {
              showInstanceDetail(ver);
            }
          });
        });
      }
    }
  } catch (e) {
    if (requestSeq !== installedVersionsRequestSeq) return;
    if ((localStorage.getItem('gameDir') || '') !== gameDir) return;
    instancesCache = [];
    instancesCacheGameDir = gameDir;
    if (sel) sel.innerHTML = '<option value="">-- 选择版本 --</option>';
    syncVersionDropdown([], '');
    if (installedList) {
      installedList.innerHTML = '<div class="installed-empty">版本读取失败，请检查游戏目录是否存在或具有访问权限</div>';
    }
    if (installedCount) installedCount.textContent = '0';
    console.warn('加载版本列表失败:', e);
  }
}

async function refreshInstanceForLaunch(gameDir, selectedVersion, expectedInstanceIdentity) {
  // 刷新失败时只回退到调用开始时同目录的快照，避免读取切换目录后的缓存。
  const cachedEntries = instancesCacheGameDir === gameDir ? instancesCache : null;
  const cachedInstance = cachedEntries?.find(i => i.name === selectedVersion);
  const fallbackInstance = cachedInstance && cachedInstance.instanceIdentity === expectedInstanceIdentity
    ? { ...cachedInstance } : null;
  if (!gameDir || !selectedVersion) {
    return fallbackInstance;
  }
  let entries;
  try {
    const tauri = await waitForTauri();
    entries = await tauri.core.invoke('list_installed_versions', {
      gameDir, includeDamaged: true, versionName: selectedVersion,
    });
    if (!Array.isArray(entries)) throw new Error('版本列表返回格式无效');
  } catch (err) {
    console.warn('[launch] 启动前刷新实例信息失败，使用页面缓存:', err);
    return fallbackInstance;
  }

  const instance = entries.find(version => version.name === selectedVersion);
  // 单实例查询只更新原列表中的这一项，并避开读取期间发布的新列表。
  if (cachedInstance && instancesCache === cachedEntries && instancesCacheGameDir === gameDir
      && (localStorage.getItem('gameDir') || '') === gameDir) {
    if (instance && !instance.config_issue) {
      instancesCache = instancesCache.map(entry => entry === cachedInstance ? instance : entry);
    } else {
      instancesCache = instancesCache.filter(entry => entry !== cachedInstance);
    }
  }
  // 扫描已确认缺失或损坏时，应立即终止启动，不能再使用旧实例缓存。
  if (!instance) throw new Error(`已安装实例「${selectedVersion}」已不存在，请重新选择版本`);
  if (instance.config_issue) {
    throw new Error(instance.config_issue.message || instance.config_issue.path || `实例「${selectedVersion}」配置损坏`);
  }
  if (instance.instanceIdentity !== expectedInstanceIdentity) {
    throw new Error('所选实例已被同名目录替换，请刷新列表后重新选择');
  }
  return { ...instance };
}

function initLaunchButton() {
  const btn = document.getElementById('launchBtn');
  const sel = document.getElementById('versionSelector');
  if (!btn) return;

  if (sel) sel.addEventListener('change', () => {
    if (sel.value) localStorage.setItem('selectedVersion', sel.value);
    else localStorage.removeItem('selectedVersion');
    updateOpenInstanceButton();
  });
  initOpenSelectedInstanceButton();

  loadInstalledVersions();

  let cancelJavaSearch = null;
  let cancelFileCheck = null;
  const runLaunch = async (targetVersion, detailIdentity, fullRepair) => {
    const clock = globalThis.performance ?? Date;
    const launchStartedAt = clock.now();
    const gameDir = localStorage.getItem('gameDir');
    let memAlloc = parseInt(localStorage.getItem('memAlloc') || '4096');
    const memoryMode = localStorage.getItem('memoryMode') || 'manual';
    const selectedVersion = targetVersion || (sel ? sel.value : '');
    const expectedInstanceIdentity = detailIdentity ?? sel?.selectedOptions?.[0]?.dataset?.instanceIdentity;
    const loginMode = localStorage.getItem('loginMode') || 'offline';
    const selectedAccountUuid = readActiveMsAccount()?.uuid || null;
    const readLaunchAccount = () => {
      const account = readActiveMsAccount();
      if ((account?.uuid || null) !== selectedAccountUuid
          || (localStorage.getItem('loginMode') || 'offline') !== loginMode) {
        throw new Error('启动所选账号或登录模式已改变，请重新启动游戏。');
      }
      return account;
    };

    if (loginMode !== 'online' && typeof getOfflineAccess === 'function') {
      const offlineAccess = await getOfflineAccess({
        expectedAccountUuid: selectedAccountUuid, waitForAccountRefresh: true, retryAccountRefresh: true,
      });
      readLaunchAccount();
      if (offlineAccess.status !== 'account_changed') void refreshOfflineModeAvailability(offlineAccess);
      if (offlineAccess.status !== 'allowed') {
        showToast(offlineAccessMessage(offlineAccess), 'warn', 9000);
        isLaunching = false;
        return;
      }
    }

    // 实例单独设置优先；全局选择自动时，才使用整合包推荐内存。
    let launchInstance = null;
    let gameDirIdentity = '';
    if (selectedVersion && gameDir) {
      try {
        gameDirIdentity = await ensureInstanceGameDirIdentity(gameDir);
      } catch (error) {
        showToast(`读取实例设置失败：${error?.message || error}`, 'error');
        isLaunching = false;
        return;
      }
      if (!expectedInstanceIdentity) throw new Error('无法确认所选实例，请刷新列表后重新选择');
      launchInstance = await refreshInstanceForLaunch(gameDir, selectedVersion, expectedInstanceIdentity);
      migrateInstanceSettings(selectedVersion, gameDir);
      const instMemOverride = readInstanceSetting('mem', selectedVersion, gameDir);
      if (instMemOverride) {
        memAlloc = parseInt(instMemOverride) || memAlloc;
        console.log(`[launch] 使用版本内存: ${memAlloc}MB`);
      } else if (memoryMode === 'auto') {
        try {
          const autoMemory = await getSafeAutoMemory(launchInstance, memAlloc);
          memAlloc = autoMemory.memory;
          console.log(`[launch] 使用自动内存(${autoMemory.source}): ${memAlloc}MB`);
        } catch (error) {
          showToast(`自动内存计算失败：${error?.message || error}`, 'error');
          isLaunching = false;
          return;
        }
      } else {
        console.log(`[launch] 使用全局手动内存: ${memAlloc}MB`);
      }
    }
    const onlineLaunch = loginMode === 'online';
    // 旧账号可能只保存了刷新凭据，Java 准备完成后仍可尝试补齐访问令牌。
    const currentAccount = onlineLaunch ? readLaunchAccount() : null;
    if (onlineLaunch && (!currentAccount?.uuid
        || (!currentAccount.refresh_token && (!currentAccount.access_token || !currentAccount.name)))) {
      showToast('正版模式下未找到登录信息，请先在设置页进行微软登录', 'warn');
      isLaunching = false;
      return;
    }
    const offlinePlayerName = onlineLaunch ? null : (localStorage.getItem('playerName') || '').trim();

    if (!selectedVersion) { showToast('请先选择一个已安装的版本', 'warn'); isLaunching = false; return; }
    if (!gameDir) { showToast('请先在设置页选择游戏目录', 'warn'); isLaunching = false; return; }
    if (!onlineLaunch && !offlinePlayerName) { showToast('请先在设置页输入玩家名称或微软登录', 'warn'); isLaunching = false; return; }
    if (!onlineLaunch && offlinePlayerName.length > 16) {
      showToast('离线玩家名最多 16 个字符，请在设置页修改', 'warn');
      isLaunching = false;
      return;
    }

    readLaunchAccount();
    const javaSelection = resolveInstanceJavaSelection(selectedVersion, gameDir, launchInstance?.mc_version, launchInstance?.java_major);
    const javaStartedAt = clock.now();
    let javaPath;

    if (javaSelection.mode === 'auto') {
      const requiredMajor = javaSelection.requiredMajor;
      let javaDownloadCancelled = false;

      btn.style.pointerEvents = 'none';
      btn.innerHTML = `<span>查找 Java ${requiredMajor}...</span>`;
      btn.style.background = 'linear-gradient(135deg, #f59e0b 0%, #d97706 100%)';

      try {
        const tauri = await waitForTauri();

        let watchdog;
        const search = {
          id: createUiTaskId('java-auto-search'),
          stopped: false,
          beginDeepScan() {
            // 全盘枚举仍可取消，快查的时限不能中断全盘查找。
            clearTimeout(watchdog);
            watchdog = null;
            btn.innerHTML = `<span>查找本机 Java ${requiredMajor} · 取消</span>`;
          },
        };
        const interrupted = new Promise((_, reject) => {
          const stop = error => {
            if (search.stopped) return;
            search.stopped = true;
            // 先退出本次启动，IPC 取消结果和迟到的探测结果都不能恢复启动。
            reject(error);
            void Promise.resolve().then(() => tauri.core.invoke('cancel_find_java', { searchId: search.id }))
              .catch(cancelError => console.warn('[java] 取消查找失败:', cancelError));
          };
          cancelJavaSearch = () => stop(Object.assign(new Error('已取消查找 Java'), { kind: 'java-search-cancelled' }));
          watchdog = setTimeout(() => stop(new Error('自动查找 Java 超时，请重试。')), 31000);
        });
        btn.style.pointerEvents = '';
        btn.innerHTML = `<span>取消查找 Java ${requiredMajor}</span>`;
        let matched;
        try {
          matched = await Promise.race([interrupted, findInstalledJava(tauri, requiredMajor, gameDir, search)]);
        } finally {
          clearTimeout(watchdog);
          cancelJavaSearch = null;
          btn.style.pointerEvents = 'none';
        }

        if (matched) {
          javaPath = matched.path;
          console.log(`[java] 找到匹配: Java ${requiredMajor} → ${javaPath}`);
        } else {
          console.log(`[java] 未找到 Java ${requiredMajor}，自动下载...`);
          btn.innerHTML = `<span>下载 Java ${requiredMajor}...</span>`;
          if (requiredMajor === 7) {
            showToast('这个版本需要 Java 7，未找到可用的本机 Java 7。', 'warn', 10000);
            resetLaunchBtn(btn);
            isLaunching = false;
            return;
          }
          const javaUiTask = showJavaDownloadModal(requiredMajor, gameDir);
          let progressUnlisten = null;
          let doneUnlisten = null;
          let javaDownloadSettled = false;
          let javaDownloadWatchdog = null;
          let javaStatusTimer = null;
          let javaStatusCheck = null;
          let javaWatchdogGeneration = 0;
          const javaCommandArgs = { major: requiredMajor, gameDir, taskId: javaUiTask.id };

          let resolveJavaDownload;
          let rejectJavaDownload;
          const donePromise = new Promise((resolve, reject) => {
            resolveJavaDownload = resolve;
            rejectJavaDownload = reject;
          });
          // 终态事件可能早于 invoke 返回，先挂接处理器避免出现未处理拒绝。
          void donePromise.catch(() => {});

          const cleanupJavaDownloadWait = () => {
            if (javaDownloadWatchdog) {
              clearTimeout(javaDownloadWatchdog);
              javaDownloadWatchdog = null;
            }
            if (javaStatusTimer) {
              clearInterval(javaStatusTimer);
              javaStatusTimer = null;
            }
            const listeners = [doneUnlisten, progressUnlisten];
            doneUnlisten = null;
            progressUnlisten = null;
            listeners.forEach(async unlisten => {
              try { await unlisten?.(); } catch (cleanupError) { console.warn('[java] 清理下载监听器失败:', cleanupError); }
            });
          };

          const settleJavaDownload = (success, value, message, cancelled = false) => {
            if (javaDownloadSettled) return;
            if (success && javaUiTask.cancelRequested) {
              if (!javaUiTask.cancelAccepted) javaUiTask.pendingSuccess = { value, message };
              return;
            }
            javaDownloadSettled = true;
            javaDownloadCancelled = cancelled;
            cleanupJavaDownloadWait();
            settleJavaDownloadUiTask(javaUiTask);
            finishJavaDownloadModal(success, message, cancelled);
            if (success) resolveJavaDownload(value);
            else rejectJavaDownload(value);
          };
          const checkInstalledJava = () => {
            if (javaDownloadSettled || javaUiTask.cancelRequested) return Promise.resolve(javaDownloadSettled);
            if (javaStatusCheck) return javaStatusCheck;
            // 后端只返回安全且可用的已托管 Java，安装槽占用时不会提前启动。
            const probe = (async () => {
              try {
                const path = await tauri.core.invoke('probe_managed_java', javaCommandArgs);
                if (typeof path === 'string' && path && !javaUiTask.cancelRequested) {
                  settleJavaDownload(true, path, 'Java 已安装完成，正在继续启动。');
                }
              } catch (statusError) {
                console.warn('[java] 检查后台下载状态失败:', statusError);
              }
              return javaDownloadSettled;
            })();
            javaStatusCheck = probe;
            void probe.then(() => { javaStatusCheck = null; });
            return probe;
          };

          const resetJavaDownloadWatchdog = () => {
            const generation = ++javaWatchdogGeneration;
            if (javaDownloadWatchdog) clearTimeout(javaDownloadWatchdog);
            javaDownloadWatchdog = setTimeout(async () => {
              if (javaDownloadSettled || generation !== javaWatchdogGeneration) return;
              if (javaUiTask.preparing) {
                if (!javaUiTask.cancelRequested) {
                  javaUiTask.cancelRequested = true;
                  void Promise.resolve().then(() => tauri.core.invoke('cancel_java_download', {
                    ...javaCommandArgs, beforeStart: true,
                  })).catch(error => console.warn('[java] 超时取消准备任务失败:', error));
                }
                const timeout = '等待 Java 下载准备超时，请检查游戏目录后重试';
                settleJavaDownload(false, timeout, timeout);
                return;
              }
              if (!javaUiTask.cancelRequested) {
                let probeDeadline;
                try {
                  const finished = await Promise.race([
                    checkInstalledJava(),
                    donePromise.then(() => true, () => true),
                    new Promise(resolve => { probeDeadline = setTimeout(() => resolve(false), 5000); }),
                  ]);
                  if (finished) return;
                } finally {
                  clearTimeout(probeDeadline);
                }
                if (javaDownloadSettled || generation !== javaWatchdogGeneration) return;
              }
              const timeout = '等待 Java 下载结束超时，请稍后重试';
              if (javaUiTask.cancelRequested || javaUiTask.committing) {
                settleJavaDownload(false, timeout, timeout);
                return;
              }
              javaUiTask.cancelRequested = true;
              resetJavaDownloadWatchdog();
              try {
                await tauri.core.invoke('cancel_java_download', javaCommandArgs);
                javaUiTask.onCancelAccepted?.();
              } catch (cancelError) {
                if (javaDownloadSettled) return;
                console.warn('[java] 超时取消后台下载失败:', cancelError);
                javaUiTask.cancelRequested = false;
                javaUiTask.onCancelFailed?.();
                settleJavaDownload(false, timeout, timeout);
              }
            }, javaUiTask.preparing ? 60000 : 180000);
          };

          const resumePendingJavaSuccess = () => {
            const pending = javaUiTask.pendingSuccess;
            javaUiTask.pendingSuccess = null;
            if (pending) settleJavaDownload(true, pending.value, pending.message);
          };
          javaUiTask.onCancelStarted = resetJavaDownloadWatchdog;
          javaUiTask.onCancelAccepted = beforeStart => {
            javaUiTask.cancelAccepted = true;
            javaUiTask.pendingSuccess = null;
            // 共享盘检查可能尚未返回，已受理的准备阶段取消可以直接结束当前启动。
            if (beforeStart) settleJavaDownload(false, '已取消下载', '已取消下载', true);
          };
          javaUiTask.onCancelFailed = resumePendingJavaSuccess;

          try {
            doneUnlisten = await tauri.event.listen('java-download-done', (event) => {
              const d = event.payload || {};
              if (d.taskId !== javaUiTask.id || d.major !== requiredMajor
                  || !matchesRuntimeGameDirectory(gameDir, gameDirIdentity, d.gameDir, d.gameDirIdentity)) return;
              if (d.success) {
                if (typeof d.path === 'string' && d.path) {
                  settleJavaDownload(true, d.path, 'Java 已安装完成，正在继续启动。');
                } else {
                  const error = 'Java 安装结果缺少运行路径，请重试';
                  settleJavaDownload(false, error, error);
                }
              } else if (d.cancelled) {
                settleJavaDownload(false, '已取消下载', '已取消下载', true);
              } else {
                const error = d.error || '下载失败';
                settleJavaDownload(false, error, error);
              }
            });

            progressUnlisten = await tauri.event.listen('java-download-progress', (event) => {
              const d = event.payload || {};
              if (javaDownloadSettled || d.taskId !== javaUiTask.id || d.major !== requiredMajor
                  || !matchesRuntimeGameDirectory(gameDir, gameDirIdentity, d.gameDir, d.gameDirIdentity)) return;
              javaUiTask.preparing = false;
              if (!javaUiTask.cancelRequested) resetJavaDownloadWatchdog();
              if (d.stage === 'committing') {
                if (!javaUiTask.cancelAccepted) {
                  markJavaDownloadCommitting(javaUiTask, d.detail);
                  btn.innerHTML = '<span>正在收尾...</span>';
                }
                return;
              }
              if (javaUiTask.cancelRequested || (javaUiTask.committing && d.stage !== 'done')) return;
              if (d.stage === 'done') {
                btn.innerHTML = '<span>准备启动...</span>';
                updateJavaDownloadModal(d);
                return;
              }
              updateJavaDownloadModal(d);
              if (d.stage === 'extracting') {
                btn.innerHTML = `<span>解压 Java ${requiredMajor}...</span>`;
                return;
              }
              const downloaded = Number(d.downloaded || 0);
              const total = Number(d.total || 0);
              if (downloaded > 0 && total > 0) {
                const percent = Math.min(100, Math.round(downloaded / total * 100));
                btn.innerHTML = `<span>下载 Java ${requiredMajor} ${percent}%</span>`;
              } else if (d.detail) {
                btn.innerHTML = `<span>${escapeHtml(String(d.detail)).slice(0, 24)}</span>`;
              }
            });
          } catch (listenerError) {
            cleanupJavaDownloadWait();
            settleJavaDownloadUiTask(javaUiTask);
            finishJavaDownloadModal(false, String(listenerError));
            throw listenerError;
          }

          javaUiTask.preparing = true;
          enableJavaDownloadCancel(javaUiTask);
          resetJavaDownloadWatchdog();
          // 界面等待终态，不让迟到的准备命令阻止超时或取消后复位。
          void (async () => {
            try {
              const result = await tauri.core.invoke('download_java', javaCommandArgs);
              if (javaDownloadSettled) return;
              javaUiTask.preparing = false;
              if (result && result !== 'downloading') {
                settleJavaDownload(true, result, 'Java 已存在，正在继续启动。');
              } else {
                if (!javaUiTask.cancelRequested) resetJavaDownloadWatchdog();
                javaStatusTimer = setInterval(checkInstalledJava, 3000);
              }
            } catch (error) {
              const cancelled = javaUiTask.cancelRequested && String(error).trim() === '用户取消下载';
              settleJavaDownload(false, error, cancelled ? '已取消下载' : String(error), cancelled);
            }
          })();
          javaPath = await donePromise;
          console.log(`[java] 运行环境已就绪: ${javaPath}`);
        }
      } catch (e) {
        if (e?.kind === 'java-search-cancelled') showToast(e.message, 'info');
        else if (!javaDownloadCancelled) showToast(`Java ${requiredMajor} 获取失败: ${e?.message || e}`, 'error');
        resetLaunchBtn(btn);
        isLaunching = false;
        return;
      }
    } else {
      javaPath = javaSelection.path;
      if (!javaPath) { showToast('请先在版本设置或设置页选择 Java 路径', 'warn'); isLaunching = false; return; }
    }
    const javaPreparationMs = Math.max(0, Math.round(clock.now() - javaStartedAt));

    readLaunchAccount();
    btn.style.pointerEvents = 'none';
    btn.innerHTML = `
      <span>正在启动...</span>
    `;
    btn.style.background = 'linear-gradient(135deg, #c084fc 0%, #a855f7 50%, #9333ea 100%)';
    createPetalBurst(btn);

    const launchTask = {
      id: null,
      version: selectedVersion,
      fullRepair,
      repairModalShown: false,
    };
    activeLaunchTask = launchTask;
    const finishRepairModal = (success, message, cancelled) => {
      if (launchTask.repairModalShown) finishLaunchRepairModal(success, message, cancelled);
    };
    try {
      launchTask.id = createLaunchTaskId();
      const tauri = await waitForTauri();
      let repairUnlisten = null;
      let windowWaitUnlisten = null;
      let windowReadyUnlisten = null;
      let gameProcessStarted = false;
      let repairProgress = null;
      const repairWarnings = new Set();
      const cancelRepair = async () => {
        if (activeLaunchTask !== launchTask || repairProgress?.cancellable !== true || launchTask.repairCancelRequested) return;
        launchTask.repairCancelRequested = true;
        renderRepairProgress();
        try {
          await tauri.core.invoke('cancel_launch_repair', { launchTaskId: launchTask.id });
        } catch {
          if (activeLaunchTask !== launchTask || repairProgress?.cancellable !== true) return;
          launchTask.repairCancelRequested = false;
          renderRepairProgress();
          showToast('文件检查可能已结束。若仍在检查，可重试取消。', 'info');
        }
      };
      const renderRepairProgress = () => {
        const onCancel = repairProgress.cancellable === true ? cancelRepair : null;
        // 例行检查和普通资源补齐显示在启动按钮上。必要文件开始补齐后才打开弹窗。
        if (launchTask.repairModalShown || fullRepair || (repairProgress.repairing === true && !launchTask.repairCancelRequested)) {
          launchTask.repairModalShown = true;
          cancelFileCheck = null;
          btn.style.pointerEvents = 'none';
          updateLaunchRepairModal(selectedVersion, repairProgress, launchTask, onCancel);
          return;
        }
        cancelFileCheck = onCancel;
        btn.style.pointerEvents = onCancel && !launchTask.repairCancelRequested ? '' : 'none';
        const label = onCancel
          ? (launchTask.repairCancelRequested ? '正在取消检查...' : '正在检查文件 · 取消')
          : '正在启动...';
        btn.innerHTML = `<span>${label}</span>`;
      };
      const stopFileCheck = () => {
        repairProgress = null;
        if (cancelFileCheck === cancelRepair) {
          cancelFileCheck = null;
          btn.style.pointerEvents = 'none';
        }
      };
      const cleanupLaunchListeners = () => {
        stopFileCheck();
        const listeners = [repairUnlisten, windowWaitUnlisten, windowReadyUnlisten];
        repairUnlisten = null;
        windowWaitUnlisten = null;
        windowReadyUnlisten = null;
        listeners.forEach(async unlisten => {
          try { await unlisten?.(); } catch (cleanupError) { console.warn('[launch] 清理启动监听器失败:', cleanupError); }
        });
      };
      try {
        repairUnlisten = await tauri.event.listen('install-progress', (event) => {
          const d = event.payload || {};
          if (d.task_id !== launchTask.id || activeLaunchTask !== launchTask) return;
          if (d.stage === 'warning') {
            const warning = sanitizeUiError(d.detail);
            if (!repairWarnings.has(warning)) {
              repairWarnings.add(warning);
              showToast(warning, 'warn', 10000);
            }
            return;
          }
          if (gameProcessStarted) return;
          repairProgress = d;
          renderRepairProgress();
        });
        windowWaitUnlisten = await tauri.event.listen('launch-window-waiting', (event) => {
          const d = event.payload || {};
          if (d.launch_task_id !== launchTask.id || activeLaunchTask !== launchTask) return;
          gameProcessStarted = true;
          stopFileCheck();
          finishRepairModal(true, '文件检查完成，等待游戏窗口出现。');
          btn.innerHTML = `<span>等待游戏窗口...</span>`;
          btn.style.background = 'linear-gradient(135deg, #fb7185 0%, #ec4899 50%, #db2777 100%)';
        });
        windowReadyUnlisten = await tauri.event.listen('launch-window-ready', (event) => {
          const d = event.payload || {};
          if (d.launch_task_id !== launchTask.id || activeLaunchTask !== launchTask) return;
          gameProcessStarted = true;
          stopFileCheck();
          finishRepairModal(true, '游戏窗口已出现，启动成功。');
        });
      } catch (listenerError) {
        cleanupLaunchListeners();
        throw listenerError;
      }
      let result;
      try {
        const instanceJvmArgs = readInstanceSetting('jvmArgs', selectedVersion, gameDir);
        const globalJvmArgs = typeof getGlobalJvmArgs === 'function'
          ? getGlobalJvmArgs()
          : (localStorage.getItem('customJvmArgs') || '');
        const customJvmArgs = instanceJvmArgs !== null
          ? instanceJvmArgs
          : (globalJvmArgs || null);
        // 离线启动按当前地区判定决定是否需要账号，按需等待同账号已有的刷新流程。
        const requiresAccount = onlineLaunch || (selectedAccountUuid && typeof getOfflinePolicy === 'function'
          && (await getOfflinePolicy().catch(() => null))?.offline_allowed === false);
        readLaunchAccount();
        const accountRefresh = requiresAccount ? prioritizeMsAccountRefresh(selectedAccountUuid, true) : null;
        let refreshError;
        if (accountRefresh) {
          btn.innerHTML = `<span>等待账号刷新...</span>`;
          await accountRefresh.catch(error => { refreshError = error; });
        }
        const latestAccount = readLaunchAccount();
        const onlineProof = selectedAccountUuid && latestAccount?.access_token ? latestAccount : null;
        if (onlineLaunch && !onlineProof?.name) {
          throw refreshError || new Error('启动所选的正版账号已切换、移除或失效，请重新选择后再启动');
        }
        if (onlineLaunch && isMsAccountAccessExpired(onlineProof)) {
          throw refreshError || new Error('正版账号登录已过期，请在设置页重新登录');
        }
        const startupTiming = {
          frontend_ms: Math.max(0, Math.round(clock.now() - launchStartedAt)),
          java_ms: javaPreparationMs,
        };
        const launchGame = proof => {
          launchTask.repairCancelRequested = false;
          btn.innerHTML = `<span>正在启动...</span>`;
          btn.style.background = 'linear-gradient(135deg, #fb7185 0%, #ec4899 50%, #db2777 100%)';
          const expiresAt = proof?.access_token_expires_at_ms;
          return tauri.core.invoke('launch_minecraft', {
            options: {
              java_path: javaPath,
              game_dir: gameDir,
              version_name: selectedVersion,
              expected_instance_identity: expectedInstanceIdentity,
              player_name: onlineLaunch ? proof.name : offlinePlayerName,
              memory_mb: memAlloc,
              server_ip: null,
              server_port: null,
              access_token: onlineLaunch ? proof.access_token : null,
              access_token_expires_at_ms: onlineLaunch && Number.isSafeInteger(expiresAt) && expiresAt >= 0 ? expiresAt : null,
              uuid: onlineLaunch ? proof.uuid : null,
              online_account_access_token: proof?.access_token || null,
              online_account_uuid: proof?.uuid || null,
              custom_jvm_args: customJvmArgs,
              launch_task_id: launchTask.id,
              full_repair: fullRepair,
              startup_timing: startupTiming,
            }
          });
        };

        try {
          result = await launchGame(onlineProof);
        } catch (error) {
          stopFileCheck();
          // 后端只在创建进程前返回这一错误。同一任务最多自动重试一次。
          if (!selectedAccountUuid || error?.kind !== 'online-account-expired' || gameProcessStarted) throw error;
          const readRetryAccount = () => {
            if (activeLaunchTask !== launchTask || localStorage.getItem('gameDir') !== gameDir) {
              throw new Error('启动使用的游戏目录已改变，请重新启动游戏。');
            }
            return readLaunchAccount();
          };
          let retryAccount = readRetryAccount();
          if (!retryAccount?.access_token || retryAccount.access_token === onlineProof?.access_token
              || isMsAccountAccessExpired(retryAccount)) {
            if (!retryAccount?.refresh_token) throw error;
            btn.innerHTML = `<span>正在刷新正版账号...</span>`;
            await refreshMsAccountForLaunch(selectedAccountUuid);
            retryAccount = readRetryAccount();
          }
          if (gameProcessStarted || !retryAccount?.access_token || (onlineLaunch && !retryAccount.name)
              || isMsAccountAccessExpired(retryAccount)) throw error;
          result = await launchGame(retryAccount);
        }
      } finally {
        cleanupLaunchListeners();
      }

      if (result?.kind === 'game-exited') {
        if (activeLaunchTask?.id !== launchTask.id) return;
        finishRepairModal(true, '游戏已退出。');
        resetLaunchBtn(btn);
        isLaunching = false;
        activeLaunchTask = null;
        return;
      }
      console.log('🎮 ' + result);
      if (activeLaunchTask?.id !== launchTask.id) return;
      finishRepairModal(true, '游戏窗口已出现，启动成功。');
      btn.innerHTML = `
        <span>启动成功！</span>
      `;
      btn.style.background = 'linear-gradient(135deg, #86efac 0%, #4ade80 50%, #22c55e 100%)';
    } catch (e) {
      if (e?.kind === 'game-crashed' && e.launch_task_id === launchTask.id) {
        void handleGameCrash(e);
        return;
      }
      // 游戏退出事件可能先到，旧调用的错误不能改写已经复位的按钮。
      if (activeLaunchTask?.id !== launchTask.id) return;
      if (e?.kind === 'launch-repair-cancelled') {
        finishRepairModal(false, e.message, true);
        resetLaunchBtn(btn);
        isLaunching = false;
        activeLaunchTask = null;
        return;
      }
      console.log('❌ 启动失败:', e);
      const errMsg = typeof e === 'string' ? e : (e?.message || '未知错误');
      finishRepairModal(false, errMsg.split('\n')[0]);
      const shortMsg = errMsg.split('\n')[0].substring(0, 30);
      btn.innerHTML = `
        <span class="launch-icon">❌</span>
        <span>${escapeHtml(shortMsg)}</span>
      `;
      btn.style.background = 'linear-gradient(135deg, #fca5a5 0%, #f87171 50%, #ef4444 100%)';
      showToast(errMsg, 'error', 8000);
    }

    setTimeout(() => {
      if (activeLaunchTask?.id !== launchTask.id) return;
      resetLaunchBtn(btn);
      isLaunching = false;
      activeLaunchTask = null;
    }, 8000);
  };

  const launchVersion = async (targetVersion = '', detailIdentity, { fullRepair = false } = {}) => {
    if (isLaunching) return;
    isLaunching = true;
    try {
      await runLaunch(targetVersion, detailIdentity, fullRepair === true);
    } catch (error) {
      isLaunching = false;
      activeLaunchTask = null;
      resetLaunchBtn(btn);
      showToast(`启动准备失败：${error?.message || error}`, 'error');
    }
  };

  window.launchMinecraftInstance = launchVersion;
  btn.addEventListener('click', () => {
    if (cancelJavaSearch) return cancelJavaSearch();
    if (cancelFileCheck && isLaunching) return cancelFileCheck();
    return launchVersion();
  });
}



function initNewsHoverEffects(root = document) {
  const cards = root.querySelectorAll('.news-card');

  cards.forEach(card => {
    if (card.dataset.hoverBound === 'true') return;
    card.dataset.hoverBound = 'true';
    card.addEventListener('mouseenter', () => {
      card.style.transition = 'all 0.3s ease';
    });

    card.addEventListener('mousemove', (e) => {
      const rect = card.getBoundingClientRect();
      const x = e.clientX - rect.left;
      const y = e.clientY - rect.top;
      const centerX = rect.width / 2;
      const centerY = rect.height / 2;
      const rotateX = (y - centerY) / centerY * -3;
      const rotateY = (x - centerX) / centerX * 3;

      card.style.transform = `translateY(-3px) perspective(500px) rotateX(${rotateX}deg) rotateY(${rotateY}deg)`;
    });

    card.addEventListener('mouseleave', () => {
      card.style.transform = '';
    });
  });
}

function syncVersionDropdown(instances, selectedValue) {
  const list = document.getElementById('versionDropdownList');
  const text = document.getElementById('versionDropdownText');
  if (!list || !text) return;

  list.innerHTML = '';
  const defItem = document.createElement('button');
  defItem.type = 'button';
  defItem.className = 'vd-item' + (!selectedValue ? ' active' : '');
  defItem.textContent = '-- 选择版本 --';
  defItem.dataset.value = '';
  list.appendChild(defItem);

  instances.forEach(v => {
    const item = document.createElement('button');
    item.type = 'button';
    item.className = 'vd-item' + (v.name === selectedValue ? ' active' : '');
    item.textContent = v.name;
    item.dataset.value = v.name;
    list.appendChild(item);
  });

  text.textContent = selectedValue || '-- 选择版本 --';
  updateOpenInstanceButton();
}

function initVersionDropdown() {
  const dropdown = document.getElementById('versionDropdown');
  const btn = document.getElementById('versionDropdownBtn');
  const list = document.getElementById('versionDropdownList');
  const text = document.getElementById('versionDropdownText');
  const sel = document.getElementById('versionSelector');
  if (!dropdown || !btn || !list || !sel) return;

  btn.addEventListener('click', () => {
    list.classList.toggle('hidden');
  });

  list.addEventListener('click', (e) => {
    const item = e.target.closest('.vd-item');
    if (!item) return;
    const value = item.dataset.value;
    list.querySelectorAll('.vd-item').forEach(i => i.classList.remove('active'));
    item.classList.add('active');
    if (text) text.textContent = item.textContent;
    if (sel.value !== value || (localStorage.getItem('selectedVersion') || '') !== value) {
      sel.value = value;
      sel.dispatchEvent(new Event('change', { bubbles: true }));
    }
    list.classList.add('hidden');
  });

  document.addEventListener('click', (e) => {
    if (!dropdown.contains(e.target)) {
      list.classList.add('hidden');
    }
  });
}
