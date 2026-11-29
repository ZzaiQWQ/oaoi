const msAccountRefreshTasks = new Map();
const msAccountRefreshQueue = new Set();
const msAccountRefreshFailures = new Map();
let msAccountStore = null;
let msAccountLoadFailed = false;
let msAccountWrites = Promise.resolve();
let msAccountUpdateMessage = '';

function setMsAccountUpdatePending(pending, message) {
  msAccountUpdateMessage = pending
    ? (message || '启动器正在确认更新，确认后可登录或管理正版账号。')
    : '';
  const controls = document.getElementById('msAccountWriteControls');
  if (controls) controls.disabled = pending;
  const status = document.getElementById('msAccountUpdateStatus');
  if (status && status.textContent !== msAccountUpdateMessage) status.textContent = msAccountUpdateMessage;
}

function parseMsAccountData(value) {
  try {
    return JSON.parse(value ?? '[]');
  } catch {
    throw new Error('已保存的正版账号数据格式无效。');
  }
}

function filterMsAccounts(accounts) {
  return Array.isArray(accounts) ? accounts.filter(account => account && typeof account === 'object' && !Array.isArray(account)) : [];
}

function readStoredMsAccounts() {
  try {
    const raw = localStorage.getItem('msAccounts');
    if (msAccountStore && msAccountStore.raw === raw) return msAccountStore.accounts.map(account => ({ ...account }));
    return filterMsAccounts(parseMsAccountData(raw));
  } catch {
    return [];
  }
}

function readLegacyMsAccountIndex() {
  const index = parseInt(localStorage.getItem('activeAccountIdx') || '0', 10);
  return Number.isSafeInteger(index) ? index : 0;
}

function readActiveMsAccountIndex() {
  if (msAccountStore && msAccountStore.raw === localStorage.getItem('msAccounts')) return msAccountStore.activeIndex;
  return readLegacyMsAccountIndex();
}

function readActiveMsAccount(accounts = readStoredMsAccounts()) {
  return accounts.length ? (accounts[readActiveMsAccountIndex()] || null) : null;
}

async function fingerprintLegacyMsProfile(raw) {
  try {
    const digest = await globalThis.crypto.subtle.digest('SHA-256', new TextEncoder().encode(raw));
    return Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('');
  } catch {
    return null;
  }
}

async function initMsAccountStore() {
  try {
    const raw = localStorage.getItem('msAccounts');
    const payload = parseMsAccountData(raw);
    const oldProfileRaw = localStorage.getItem('msProfile');
    let importLegacy = !!oldProfileRaw;
    let legacyProfileRaw = null;
    let protectedAccounts = null;
    let recoveryBackup = null;
    let legacyProfileDigest = null;
    let legacyProfileProof = null;
    let activeIndex = readLegacyMsAccountIndex();
    let accounts;
    if (Array.isArray(payload)) {
      accounts = filterMsAccounts(payload);
    } else {
      const ciphertext = payload?.protectedAccounts;
      if (typeof ciphertext !== 'string' || !ciphertext.startsWith('oaoi-dpapi-v1:')
          || !Number.isSafeInteger(payload.activeIndex)) {
        throw new Error('已保存的正版账号数据格式无效。');
      }
      const tauri = await waitForTauri();
      const decoded = parseMsAccountData(await tauri.core.invoke('unprotect_ms_accounts', { protectedAccounts: ciphertext }));
      if (!Array.isArray(decoded)) throw new Error('已保存的正版账号数据格式无效。');
      accounts = filterMsAccounts(decoded);
      activeIndex = payload.activeIndex;
      protectedAccounts = ciphertext;
      recoveryBackup = payload.recoveryBackup ?? null;
      if (recoveryBackup !== null && (typeof recoveryBackup !== 'string' || !recoveryBackup.startsWith('oaoi-dpapi-v1:'))) {
        throw new Error('已保存的正版账号备份格式无效。');
      }
      if (typeof payload.legacyProfileDigest === 'string' && /^[0-9a-f]{64}$/.test(payload.legacyProfileDigest)) {
        legacyProfileDigest = payload.legacyProfileDigest;
      }
      if (oldProfileRaw && legacyProfileDigest) {
        const digest = await fingerprintLegacyMsProfile(oldProfileRaw);
        // 确认已迁移的原文只待清理，新出现的旧版记录仍可导入。
        if (digest === legacyProfileDigest) legacyProfileRaw = oldProfileRaw;
        if (!digest || legacyProfileRaw) importLegacy = false;
      }
      legacyProfileProof = oldProfileRaw ? payload.legacyProfileProof ?? null : null;
      if (importLegacy && legacyProfileProof !== null) {
        try {
          if (typeof legacyProfileProof !== 'string' || !legacyProfileProof.startsWith('oaoi-dpapi-v1:')) {
            throw new Error('旧账号迁移证明格式无效。');
          }
          const proof = parseMsAccountData(await tauri.core.invoke('unprotect_ms_accounts', {
            protectedAccounts: legacyProfileProof,
          }));
          if (!Array.isArray(proof) || typeof proof[0] !== 'string') {
            throw new Error('旧账号迁移证明内容无效。');
          }
          if (proof[0] === oldProfileRaw) {
            legacyProfileRaw = oldProfileRaw;
            importLegacy = false;
          }
        } catch {
          importLegacy = false;
          console.warn('[auth] 无法核对旧账号迁移记录，已保留原件。');
        }
      }
      if (importLegacy && recoveryBackup) {
        importLegacy = false;
        try {
          const backup = parseMsAccountData(await tauri.core.invoke('unprotect_ms_accounts', { protectedAccounts: recoveryBackup }));
          const backedUpProfile = backup?.[0]?.legacyProfileRaw;
          // 恢复时一并保护的旧账号只需继续清理，不能在重启后重新导入。
          if (backedUpProfile === oldProfileRaw) legacyProfileRaw = oldProfileRaw;
          else importLegacy = backedUpProfile === null || typeof backedUpProfile === 'string';
        } catch {
          console.warn('[auth] 无法核对已保护的旧账号备份，已保留旧版单账号记录。');
        }
      }
    }

    if (importLegacy) {
      try {
        const profile = parseMsAccountData(oldProfileRaw);
        if (profile?.name && typeof profile.uuid === 'string' && profile.uuid) {
          legacyProfileRaw = oldProfileRaw;
          const index = accounts.findIndex(account => account.uuid === profile.uuid);
          if (index < 0) {
            const hasProtectedSelection = protectedAccounts && accounts[activeIndex];
            accounts.push(profile);
            if (!hasProtectedSelection) activeIndex = accounts.length - 1;
            protectedAccounts = null;
          } else {
            const current = accounts[index];
            const legacyAccess = typeof profile.access_token === 'string' ? profile.access_token.trim() : '';
            const currentAccess = typeof current.access_token === 'string' ? current.access_token.trim() : '';
            const legacyExpiry = profile.access_token_expires_at_ms;
            const currentExpiry = current.access_token_expires_at_ms;
            const newerAccess = Number.isFinite(legacyExpiry) && Number.isFinite(currentExpiry)
              && legacyExpiry > currentExpiry;
            // 回退到旧版再登录会更新同一档案的凭据，清理前先保留可用的一份。
            if (legacyAccess && legacyAccess !== '0' && !isMsAccountAccessExpired(profile)
                && (!currentAccess || currentAccess === '0' || !current.name || newerAccess
                    || (isMsAccountAccessExpired(current) && !current.refresh_token))) {
              const merged = { ...current, ...profile };
              if (!profile.refresh_token && current.refresh_token) merged.refresh_token = current.refresh_token;
              if (!Number.isFinite(legacyExpiry)) delete merged.access_token_expires_at_ms;
              accounts[index] = merged;
              protectedAccounts = null;
            } else if (!current.refresh_token && profile.refresh_token) {
              accounts[index] = { ...current, refresh_token: profile.refresh_token };
              protectedAccounts = null;
            }
          }
        }
      } catch {
        console.warn('[auth] 无法读取旧版单账号记录，已保留原件。');
      }
    }
    if (localStorage.getItem('msAccounts') !== raw || localStorage.getItem('msProfile') !== oldProfileRaw) {
      throw new Error('账号存储已变化，请重试。');
    }
    // 首次启动可使用旧凭据，健康确认前不会自动更换旧版可读取的存储格式。
    msAccountStore = { raw, accounts, activeIndex, protectedAccounts, legacyProfileRaw,
      legacyProfileDigest, legacyProfileProof, recoveryBackup };
    msAccountLoadFailed = false;
  } catch (error) {
    msAccountLoadFailed = true;
    throw error;
  }
}

async function protectMsAccountData(payload) {
  const tauri = await waitForTauri();
  const protectedAccounts = await tauri.core.invoke('protect_ms_accounts', { accountsJson: JSON.stringify(payload) });
  if (typeof protectedAccounts !== 'string' || !protectedAccounts.startsWith('oaoi-dpapi-v1:')) {
    throw new Error('Windows 未返回有效的账号保护结果。');
  }
  return protectedAccounts;
}

function updateMsAccountStore(change, recovery = null) {
  const operation = msAccountWrites.then(async () => {
    if (msAccountUpdateMessage) throw new Error(msAccountUpdateMessage);
    const raw = localStorage.getItem('msAccounts');
    const previous = msAccountStore?.raw === raw ? msAccountStore : null;
    if (recovery && (!msAccountLoadFailed || raw !== recovery.raw || localStorage.getItem('msProfile') !== recovery.legacyProfileRaw)) {
      throw new Error('旧版账号记录已变化，请重试。');
    }
    const initial = recovery ? [] : previous ? null : parseMsAccountData(raw);
    if (!previous && !Array.isArray(initial)) throw new Error('无法读取已保存的正版账号，原记录已保留。');
    const accounts = previous ? previous.accounts.map(account => ({ ...account })) : filterMsAccounts(initial);
    const activeIndex = previous?.activeIndex ?? readLegacyMsAccountIndex();
    const changes = change(accounts, activeIndex);
    if (!changes) return false;
    const nextAccounts = changes.accounts ?? accounts;
    const nextIndex = changes.activeIndex ?? activeIndex;
    const protectedAccounts = !changes.accounts && previous?.protectedAccounts
      ? previous.protectedAccounts : await protectMsAccountData(nextAccounts);
    // 无法打开的旧记录与新账号分别保护，并在同一次存储提交中保留。
    const recoveryBackup = recovery ? await protectMsAccountData([recovery]) : previous?.recoveryBackup;
    const legacyProfileRaw = recovery?.legacyProfileRaw ?? previous?.legacyProfileRaw ?? null;
    const legacyProfileDigest = legacyProfileRaw
      ? await fingerprintLegacyMsProfile(legacyProfileRaw) || undefined
      : previous?.legacyProfileDigest;
    // 无法核对的迁移证明仍随账号保存，避免下次启动重新导入已删除的旧账号。
    let legacyProfileProof = previous?.legacyProfileProof ?? undefined;
    if (legacyProfileRaw) {
      legacyProfileProof = legacyProfileDigest || recovery
        ? undefined : await protectMsAccountData([legacyProfileRaw]);
    }
    if (localStorage.getItem('msAccounts') !== raw
        || (recovery && localStorage.getItem('msProfile') !== recovery.legacyProfileRaw)) {
      throw new Error('账号存储已变化，请重试。');
    }
    // 密文和账号索引一起提交，写入失败保留原值。
    const envelope = { protectedAccounts, activeIndex: nextIndex, recoveryBackup, legacyProfileDigest };
    const saved = JSON.stringify({ ...envelope, legacyProfileProof });
    localStorage.setItem('msAccounts', saved);
    msAccountStore = { raw: saved, accounts: nextAccounts, activeIndex: nextIndex, protectedAccounts,
      legacyProfileRaw, legacyProfileDigest, legacyProfileProof, recoveryBackup };
    msAccountLoadFailed = false;
    if (legacyProfileRaw) {
      try {
        if (localStorage.getItem('msProfile') === legacyProfileRaw) localStorage.removeItem('msProfile');
        msAccountStore.legacyProfileRaw = null;
        if (legacyProfileProof && localStorage.getItem('msAccounts') === saved) {
          const cleaned = JSON.stringify(envelope);
          localStorage.setItem('msAccounts', cleaned);
          msAccountStore.raw = cleaned;
          msAccountStore.legacyProfileProof = null;
        }
      } catch {
        console.warn('[auth] 已保存账号，旧版记录或迁移标记尚待清理。');
      }
    }
    return true;
  });
  msAccountWrites = operation.catch(() => {});
  return operation;
}

function migrateMsAccountStore() {
  if (!msAccountStore || msAccountLoadFailed) return;
  if (!msAccountStore.legacyProfileRaw && (msAccountStore.protectedAccounts || msAccountStore.raw === null)) return;
  return updateMsAccountStore(() => ({}));
}

function isMsAccountAccessExpired(account) {
  return Number.isFinite(account?.access_token_expires_at_ms)
    && account.access_token_expires_at_ms <= Date.now();
}

function sameMsAccountCredentials(first, second) {
  return !!first && !!second && first.uuid === second.uuid
    && first.refresh_token === second.refresh_token && first.access_token === second.access_token;
}

function refreshMsAccountForLaunch(uuid) {
  msAccountRefreshQueue.delete(uuid);
  if (msAccountUpdateMessage) return Promise.reject(new Error(msAccountUpdateMessage));
  const source = readStoredMsAccounts().find(account => account.uuid === uuid);
  if (!source) return Promise.reject(new Error('启动所选的正版账号已移除，请重新选择账号'));
  if (!source.refresh_token) return Promise.reject(new Error('正版账号缺少刷新凭据，请在设置页重新登录'));
  const pending = msAccountRefreshTasks.get(uuid);
  // 仅共享同一份凭据的请求，重新授权后不等待或覆盖旧请求。
  if (sameMsAccountCredentials(source, pending?.source)) return pending.task;
  const request = { source, task: null, useNewLogin: null };
  const newLogin = new Promise(resolve => { request.useNewLogin = resolve; });
  const exchange = (async () => {
    let refreshed;
    try {
      const tauri = await waitForTauri();
      refreshed = await tauri.core.invoke('refresh_ms_login', { refreshToken: source.refresh_token });
    } catch (error) {
      const latest = readStoredMsAccounts().find(account => account.uuid === uuid);
      if (latest?.access_token && latest.name && !sameMsAccountCredentials(latest, source)) return latest;
      const detail = String(error?.message || error);
      const failure = new Error(`正版账号刷新失败：${detail}`);
      // 只有明确失效或账号受限才算拒绝，网络异常留待下次重新核验。
      failure.accountAccessDenied = /^(?:微软刷新令牌|Xbox 登录|Xbox 授权|Minecraft 认证|读取 Minecraft 档案)失败：(授权|登录状态)已失效，请重新登录微软账号。$/.test(detail)
        || /^这个微软账号(?:没有 Minecraft Java 版|还没有 Xbox 档案|所在地区暂时无法使用 Xbox Live|需要成人账号|是儿童账号)/.test(detail);
      throw failure;
    }
    await updateMsAccountStore(accounts => {
      const latest = accounts.find(account => account.uuid === uuid);
      if (!latest) throw new Error('启动所选的正版账号已移除，请重新选择账号');
      if (!sameMsAccountCredentials(latest, source)) return;
      const sameUuid = String(refreshed?.uuid || '').replace(/-/g, '').toLowerCase()
        === String(uuid).replace(/-/g, '').toLowerCase();
      if (!sameUuid || !refreshed?.access_token || !refreshed?.name) {
        throw new Error('正版账号刷新结果无效，请在设置页重新登录');
      }
      latest.access_token = refreshed.access_token;
      if (refreshed.refresh_token) latest.refresh_token = refreshed.refresh_token;
      if (Number.isFinite(refreshed.access_token_expires_at_ms)) {
        latest.access_token_expires_at_ms = refreshed.access_token_expires_at_ms;
      } else {
        delete latest.access_token_expires_at_ms;
      }
      latest.name = refreshed.name;
      return { accounts };
    });
    const latest = readStoredMsAccounts().find(account => account.uuid === uuid);
    if (!latest?.access_token || !latest.name) throw new Error('正版账号登录信息不完整，请重新登录');
    return latest;
  })();
  // 等待中的启动也可使用同一账号刚保存的新授权，旧网络请求只保留自己的结果。
  const task = Promise.race([exchange, newLogin]);
  request.task = task;
  msAccountRefreshTasks.set(uuid, request);
  void task.then(() => {
    if (msAccountRefreshTasks.get(uuid) !== request) return;
    msAccountRefreshFailures.delete(uuid);
    msAccountRefreshTasks.delete(uuid);
  }, error => {
    if (msAccountRefreshTasks.get(uuid) !== request) return;
    const latest = readStoredMsAccounts().find(account => account.uuid === uuid);
    if (sameMsAccountCredentials(latest, source)) msAccountRefreshFailures.set(uuid, { source, error });
    msAccountRefreshTasks.delete(uuid);
  });
  return task;
}

function prioritizeMsAccountRefresh(uuid, retryForLaunch = false, expiredByServer = false) {
  const account = readStoredMsAccounts().find(item => item.uuid === uuid);
  if (!account?.refresh_token) return;
  const pending = msAccountRefreshTasks.get(uuid);
  if (sameMsAccountCredentials(account, pending?.source)) return pending.task;
  const failure = msAccountRefreshFailures.get(uuid);
  const failed = sameMsAccountCredentials(account, failure?.source);
  if (msAccountRefreshQueue.has(uuid) || expiredByServer || !account.access_token || !account.name
      || (retryForLaunch && (failed || isMsAccountAccessExpired(account)))) {
    return refreshMsAccountForLaunch(uuid);
  }
  if (failed) return Promise.reject(failure.error);
}

async function refreshSavedMsAccountsAtStartup(getActiveIdx, onRefreshed) {
  for (const account of readStoredMsAccounts()) {
    if (account.uuid && account.refresh_token) msAccountRefreshQueue.add(account.uuid);
  }
  while (msAccountRefreshQueue.size) {
    const activeUuid = readStoredMsAccounts()[getActiveIdx()]?.uuid;
    const uuid = msAccountRefreshQueue.has(activeUuid) ? activeUuid : msAccountRefreshQueue.values().next().value;
    try {
      await refreshMsAccountForLaunch(uuid);
      onRefreshed();
    } catch (error) {
      console.warn('[auth] 账号静默刷新失败:', error);
    }
  }
}

function selectJavaSearchPath(javas, recommendedMajor, background, initialPath, initialMode) {
  const currentMode = localStorage.getItem('javaMode') || 'auto';
  // 保留旧版的手选键，自动推荐更新时只写自己的缓存。
  const pathKey = currentMode === 'manual' ? 'selectedJavaPath' : 'recommendedJavaPath';
  const currentPath = localStorage.getItem(pathKey) || '';
  if (currentPath !== initialPath || currentMode !== initialMode
      || (currentMode === 'manual' && (background || currentPath))) return currentPath;
  // 推荐项只采用后端已经验证的候选。
  const trusted = javas.filter(java => !java.requires_confirmation);
  const candidates = currentMode === 'auto' ? trusted.filter(java => java.is_64_bit === true) : trusted;
  const matched = candidates.find(java => Number(java.major) === recommendedMajor);
  const selected = matched || (currentMode === 'auto' && recommendedMajor === null ? candidates[0] : null);
  const path = selected?.path || (currentMode === 'auto' ? '' : currentPath);
  if (path) localStorage.setItem(pathKey, path);
  else if (currentMode === 'auto') localStorage.removeItem(pathKey);
  return path;
}

function getCurrentJvmPresetInfo() {
  const args = typeof getGlobalJvmArgs === 'function'
    ? getGlobalJvmArgs()
    : (localStorage.getItem('customJvmArgs') || '');
  let preset = localStorage.getItem('jvmArgsPreset') || '';
  if (!preset || !OAOI_JVM_PRESETS?.[preset]) {
    preset = typeof getJvmArgsPresetByValue === 'function'
      ? getJvmArgsPresetByValue(args)
      : 'custom';
    localStorage.setItem('jvmArgsPreset', preset);
  }
  const info = OAOI_JVM_PRESETS[preset] || OAOI_JVM_PRESETS.custom;
  const count = args.trim() ? args.trim().split(/\s+/).length : 0;
  return { preset, args, count, info };
}

function updateJvmSummary() {
  const title = document.getElementById('jvmSummaryTitle');
  const desc = document.getElementById('jvmSummaryDesc');
  if (!title || !desc || typeof OAOI_JVM_PRESETS !== 'object') return;
  const { preset, count, info } = getCurrentJvmPresetInfo();
  title.textContent = `${info.name}模式 · ${count} 个参数`;
  desc.textContent = preset === 'custom'
    ? (count > 0 ? '使用手动编辑的 JVM 参数' : '不添加额外 JVM 参数')
    : info.description;
}

function createJvmArgsModal() {
  const modal = document.createElement('dialog');
  modal.id = 'jvmArgsModal';
  modal.className = 'jvm-modal-overlay oaoi-modal-host';
  modal.innerHTML = `
    <div class="jvm-modal oaoi-modal-card" data-no-drag>
      <div class="jvm-modal-header">
        <div>
          <h3>JVM 参数设置</h3>
          <p id="jvmPresetHelp">推荐：适合大多数版本和整合包</p>
        </div>
        <button type="button" class="jvm-modal-close" id="jvmModalClose" aria-label="关闭 JVM 参数设置">×</button>
      </div>
      <div class="jvm-modal-body">
        <div class="jvm-preset-row" id="jvmPresetRow">
          <button type="button" class="jvm-preset-btn" data-preset="recommended">推荐</button>
          <button type="button" class="jvm-preset-btn" data-preset="compat">兼容</button>
          <button type="button" class="jvm-preset-btn" data-preset="clean">纯净</button>
          <button type="button" class="jvm-preset-btn" data-preset="custom">自定义</button>
        </div>
        <textarea id="jvmArgsTextarea" class="jvm-args-textarea" spellcheck="false" aria-label="JVM 参数" autofocus></textarea>
      </div>
      <div class="jvm-modal-footer">
        <button type="button" class="jvm-secondary-btn" id="jvmResetBtn">恢复推荐</button>
        <div class="jvm-footer-spacer"></div>
        <button type="button" class="jvm-secondary-btn" id="jvmCancelBtn">取消</button>
        <button type="button" class="jvm-save-btn" id="jvmSaveBtn">保存</button>
      </div>
    </div>
  `;
  return modal;
}

function openJvmArgsModal() {
  if (typeof OAOI_JVM_PRESETS !== 'object' || document.getElementById('jvmArgsModal')) return;
  const modal = createJvmArgsModal();
  const textarea = modal.querySelector('#jvmArgsTextarea');
  const help = modal.querySelector('#jvmPresetHelp');
  const presetButtons = Array.from(modal.querySelectorAll('.jvm-preset-btn'));
  const state = getCurrentJvmPresetInfo();
  let selectedPreset = state.preset;
  textarea.value = state.args;

  function syncPresetUI() {
    const info = OAOI_JVM_PRESETS[selectedPreset] || OAOI_JVM_PRESETS.custom;
    presetButtons.forEach(btn => btn.classList.toggle('active', btn.dataset.preset === selectedPreset));
    help.textContent = `${info.name}：${info.description}`;
  }

  function setPreset(preset) {
    selectedPreset = preset;
    if (preset !== 'custom') textarea.value = OAOI_JVM_PRESETS[preset].args;
    syncPresetUI();
  }

  presetButtons.forEach(btn => {
    btn.onclick = () => setPreset(btn.dataset.preset);
  });

  textarea.oninput = () => {
    selectedPreset = getJvmArgsPresetByValue(textarea.value);
    syncPresetUI();
  };

  const close = () => {
    modal.close();
    modal.remove();
  };
  modal.querySelector('#jvmModalClose').onclick = close;
  modal.querySelector('#jvmCancelBtn').onclick = close;
  modal.querySelector('#jvmResetBtn').onclick = () => setPreset('recommended');
  modal.querySelector('#jvmSaveBtn').onclick = () => {
    const value = textarea.value.trim();
    const preset = selectedPreset === 'custom' ? getJvmArgsPresetByValue(value) : selectedPreset;
    localStorage.setItem('customJvmArgs', value);
    localStorage.setItem('jvmArgsPreset', preset);
    updateJvmSummary();
    close();
  };
  modal.onclick = (e) => {
    if (e.target === modal) close();
  };
  syncPresetUI();
  showAppModal(modal, 'JVM 参数设置', close);
}

function initJvmArgsSettings() {
  if (typeof getGlobalJvmArgs === 'function') getGlobalJvmArgs();
  updateJvmSummary();
  document.getElementById('jvmEditBtn')?.addEventListener('click', openJvmArgsModal);
  document.getElementById('jvmSummaryCard')?.addEventListener('dblclick', openJvmArgsModal);
}

function syncGameDirSummary(value) {
  const gameDirSummary = document.getElementById('gameDirSummary');
  if (!gameDirSummary) return;
  if (!value) {
    gameDirSummary.textContent = '未选择';
    gameDirSummary.removeAttribute('title');
    return;
  }
  const parts = String(value).split(/[\\/]/).filter(Boolean);
  gameDirSummary.textContent = parts.slice(-2).join('\\') || value;
  gameDirSummary.title = value;
}

function initSettings() {
  // 游戏目录选择
  const gameDirDisplay = document.getElementById('gameDirDisplay');
  const gameDirBtn = document.getElementById('gameDirBtn');
  const gameDirToggle = document.getElementById('gameDirToggle');
  const gameDirPanel = document.getElementById('gameDirPanel');
  const cachedGameDir = localStorage.getItem('gameDir');

  if (cachedGameDir && gameDirDisplay) {
    gameDirDisplay.textContent = cachedGameDir;
    gameDirDisplay.title = cachedGameDir;
  }
  syncGameDirSummary(cachedGameDir);

  if (gameDirToggle && gameDirPanel) {
    const setGameDirExpanded = expanded => {
      gameDirPanel.inert = !expanded;
      gameDirPanel.classList.toggle('open', expanded);
      gameDirToggle.classList.toggle('open', expanded);
      gameDirToggle.setAttribute('aria-expanded', String(expanded));
    };
    setGameDirExpanded(false);
    gameDirToggle.addEventListener('click', () => {
      setGameDirExpanded(gameDirPanel.inert);
    });
  }

  if (gameDirBtn && gameDirDisplay) {
    gameDirBtn.addEventListener('click', async () => {
      if (gameDirBtn.disabled) return;
      gameDirBtn.disabled = true;
      try {
        const tauri = await waitForTauri();
        const selected = await tauri.dialog.open({
          title: '选择游戏安装目录',
          directory: true,
        });
        if (selected) {
          const gameDir = await validateSelectedGameDirectory(tauri, selected);
          const previous = localStorage.getItem('gameDir');
          localStorage.setItem('gameDir', gameDir);
          if (gameDir !== previous && typeof closeInstanceSettingsModal === 'function') closeInstanceSettingsModal();
          gameDirDisplay.textContent = gameDir;
          gameDirDisplay.title = gameDir;
          syncGameDirSummary(gameDir);
          console.log('📁 游戏目录:', gameDir);
          if (typeof loadInstalledVersions === 'function') {
            loadInstalledVersions().catch(err => console.warn('切换目录后刷新版本列表失败:', err));
          }
        }
      } catch (e) {
        showToast(String(e?.message || e || '目录选择失败'), 'warn');
      } finally {
        gameDirBtn.disabled = false;
      }
    });
  }

  // 玩家名（离线模式 fallback）— 必须在 MS 登录逻辑之前声明
  const playerNameInput = document.getElementById('playerNameInput');
  const cachedPlayerName = localStorage.getItem('playerName');
  if (cachedPlayerName && playerNameInput) {
    playerNameInput.value = cachedPlayerName;
  }
  if (playerNameInput) {
    playerNameInput.addEventListener('change', () => {
      const name = playerNameInput.value.trim();
      if (name.length > 16) {
        showToast('离线玩家名最多 16 个字符', 'warn');
        return;
      }
      if (name) {
        localStorage.setItem('playerName', name);
      } else {
        localStorage.removeItem('playerName');
      }
      if (localStorage.getItem('loginMode') !== 'online') {
        updateSidebarPlayer(name, null);
      }
    });
  }

  // ===== 多账号管理 =====
  const msLoginBtn = document.getElementById('msLoginBtn');
  const accountListEl = document.getElementById('accountList');
  const msLoginStatus = document.getElementById('msLoginStatus');

  function getAccounts() {
    return readStoredMsAccounts();
  }
  const getActiveIdx = readActiveMsAccountIndex;

  const _escHtml = escapeHtml;
  function avatarFallbackDataUrl(size) {
    const s = size;
    const u = s / 8;
    const svg = `
      <svg xmlns="http://www.w3.org/2000/svg" width="${s}" height="${s}" viewBox="0 0 ${s} ${s}" shape-rendering="crispEdges">
        <rect width="${s}" height="${s}" fill="#2d1f2a"/>
        <rect x="${u}" y="${u}" width="${u * 6}" height="${u * 6}" fill="#c68655"/>
        <rect x="${u}" y="${u}" width="${u * 6}" height="${u}" fill="#5b3724"/>
        <rect x="${u}" y="${u * 2}" width="${u}" height="${u}" fill="#5b3724"/>
        <rect x="${u * 6}" y="${u * 2}" width="${u}" height="${u}" fill="#5b3724"/>
        <rect x="${u * 2}" y="${u * 3}" width="${u}" height="${u}" fill="#ffffff"/>
        <rect x="${u * 5}" y="${u * 3}" width="${u}" height="${u}" fill="#ffffff"/>
        <rect x="${u * 2}" y="${u * 3}" width="${u * 0.5}" height="${u}" fill="#4a8ad4"/>
        <rect x="${u * 5}" y="${u * 3}" width="${u * 0.5}" height="${u}" fill="#4a8ad4"/>
        <rect x="${u * 3}" y="${u * 5}" width="${u * 2}" height="${u}" fill="#7a3f36"/>
        <rect x="${u * 2}" y="${u * 6}" width="${u * 4}" height="${u}" fill="#8fd0dc"/>
      </svg>`;
    return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`;
  }

  function avatarSources(id, size) {
    const safeId = encodeURIComponent(id || 'MHF_Steve');
    return [
      `https://crafthead.net/helm/${safeId}/${size}`,
      `https://minotar.net/helm/${safeId}/${size}.png`,
    ];
  }

  function installAvatarFallback(img, id, name, size) {
    if (!img) return;
    const sources = avatarSources(id, size);
    let index = 0;
    img.classList.remove('avatar-fallback');
    img.onerror = () => {
      index += 1;
      if (index < sources.length) {
        img.src = sources[index];
      } else {
        img.onerror = null;
        img.classList.add('avatar-fallback');
        img.src = avatarFallbackDataUrl(size);
      }
    };
    img.src = sources[index];
  }

  document.querySelectorAll('.about-avatar img[data-avatar-id]').forEach(img => {
    installAvatarFallback(img, img.dataset.avatarId, img.dataset.avatarName, 48);
  });

  function renderAccountList() {
    if (!accountListEl) return;
    const accounts = getAccounts();
    const activeIdx = getActiveIdx();
    const focused = document.activeElement;
    const focusUuid = focused?.dataset?.accountUuid;
    const focusSelector = focused?.dataset?.accountControl === 'remove' ? '.account-card-del' : '.account-card-select';
    if (accounts.length === 0) {
      accountListEl.innerHTML = '<div class="account-empty">暂无正版账号，点击下方按钮添加</div>';
      if (focusUuid) msLoginBtn?.focus();
      return;
    }
    accountListEl.innerHTML = accounts.map((acc, i) => `
      <div class="account-card ${i === activeIdx ? 'active' : ''}">
        <button type="button" class="account-card-select" data-idx="${i}" data-account-uuid="${_escHtml(acc.uuid)}" data-account-control="select"
          aria-pressed="${i === activeIdx}" aria-label="使用账号 ${_escHtml(acc.name)}">
          <img class="account-card-avatar" data-avatar-id="${_escHtml(acc.uuid || acc.name || 'MHF_Steve')}" data-avatar-name="${_escHtml(acc.name || '')}" alt="">
          <span class="account-card-info">
            <span class="account-card-name">${_escHtml(acc.name)}</span>
            <span class="account-card-uuid">${_escHtml(acc.uuid)}</span>
          </span>
          ${i === activeIdx ? '<span class="account-card-badge">使用中</span>' : ''}
        </button>
        <button type="button" class="account-card-del" data-idx="${i}" data-account-uuid="${_escHtml(acc.uuid)}" data-account-control="remove"
          title="删除此账号" aria-label="删除账号 ${_escHtml(acc.name)}">✕</button>
      </div>
    `).join('');

    accountListEl.querySelectorAll('.account-card-avatar').forEach(img => {
      installAvatarFallback(img, img.dataset.avatarId, img.dataset.avatarName, 28);
    });

    accountListEl.querySelectorAll('.account-card-select').forEach(button => {
      button.addEventListener('click', async () => {
        if (msAccountUpdateMessage) return;
        const uuid = accounts[parseInt(button.dataset.idx, 10)]?.uuid;
        const modeRevision = ++loginModeRevision;
        try {
          // 旧卡片上的位置可能已变化，提交时按最新列表的 UUID 定位。
          const saved = await updateMsAccountStore(latest => {
            const activeIndex = uuid ? latest.findIndex(account => account.uuid === uuid) : -1;
            if (activeIndex >= 0) return { activeIndex };
          });
          if (!saved) { renderAccountList(); return; }
          applySavedAccountSelection(modeRevision);
          prioritizeMsAccountRefresh(uuid)?.then(onSavedAccountRefreshed, () => {});
        } catch (error) {
          showToast(sanitizeUiError(error) || '无法保存所选正版账号，请稍后重试。', 'error');
        }
      });
    });

    accountListEl.querySelectorAll('.account-card-del').forEach(btn => {
      btn.addEventListener('click', async (e) => {
        e.stopPropagation();
        if (msAccountUpdateMessage) return;
        const idx = parseInt(btn.dataset.idx);
        const account = accounts[idx];
        if (!account?.uuid) return;
        const accountName = account.name || '未知';

        const confirmed = await showConfirm(`确定删除账号 ${accountName} 吗？`, { title: '删除确认', kind: 'danger' });
        if (!confirmed) return;

        try {
          // 确认期间可能刷新令牌或增删账号，在提交队列中更新最新列表。
          const removed = await updateMsAccountStore((latest, selectedIndex) => {
            const removeIndex = latest.findIndex(item => item.uuid === account.uuid);
            if (removeIndex < 0) return;
            const activeUuid = latest[selectedIndex]?.uuid;
            latest.splice(removeIndex, 1);
            const activeIndex = latest.findIndex(item => item.uuid === activeUuid);
            return { accounts: latest, activeIndex: activeIndex >= 0 ? activeIndex : Math.max(0, removeIndex - 1) };
          });
          if (!removed) { renderAccountList(); return; }
        } catch (error) {
          showToast(sanitizeUiError(error) || '无法保存账号列表，删除未完成，请检查本地存储空间。', 'error');
          return;
        }
        msAccountRefreshQueue.delete(account.uuid);
        msAccountRefreshFailures.delete(account.uuid);
        renderAccountList();
        const accs = getAccounts();
        if (accs.length === 0) {
          if (localStorage.getItem('loginMode') === 'online') updateSidebarPlayer('未登录', null);
          await syncOfflineSelection({ selectOffline: true });
        } else if (localStorage.getItem('loginMode') === 'online') {
          const activeAccount = accs[getActiveIdx()] || accs[0];
          if (activeAccount) {
            updateSidebarPlayer(activeAccount.name, activeAccount.uuid);
            prioritizeMsAccountRefresh(activeAccount.uuid)?.then(onSavedAccountRefreshed, () => {});
          }
          if (typeof refreshOfflineModeAvailability === 'function') void refreshOfflineModeAvailability();
        } else {
          await syncOfflineSelection();
        }
      });
    });
    if (focusUuid) {
      const previousControl = Array.from(accountListEl.querySelectorAll(focusSelector))
        .find(button => button.dataset.accountUuid === focusUuid);
      (previousControl || accountListEl.querySelector('.account-card-select[aria-pressed="true"]'))?.focus();
    }
  }

  renderAccountList();

  function onSavedAccountRefreshed() {
    renderAccountList();
    if (localStorage.getItem('loginMode') === 'online') {
      const profile = readActiveMsAccount();
      if (profile && sidebarPlayerName?.textContent !== profile.name) {
        updateSidebarPlayer(profile.name, profile.uuid);
      }
    }
    if (typeof refreshOfflineModeAvailability === 'function') void refreshOfflineModeAvailability();
  }

  function applySavedAccountSelection(modeRevision) {
    // 保存可以迟到，只在用户未选择其他模式时自动切到正版。
    if (modeRevision === loginModeRevision) {
      renderAccountList();
      setLoginMode('online');
    } else {
      onSavedAccountRefreshed();
    }
  }

  function startMsAccountServices() {
    if ((localStorage.getItem('loginMode') || 'offline') === 'offline') void syncOfflineSelection();
    else if (typeof refreshOfflineModeAvailability === 'function') void refreshOfflineModeAvailability();
    return refreshSavedMsAccountsAtStartup(getActiveIdx, onSavedAccountRefreshed)
      .catch(error => console.warn('[auth] 刷新账号队列失败:', error));
  }

  let msLoginPending = null;
  let msLoginRevision = 0;
  let msLoginCancelTask = Promise.resolve();
  if (msLoginBtn) {
    msLoginBtn.addEventListener('click', async () => {
      if (msLoginBtn.disabled || msAccountUpdateMessage) return;
      if (msLoginPending) {
        const cancelled = msLoginPending;
        msLoginPending = null;
        const revision = ++msLoginRevision;
        msLoginBtn.textContent = '添加微软账号';
        msLoginBtn.disabled = false;
        if (msLoginStatus) {
          msLoginStatus.textContent = '已取消登录';
          setTimeout(() => { if (msLoginRevision === revision) msLoginStatus.textContent = ''; }, 2000);
        }
        // 只取消已经发出的请求；下一次登录等待该指令完成，避免迟到的取消误伤新会话。
        if (cancelled.tauri) {
          msLoginCancelTask = (async () => {
            try { await cancelled.tauri.core.invoke('cancel_ms_login', { attemptId: cancelled.id }); }
            catch (e) { console.warn('[auth] 取消登录失败:', e); }
          })();
          await msLoginCancelTask;
        }
        return;
      }
      // 在第一个 await 前登记会话，等待 Tauri 时重复点击也只会取消本次登录。
      const attempt = {
        id: createUiTaskId('ms-login'),
        revision: ++msLoginRevision,
        modeRevision: ++loginModeRevision,
        tauri: null,
      };
      msLoginPending = attempt;
      msLoginBtn.textContent = '取消登录';
      msLoginBtn.disabled = false;
      if (msLoginStatus) msLoginStatus.textContent = '请在浏览器中完成微软登录...';
      let authorized = false;
      let recoveringStore = false;
      let recovery = null;
      try {
        await msLoginCancelTask;
        if (attempt.revision !== msLoginRevision) return;
        if (msAccountLoadFailed) {
          recoveringStore = true;
          try {
            await initMsAccountStore();
            renderAccountList();
          } catch {
            const original = {
              raw: localStorage.getItem('msAccounts'),
              legacyProfileRaw: localStorage.getItem('msProfile'),
              activeIndex: readLegacyMsAccountIndex(),
            };
            if (attempt.revision !== msLoginRevision) return;
            const accepted = await showConfirm('现有正版账号记录无法读取。是否继续登录，并在保存新账号时保留受保护的旧记录备份？', {
              title: '恢复正版账号存储',
              confirmText: '继续登录',
              cancelText: '取消',
            });
            if (attempt.revision !== msLoginRevision) return;
            if (!accepted) {
              msLoginPending = null;
              msLoginBtn.textContent = '添加微软账号';
              if (msLoginStatus) msLoginStatus.textContent = '';
              return;
            }
            recovery = original;
          }
          recoveringStore = false;
        }
        if (attempt.revision !== msLoginRevision) return;
        const tauri = await waitForTauri();
        if (attempt.revision !== msLoginRevision) return;
        if (msAccountUpdateMessage) throw new Error(msAccountUpdateMessage);
        attempt.tauri = tauri;

        const profile = await tauri.core.invoke('start_ms_login', { attemptId: attempt.id });
        if (attempt.revision !== msLoginRevision) return;
        authorized = true;
        msLoginPending = null;
        msLoginBtn.disabled = true;
        if (msLoginStatus) msLoginStatus.textContent = '正在保护并保存账号...';
        try {
          await updateMsAccountStore((accounts, selectedIndex) => {
            const index = accounts.findIndex(account => account.uuid === profile.uuid);
            const loggedInIndex = index >= 0 ? index : accounts.length;
            const keepSelection = attempt.modeRevision !== loginModeRevision && accounts[selectedIndex];
            accounts[loggedInIndex] = profile;
            return { accounts, activeIndex: keepSelection ? selectedIndex : loggedInIndex };
          }, recovery);
        } catch (error) {
          const detail = sanitizeUiError(error) || '请检查 Windows 账号和本地存储。';
          throw new Error(`微软已完成授权，但启动器无法保护或保存账号。${detail}`);
        }
        const oldRefresh = msAccountRefreshTasks.get(profile.uuid);
        if (oldRefresh && !sameMsAccountCredentials(profile, oldRefresh.source)) oldRefresh.useNewLogin({ ...profile });
        msAccountRefreshQueue.delete(profile.uuid);
        msAccountRefreshFailures.delete(profile.uuid);
        applySavedAccountSelection(attempt.modeRevision);

        msLoginBtn.textContent = '添加微软账号';
        msLoginBtn.disabled = false;
        if (msLoginStatus) {
          msLoginStatus.textContent = `${profile.name} 登录成功`;
          setTimeout(() => { if (msLoginRevision === attempt.revision) msLoginStatus.textContent = ''; }, 3000);
        }
      } catch (e) {
        if (attempt.revision !== msLoginRevision) return;
        msLoginPending = null;
        msLoginBtn.textContent = '添加微软账号';
        msLoginBtn.disabled = false;
        if (msLoginStatus) {
          msLoginStatus.textContent = authorized ? '授权完成，账号保存失败' : recoveringStore ? '账号读取失败' : '登录失败';
        }
        await showAlert(recoveringStore ? '无法访问本地正版账号存储，请检查 Windows 账号后重试。' : String(e || '登录失败'), {
          title: authorized || recoveringStore ? '正版账号存储失败' : '正版账号登录失败',
          confirmText: '我知道了',
          kind: 'danger',
        });
      }
    });
  }

  // playerNameInput 已在上方声明

  // ===== 侧栏头像和登录模式 =====
  const sidebarPlayerName = document.getElementById('sidebarPlayerName');
  const playerAvatar = document.getElementById('playerAvatar');
  const modeOffline = document.getElementById('modeOffline');
  const modeOnline = document.getElementById('modeOnline');
  let loginModeRevision = 0;

  function updateSidebarPlayer(name, uuid) {
    if (sidebarPlayerName) sidebarPlayerName.textContent = name || '未登录';
    if (playerAvatar) {
      const id = uuid || name || 'MHF_Steve';
      installAvatarFallback(playerAvatar, id, name, 40);
    }
  }

  function setLoginMode(mode, knownOfflineAccess, trackIntent = true) {
    if (trackIntent) loginModeRevision += 1;
    localStorage.setItem('loginMode', mode);
    if (modeOffline && modeOnline) {
      modeOffline.classList.toggle('active', mode === 'offline');
      modeOnline.classList.toggle('active', mode === 'online');
      modeOffline.setAttribute('aria-pressed', String(mode === 'offline'));
      modeOnline.setAttribute('aria-pressed', String(mode === 'online'));
    }
    if (mode === 'online') {
      const profile = readActiveMsAccount();
      if (profile) {
        updateSidebarPlayer(profile.name, profile.uuid);
      } else {
        updateSidebarPlayer('未登录', null);
      }
      if (knownOfflineAccess === undefined && typeof refreshOfflineModeAvailability === 'function') {
        void refreshOfflineModeAvailability();
      }
    } else {
      const offlineName = localStorage.getItem('playerName') || '离线玩家';
      updateSidebarPlayer(offlineName, null);
    }
  }

  async function syncOfflineSelection({ selectOffline = false, silent = true } = {}) {
    const requestedRevision = selectOffline ? ++loginModeRevision : loginModeRevision;
    const access = await getOfflineAccess({ waitForAccountRefresh: true });
    // 账号状态或模式发生变化后，旧判定不能改写当前模式和按钮。
    if (requestedRevision !== loginModeRevision) return;
    if (typeof refreshOfflineModeAvailability === 'function') void refreshOfflineModeAvailability(access);
    // 暂时无法校验时保留用户的选择，让下一次启动重新判定。
    if (access.status === 'allowed' && selectOffline) setLoginMode('offline', access);
    if (access.status === 'denied') setLoginMode('online', access, selectOffline);
    if (access.status !== 'allowed' && !silent) showToast(offlineAccessMessage(access), 'warn', 9000);
  }

  const savedMode = localStorage.getItem('loginMode') || 'offline';
  setLoginMode(savedMode, true);

  modeOffline?.addEventListener('click', () => syncOfflineSelection({ selectOffline: true, silent: false }));
  if (modeOnline) modeOnline.addEventListener('click', () => setLoginMode('online'));

  // 内存滑块
  const memSlider = document.getElementById('memSlider');
  const memValue = document.getElementById('memValue');
  const sliderLabels = document.querySelector('.set-slider-labels');
  const memoryModeManual = document.getElementById('memoryModeManual');
  const memoryModeAuto = document.getElementById('memoryModeAuto');
  const memoryModeHint = document.getElementById('memoryModeHint');

  function setMemoryMode(mode) {
    const nextMode = mode === 'auto' ? 'auto' : 'manual';
    localStorage.setItem('memoryMode', nextMode);
    memoryModeManual?.classList.toggle('active', nextMode === 'manual');
    memoryModeAuto?.classList.toggle('active', nextMode === 'auto');
    memSlider?.classList.toggle('is-hidden', nextMode === 'auto');
    sliderLabels?.classList.toggle('is-hidden', nextMode === 'auto');
    if (memoryModeHint) {
      memoryModeHint.textContent = nextMode === 'auto'
        ? '自动值按当前物理内存限制并为系统预留空间；没有推荐值时使用右侧数值。'
        : '启动时使用下方数值，不会被整合包自动值覆盖。';
    }
  }

  if (memSlider && memValue) {
    setMemoryMode(localStorage.getItem('memoryMode') || 'manual');
    memoryModeManual?.addEventListener('click', () => setMemoryMode('manual'));
    memoryModeAuto?.addEventListener('click', () => setMemoryMode('auto'));

    const minMemory = Number(memValue.min);
    let maxMemory = Number(memSlider.max);
    let defaultMemory = Number(memValue.value);
    // 暂定上限只限制当前显示和提交值，保留用户输入以便按真实内存重新校验。
    let requestedMemory = parseInt(localStorage.getItem('memAlloc'), 10);
    function syncMemoryAllocation({ updateInput = true, save = true } = {}) {
      const requested = Number.isFinite(requestedMemory) ? requestedMemory : defaultMemory;
      const value = String(Math.min(maxMemory, Math.max(minMemory, requested)));
      memSlider.value = value;
      if (updateInput) memValue.value = value;
      if (save) localStorage.setItem('memAlloc', value);
    }
    syncMemoryAllocation({ save: false });

    memSlider.addEventListener('input', () => {
      requestedMemory = Number(memSlider.value);
      syncMemoryAllocation();
    });
    memValue.addEventListener('input', () => {
      const value = Math.trunc(memValue.valueAsNumber);
      if (!Number.isFinite(value)) return;
      requestedMemory = value;
      syncMemoryAllocation({ updateInput: false });
    });
    memValue.addEventListener('change', () => {
      const value = Math.trunc(memValue.valueAsNumber);
      requestedMemory = Number.isFinite(value) ? value : 4096;
      syncMemoryAllocation();
    });

    (async () => {
      try {
        const tauri = await waitForTauri();
        const totalMB = await tauri.core.invoke('get_system_memory');
        if (!Number.isSafeInteger(totalMB) || totalMB < minMemory) {
          throw new Error('系统内存上限无效');
        }
        maxMemory = totalMB;
        defaultMemory = Math.max(1024, Math.floor(totalMB / 2));
        memSlider.max = String(maxMemory);
        memValue.max = String(maxMemory);
        syncMemoryAllocation();
        if (sliderLabels) {
          const labels = sliderLabels.querySelectorAll('span');
          if (labels.length >= 3) {
            labels[0].textContent = minMemory + 'MB';
            labels[1].textContent = Math.max(minMemory, Math.floor(totalMB / 2)) + 'MB';
            labels[2].textContent = maxMemory + 'MB';
          }
        }
        console.log(`💾 系统内存：${totalMB}MB`);
      } catch (e) {
        console.log('⚠️ 无法获取系统内存:', e.message);
      }
    })();
  }
  initJvmArgsSettings();

  // Java 模式切换（自动/手动）
  const javaModeAuto = document.getElementById('javaModeAuto');
  const javaModeManual = document.getElementById('javaModeManual');
  const javaAutoDesc = document.getElementById('javaAutoDesc');
  const javaManualControls = document.getElementById('javaManualControls');
  let javaSelectionRevision = 0;

  function setJavaMode(mode) {
    javaSelectionRevision++;
    localStorage.setItem('javaMode', mode);
    if (mode === 'auto') {
      javaModeAuto?.classList.add('active');
      javaModeManual?.classList.remove('active');
      if (javaAutoDesc) javaAutoDesc.style.display = '';
      if (javaManualControls) javaManualControls.style.display = 'none';
    } else {
      javaModeAuto?.classList.remove('active');
      javaModeManual?.classList.add('active');
      if (javaAutoDesc) javaAutoDesc.style.display = 'none';
      if (javaManualControls) javaManualControls.style.display = '';
    }
  }

  const savedJavaMode = localStorage.getItem('javaMode') || 'auto';
  setJavaMode(savedJavaMode);

  javaModeAuto?.addEventListener('click', () => {
    setJavaMode('auto');
    refreshJavaRecommendationDisplay();
  });
  javaModeManual?.addEventListener('click', () => {
    setJavaMode('manual');
    refreshJavaRecommendationDisplay();
  });

  const javaBrowseBtn = document.getElementById('javaBrowseBtn');
  const javaPathDisplay = document.getElementById('javaPathDisplay');

  function confirmSelectedJava(path, revision) {
    return confirmJavaExecutable(path, () => revision === javaSelectionRevision);
  }

  if (javaBrowseBtn && javaPathDisplay) {
    javaBrowseBtn.addEventListener('click', async () => {
      const revision = ++javaSelectionRevision;
      try {
        const tauri = await waitForTauri();
        const selected = await tauri.dialog.open({
          title: '选择 Java 所在的 bin 文件夹',
          directory: true,
        });
        if (typeof selected !== 'string' || !selected || revision !== javaSelectionRevision) return;
        const javaPath = selected.replace(/[\\/]+$/, '') + '\\java.exe';
        const verified = await confirmSelectedJava(javaPath, revision);
        if (!verified || revision !== javaSelectionRevision) return;
        localStorage.setItem('selectedJavaPath', verified.path);
        refreshJavaRecommendationDisplay();
      } catch (error) {
        if (revision === javaSelectionRevision) {
          showToast('无法确认所选 Java：' + sanitizeUiError(error), 'error', 8000);
        }
      }
    });
  }

  // Java 路径 - 自动查找按钮
  const javaAutoBtn = document.getElementById('javaAutoBtn');
  const javaResults = document.getElementById('javaResults');
  const javaResultsList = document.getElementById('javaResultsList');
  const javaResultsToggle = document.getElementById('javaResultsToggle');
  const javaCount = document.getElementById('javaCount');

  function isInstanceCacheReady() {
    const gameDir = localStorage.getItem('gameDir') || '';
    return typeof instancesCacheGameDir !== 'undefined'
      && instancesCacheGameDir === gameDir;
  }

  // 实例名可能是整合包名称，Java 推荐必须读取实例记录中的真实游戏版本。
  function resolveRecommendedJavaMajor() {
    if (!isInstanceCacheReady()) return null;
    const selectedName = document.getElementById('versionSelector')?.value
      || localStorage.getItem('selectedVersion')
      || '';
    const cache = typeof instancesCache !== 'undefined' && Array.isArray(instancesCache)
      ? instancesCache
      : [];
    const instance = cache.find(item => item.name === selectedName);
    if (!instance || (!instance.mc_version && !instance.java_major)) return null;
    return getRequiredJavaMajor(instance.mc_version, instance.java_major);
  }
  function cachedJavaSupportsRecommended() {
    const major = resolveRecommendedJavaMajor();
    if (major === null) return true;
    return getCachedJavaList().some(java => !java?.requires_confirmation
      && Number(java?.major) === major && java?.is_64_bit === true);
  }

  function setJavaResultsOpen(open) {
    javaResults.classList.toggle('open', open);
    // 折叠时列表只缩小视觉高度，必须同时移出键盘焦点顺序。
    javaResultsList.inert = !open;
    javaResultsToggle?.setAttribute('aria-expanded', String(open));
  }

  function renderJavaList(javas, selectedPath) {
    const recommendedMajor = resolveRecommendedJavaMajor();
    javaCount.textContent = javas.length;
    javaResults.classList.add('has-results');
    javaResultsList.innerHTML = '';

    javas.forEach(java => {
      const item = document.createElement('button');
      item.type = 'button';
      item.className = 'java-result-item' + (java.path === selectedPath ? ' selected' : '');
      item.dataset.javaPath = java.path;
      item.setAttribute('aria-pressed', String(java.path === selectedPath));
      item.setAttribute('aria-label', `选择 Java 路径 ${java.path}`);
      const needsConfirmation = java.requires_confirmation === true;
      const isRecommended = !needsConfirmation && recommendedMajor !== null
        && Number(java.major) === recommendedMajor && java.is_64_bit === true;
      let versionLabel = `Java ${java.major}`;
      if (needsConfirmation) {
        versionLabel = Number(java.major) > 0 ? `${versionLabel} · 未验证` : '未验证';
      }
      const shortPath = java.path.split('\\').slice(-3).join('\\');
      item.innerHTML = `
        <span class="java-result-path" title="${escapeHtml(java.path)}">${escapeHtml(shortPath)}</span>
        <span class="java-ver-badge ${isRecommended ? 'recommended' : ''}">
          ${escapeHtml(versionLabel)}
        </span>
      `;
      item.addEventListener('click', async () => {
        const revision = ++javaSelectionRevision;
        let selected = java;
        if (needsConfirmation) {
          try {
            selected = await confirmSelectedJava(java.path, revision);
            if (!selected || revision !== javaSelectionRevision) return;
          } catch (error) {
            if (revision === javaSelectionRevision) {
              showToast('无法确认所选 Java：' + sanitizeUiError(error), 'error', 8000);
            }
            return;
          }
        }
        setJavaMode('manual');
        javaPathDisplay.textContent = selected.path;
        javaPathDisplay.title = selected.path;
        javaResultsList.querySelectorAll('.java-result-item').forEach(button => {
          // 确认路径期间搜索可能刚刷新列表，按路径标记新行。
          const isSelected = button.dataset.javaPath === java.path;
          button.classList.toggle('selected', isSelected);
          button.setAttribute('aria-pressed', String(isSelected));
          if (isSelected && needsConfirmation) {
            const badge = button.querySelector('.java-ver-badge');
            if (badge) badge.textContent = 'Java ' + selected.major;
          }
        });
        setJavaResultsOpen(false);
        javaResultsToggle?.focus();
        localStorage.setItem('selectedJavaPath', selected.path);
      });
      javaResultsList.appendChild(item);
    });
  }

  function refreshJavaRecommendationDisplay() {
    if (!javaPathDisplay) return;
    const isManual = localStorage.getItem('javaMode') === 'manual';
    const selectedPath = localStorage.getItem(isManual ? 'selectedJavaPath' : 'recommendedJavaPath') || '';
    const javas = getCachedJavaList();
    if (javas.length === 0) {
      javaPathDisplay.textContent = (isManual && selectedPath) || '未选择';
      javaPathDisplay.title = isManual ? selectedPath : '';
      javaResultsList.innerHTML = '';
      javaCount.textContent = '0';
      javaResults.classList.remove('has-results');
      setJavaResultsOpen(false);
      return;
    }
    try {
      const activePath = isManual
        ? selectedPath
        : selectJavaSearchPath(javas, resolveRecommendedJavaMajor(), true, selectedPath, 'auto');
      javaPathDisplay.textContent = activePath || '未选择';
      javaPathDisplay.title = activePath;
      renderJavaList(javas, activePath);
    } catch (err) {
      console.warn('[java] 刷新推荐显示失败:', err);
    }
  }

  refreshJavaRecommendationDisplay();

  let activeJavaSearch = null;
  function finishJavaSearch(search) {
    if (activeJavaSearch !== search) return false;
    activeJavaSearch = null;
    javaAutoBtn.textContent = '全盘查找';
    return true;
  }

  function cancelJavaSearch() {
    const search = activeJavaSearch;
    if (!search || !finishJavaSearch(search)) return;
    if (search.tauri) {
      search.tauri.core.invoke('cancel_find_java', { searchId: search.id })
        .catch(error => console.warn('[java] 取消查找失败:', error));
    }
  }

  const searchJava = async (background = false) => {
    if (!javaAutoBtn || !javaPathDisplay || activeJavaSearch) return;
    const gameDir = localStorage.getItem('gameDir') || '';
    const search = { id: createUiTaskId('java-scan'), gameDir, background, tauri: null };
    activeJavaSearch = search;
    if (!background) javaAutoBtn.textContent = '取消查找';
    const initialMode = localStorage.getItem('javaMode') || 'auto';
    const initialPath = localStorage.getItem(initialMode === 'manual' ? 'selectedJavaPath' : 'recommendedJavaPath') || '';
    const revision = javaSelectionRevision;
    try {
      const tauri = await waitForTauri();
      if (activeJavaSearch !== search || (localStorage.getItem('gameDir') || '') !== gameDir) return;
      search.tauri = tauri;
      const found = await tauri.core.invoke('find_java', {
        gameDir, deepScan: !background, searchId: search.id,
      });
      if (activeJavaSearch !== search || (localStorage.getItem('gameDir') || '') !== gameDir) return;
      if (!Array.isArray(found)) throw new Error('Java 搜索返回了无效的结果');

      let javas = found;
      if (background) {
        // 快查只更新访问到的路径，保留全盘查找发现的运行环境。
        const byPath = new Map(getCachedJavaList(gameDir).map(java => [java.path, java]));
        for (const java of found) byPath.set(java.path, java);
        javas = [...byPath.values()];
      }
      saveCachedJavaList(javas, gameDir);
      if (revision !== javaSelectionRevision) {
        refreshJavaRecommendationDisplay();
        return;
      }
      const recommendedMajor = resolveRecommendedJavaMajor();
      const selectedPath = selectJavaSearchPath(javas, recommendedMajor, background, initialPath, initialMode);
      javaPathDisplay.textContent = selectedPath || (javas.length ? '未选择' : '未找到 Java');
      javaPathDisplay.title = selectedPath;
      if (javas.length) {
        renderJavaList(javas, selectedPath);
        if (!background) setJavaResultsOpen(true);
      } else {
        javaResultsList.innerHTML = '';
        javaCount.textContent = '0';
        javaResults.classList.remove('has-results');
        setJavaResultsOpen(false);
      }
    } catch (e) {
      if (activeJavaSearch !== search || (localStorage.getItem('gameDir') || '') !== gameDir) return;
      if (!background) showToast('全盘查找失败：' + sanitizeUiError(e), 'error', 8000);
      else console.warn('[java] 后台查找失败:', e);
    } finally {
      if (finishJavaSearch(search) && (localStorage.getItem('gameDir') || '') !== gameDir) {
        refreshJavaRecommendationDisplay();
        if (!cachedJavaSupportsRecommended()) searchJava(true);
      }
    }
  };
  if (javaAutoBtn && javaPathDisplay) {
    javaAutoBtn.addEventListener('click', () => {
      const cancelFullScan = activeJavaSearch?.background === false
        && activeJavaSearch.gameDir === (localStorage.getItem('gameDir') || '');
      cancelJavaSearch();
      if (!cancelFullScan) searchJava(false);
    });

    if (!cachedJavaSupportsRecommended()) {
      searchJava(true);
    }
  }

  document.addEventListener('oaoi:instances-loaded', (event) => {
    const gameDir = localStorage.getItem('gameDir') || '';
    if ((event.detail?.gameDir || '') !== gameDir) return;
    if (activeJavaSearch && activeJavaSearch.gameDir !== gameDir) cancelJavaSearch();
    refreshJavaRecommendationDisplay();
    if (!cachedJavaSupportsRecommended()) searchJava(true);
  });
  document.addEventListener('oaoi:java-runtime-selected', (event) => {
    if (event.detail?.gameDir === (localStorage.getItem('gameDir') || '')) {
      refreshJavaRecommendationDisplay();
    }
  });
  document.getElementById('versionSelector')?.addEventListener('change', refreshJavaRecommendationDisplay);

  if (javaResultsToggle && javaResults) {
    javaResultsToggle.addEventListener('click', () => {
      setJavaResultsOpen(!javaResults.classList.contains('open'));
    });
  }


  document.querySelectorAll('.set-left-tab').forEach(tab => {
    tab.addEventListener('click', () => {
      document.querySelectorAll('.set-left-tab').forEach(t => t.classList.remove('active'));
      tab.classList.add('active');
      const target = tab.dataset.setTab;
      document.getElementById('setTabPerf').style.display = target === 'perf' ? '' : 'none';
      document.getElementById('setTabAi').style.display   = target === 'ai'   ? '' : 'none';
    });
  });

  initAiSettings();
  return startMsAccountServices;
}

function initAiSettings() {
  const apiKeyInput  = document.getElementById('aiApiKey');
  const apiUrlInput  = document.getElementById('aiApiUrl');
  const modelInput   = document.getElementById('aiModel');
  const testBtn      = document.getElementById('aiTestBtn');
  const testResult   = document.getElementById('aiTestResult');
  if (!apiKeyInput) return;
  let testRequestId = 0;
  let testController = null;

  apiKeyInput.value = localStorage.getItem('ai_api_key') || '';
  apiUrlInput.value = localStorage.getItem('ai_api_url') || '';
  modelInput.value  = localStorage.getItem('ai_model') || '';

  function invalidateTest() {
    testRequestId++;
    if (testController) testController.abort();
    testController = null;
    if (testBtn) testBtn.disabled = false;
  }

  for (const [input, storageKey] of [
    [apiKeyInput, 'ai_api_key'], [apiUrlInput, 'ai_api_url'], [modelInput, 'ai_model'],
  ]) {
    let savedValue = input.value.trim();
    input.addEventListener('input', () => {
      const value = input.value.trim();
      localStorage.setItem(storageKey, value);
      if (value === savedValue) return;
      savedValue = value;
      invalidateTest();
      localStorage.setItem('ai_enabled', 'false');
      testResult.textContent = '配置已更改，请测试连接后重新启用';
      testResult.style.color = 'var(--text-mid)';
      const dcBtn = document.getElementById('aiDisconnectBtn');
      if (dcBtn) dcBtn.style.display = 'none';
    });
  }

  if (testBtn) {
    testBtn.addEventListener('click', async () => {
      const key   = apiKeyInput.value.trim();
      const url   = apiUrlInput.value.trim();
      const model = modelInput.value.trim();
      if (!key) { testResult.textContent = '请先填写 API Key'; testResult.style.color = '#ef4444'; return; }
      if (!url) { testResult.textContent = '请先填写 API 地址'; testResult.style.color = '#ef4444'; return; }

      const requestId = ++testRequestId;
      if (testController) testController.abort();
      const controller = new AbortController();
      testController = controller;
      testResult.textContent = '测试中...';
      testResult.style.color = 'var(--text-mid)';
      testBtn.disabled = true;

      try {
        const resp = await callAiApi(key, url, model, '你好，请回复"连接成功"四个字。', controller.signal);
        if (requestId !== testRequestId) return;
        if (resp) {
          testResult.textContent = '连接成功：' + resp.substring(0, 30);
          testResult.style.color = '#22c55e';
          localStorage.setItem('ai_enabled', 'true');
          showDisconnectBtn();
        } else {
          testResult.textContent = '无响应';
          testResult.style.color = '#ef4444';
        }
      } catch (e) {
        if (requestId !== testRequestId) return;
        const errMsg = typeof e === 'string' ? e : (e.message || JSON.stringify(e) || '连接失败');
        testResult.textContent = errMsg;
        testResult.style.color = '#ef4444';
        console.error('[AI Test]', e);
      } finally {
        if (requestId === testRequestId) {
          testController = null;
          testBtn.disabled = false;
        }
      }
    });
  }

  function showDisconnectBtn() {
    let dcBtn = document.getElementById('aiDisconnectBtn');
    if (!dcBtn) {
      dcBtn = document.createElement('button');
      dcBtn.id = 'aiDisconnectBtn';
      dcBtn.textContent = '断开连接';
      dcBtn.style.cssText = 'margin-left:8px;padding:6px 16px;border:1px solid #f472b6;border-radius:10px;background:transparent;color:#e84574;font-size:12px;font-weight:600;cursor:pointer;transition:all 0.2s;';
      dcBtn.onmouseenter = () => { dcBtn.style.background = '#fce4ec'; };
      dcBtn.onmouseleave = () => { dcBtn.style.background = 'transparent'; };
      testBtn.parentNode.insertBefore(dcBtn, testBtn.nextSibling);
    }
    dcBtn.style.display = '';
    dcBtn.textContent = '断开连接';
    dcBtn.onclick = () => {
      invalidateTest();
      localStorage.setItem('ai_enabled', 'false');
      testResult.textContent = '已断开（数据已保留，点击测试连接可重新启用）';
      testResult.style.color = 'var(--text-mid)';
      dcBtn.style.display = 'none';
    };
  }

  if (apiKeyInput.value && apiUrlInput.value) {
    const enabled = localStorage.getItem('ai_enabled') !== 'false';
    if (enabled) {
      testResult.textContent = '已配置';
      testResult.style.color = '#22c55e';
    } else {
      testResult.textContent = '已断开（点击测试连接可重新启用）';
      testResult.style.color = 'var(--text-mid)';
    }
    showDisconnectBtn();
    if (!enabled) document.getElementById('aiDisconnectBtn').style.display = 'none';
  }
}

async function callAiApi(apiKey, apiUrl, model, userMessage, signal) {
  if (signal?.aborted) throw new Error('Aborted');

  const tauri = await waitForTauri();
  // 等待桥接期间可能已取消，不能再启动后台请求。
  if (signal?.aborted) throw new Error('Aborted');
  const requestId = `ai-${Date.now()}-${Math.random().toString(36).slice(2)}`;
  const request = tauri.core.invoke('call_ai_api', {
    apiKey,
    apiUrl,
    model: model || 'gpt-3.5-turbo',
    userMessage,
    requestId
  });

  if (!signal) return request;

  const cancelBackend = () => {
    tauri.core.invoke('cancel_ai_api', { requestId }).catch(() => {});
  };
  let abortHandler;
  const abortPromise = new Promise((_, reject) => {
    abortHandler = () => {
      cancelBackend();
      reject(new Error('Aborted'));
    };
    signal.addEventListener('abort', abortHandler, { once: true });
    // 订阅前已经取消也通过竞争收尾，保留对底层请求拒绝的处理。
    if (signal.aborted) abortHandler();
  });

  try {
    return await Promise.race([request, abortPromise]);
  } finally {
    if (abortHandler) signal.removeEventListener('abort', abortHandler);
  }
}
