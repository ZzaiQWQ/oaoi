function moveViewportModals() {
  // 视口弹窗脱离页面缩放容器，避免窗口放大后二次放大高度。
  ['newInstanceModal', 'modpackVersionModal', 'crashModal', 'firstLaunchModal'].forEach((id) => {
    const modal = document.getElementById(id);
    if (modal && modal.parentElement !== document.body) {
      document.body.appendChild(modal);
    }
  });
}

document.addEventListener('DOMContentLoaded', async () => {
  const criticalInitFailures = [];
  const initCritical = async (label, initializer) => {
    try {
      return await initializer();
    } catch (error) {
      criticalInitFailures.push(label);
      console.error(`${label}初始化失败:`, error);
    }
  };

  function autoScale() {
    const baseW = 800, baseH = 480;
    const winW = window.innerWidth;
    const winH = window.innerHeight;

    const scale = Math.min(winW / baseW, winH / baseH);
    const uiScale = Math.max(0.55, Math.min(1, scale));
    document.documentElement.style.setProperty('--app-ui-scale', uiScale.toFixed(4));
    document.documentElement.style.setProperty('--app-modal-scale', Math.min(1, scale).toFixed(4));

    const container = document.getElementById('app-scale-container');
    if (container) {
      container.style.width = (winW / scale) + 'px';
      container.style.height = (winH / scale) + 'px';
      container.style.transformOrigin = 'top left';
      container.style.transform = `scale(${scale})`;
    }
  }
  window.addEventListener('resize', autoScale);
  autoScale();

  moveViewportModals();


  await initCritical('窗口控制', initWindowControls);

  const sakuraContainer = document.getElementById('sakuraContainer');
  if (sakuraContainer) {
    const sakuraEnabled = localStorage.getItem('diy_sakuraEnabled');
    if (sakuraEnabled !== 'false') {
      const count = parseInt(localStorage.getItem('diy_sakuraCount')) || 15;
      window._sakuraInstance = new SakuraPetals(sakuraContainer, count);
    } else {
      sakuraContainer.style.display = 'none';
    }
  }

  await initCritical('导航', initNavigation);
  try { initP2PLink(); } catch (e) { console.error('联机工具初始化失败:', e); }
  try { initAboutPage(); } catch (e) { console.error('关于页初始化失败:', e); }

  let accountWritesPending = true;
  setMsAccountUpdatePending(true);
  try {
    const tauri = await waitForTauri();
    const status = await tauri.core.invoke('get_update_startup_status');
    accountWritesPending = status?.pending !== false;
    setMsAccountUpdatePending(accountWritesPending);
  } catch (error) {
    console.warn('[update] 读取启动确认状态失败:', error);
  }

  try {
    await initMsAccountStore();
  } catch {
    showToast('无法读取已保存的正版账号，原记录已保留。', 'error');
  }

  await initCritical('游戏状态监听', initGameLifecycleListeners);
  await initCritical('启动按钮', initLaunchButton);
  try { initNewsHoverEffects(); } catch (e) { console.error('新闻卡片初始化失败:', e); }
  await initCritical('版本下拉', initVersionDropdown);

  const startMsAccountServices = await initCritical('设置页', initSettings);

  await initCritical('下载页', initDownloadPage);
  await initCritical('整合包拖拽', initModpackDrop);

  await initCritical('版本详情', initInstanceDetailPage);

  await initCritical('首次启动检查', checkFirstLaunch);

  await new Promise(resolve => requestAnimationFrame(resolve));
  await initCritical('DIY页', initDiyPage);

  const startAccountServices = async () => {
    try {
      await migrateMsAccountStore();
    } catch {
      showToast('旧版正版账号暂未完成迁移，原记录已保留。', 'warn');
    }
    void startMsAccountServices?.();
  };
  let updateRetryDelay = 2000;
  const confirmStartup = async () => {
    try {
      const tauri = await waitForTauri();
      const cleanupWarning = await tauri.core.invoke('confirm_update_health');
      if (cleanupWarning) console.warn('[update] 上次更新仍有文件待清理:', cleanupWarning);
    } catch (e) {
      console.warn('[update] 确认更新健康状态失败:', e);
      if (accountWritesPending) {
        setMsAccountUpdatePending(true, e?.message || String(e || '更新确认暂不可用'));
        setTimeout(() => void confirmStartup(), updateRetryDelay);
        updateRetryDelay = Math.min(updateRetryDelay * 2, 30000);
        return;
      }
    }
    accountWritesPending = false;
    setMsAccountUpdatePending(false);
    await startAccountServices();
  };

  // 关键模块未就绪时保留更新回退能力。普通启动可独立开启账号服务。
  if (criticalInitFailures.length === 0) {
    await confirmStartup();
  } else {
    console.error('[update] 关键模块初始化失败，拒绝确认更新健康状态:', criticalInitFailures);
    if (accountWritesPending) {
      setMsAccountUpdatePending(true, '启动器未能完成本次更新检查，请重新打开启动器。');
    } else {
      await startAccountServices();
    }
  }

  setTimeout(() => {
    checkForUpdates().catch(e => console.warn('[update] 检查更新失败:', e));
  }, 2000);

  updateVersionBadge().catch(e => console.warn('[version] 读取版本失败:', e));

  console.log('🌸 oaoi 启动器已加载！');
});

let updateCheckInFlight = false;

async function checkForUpdates({ manual = false } = {}) {
  if (updateCheckInFlight) return;
  updateCheckInFlight = true;
  const button = document.getElementById('checkForUpdatesBtn');
  if (button) {
    button.disabled = true;
    button.textContent = '正在检查…';
  }
  try {
    await runUpdateCheck(manual);
  } catch (error) {
    if (!manual) throw error;
    showToast('检查更新失败：' + sanitizeUiError(error), 'error', 8000);
  } finally {
    updateCheckInFlight = false;
    if (button) {
      button.disabled = false;
      button.textContent = '检查更新';
    }
  }
}

async function runUpdateCheck(manual) {
  const tauri = await waitForTauri();
  const currentVersion = await tauri.core.invoke('get_app_version');
  const manifest = await fetchUpdateManifest(tauri);
  if (!manifest?.version || !manifest.url) throw new Error('更新清单缺少版本或下载地址');
  if (manifest.newer_than_current !== true) {
    if (manual) showToast(`当前已是最新版本 ${currentVersion}`, 'info');
    return;
  }

  const skipped = sessionStorage.getItem('update_skip_version');
  if (!manual && skipped === manifest.version) return;

  const notes = manifest.notes ? `\n\n${manifest.notes}` : '';
  const confirmed = await showConfirm(
    `发现新版本 ${manifest.version}，当前版本 ${currentVersion}。${notes}`,
    {
      title: '发现更新',
      confirmText: '立即更新',
      cancelText: '稍后',
      kind: 'info',
      dialogClass: 'oaoi-update-confirm',
    }
  );
  if (!confirmed) {
    sessionStorage.setItem('update_skip_version', manifest.version);
    return;
  }

  showToast('正在下载更新，完成后会自动重启...', 'info', 15000);
  let unlisten;
  try {
    unlisten = await tauri.event?.listen('update-waiting-for-file-tasks', ({ payload }) => {
      showToast(payload?.message || '等待安装与文件操作结束，随后会自动重启', 'info', 15000);
    });
  } catch (error) {
    console.warn('[update] 监听等待提示失败:', error);
  }
  try {
    await tauri.core.invoke('install_update', {
      version: manifest.version,
      url: manifest.url,
      mirrorUrl: manifest.mirror_url || null,
      sha256: manifest.sha256 || ''
    });
  } catch (e) {
    const msg = typeof e === 'string' ? e : (e.message || JSON.stringify(e) || '更新失败');
    showToast(`更新失败：${msg}`, 'error', 12000);
    console.error('[update] install failed:', e);
  } finally {
    try {
      await unlisten?.();
    } catch (error) {
      console.warn('[update] 清理等待提示失败:', error);
    }
  }
}

async function updateVersionBadge() {
  const badge = document.getElementById('appVersionBadge');
  if (!badge) return;
  const tauri = await waitForTauri();
  const version = await tauri.core.invoke('get_app_version');
  badge.textContent = `v${version}`;
}

async function fetchUpdateManifest(tauri) {
  return await tauri.core.invoke('get_update_manifest');
}

async function checkFirstLaunch() {
  if (localStorage.getItem('gameDir')) return;

  const modal = document.getElementById('firstLaunchModal');
  const dirDisplay = document.getElementById('firstLaunchDirDisplay');
  const dirError = document.getElementById('firstLaunchDirError');
  const dirBtn = document.getElementById('firstLaunchDirBtn');
  const confirmBtn = document.getElementById('firstLaunchConfirmBtn');
  if (!modal || modal.open) return;

  modal.classList.remove('hidden');
  // 必须确认游戏目录才能结束首次设置，Escape 不会跳过此步骤。
  showAppModal(modal, '首次选择游戏目录', () => {});
  let selectedDir = '';

  function showDirError(error) {
    if (dirError) {
      dirError.textContent = String(error?.message || error || '');
      dirError.hidden = !error;
    }
    if (error) {
      selectedDir = '';
      dirDisplay.textContent = '请选择目录';
      dirDisplay.classList.remove('selected');
      confirmBtn.disabled = true;
    }
  }

  dirBtn.addEventListener('click', async () => {
    if (dirBtn.disabled) return;
    dirBtn.disabled = true;
    confirmBtn.disabled = true;
    try {
      const tauri = await waitForTauri();
      const selected = await tauri.dialog.open({ title: '选择游戏安装目录', directory: true });
      if (selected) {
        selectedDir = await validateSelectedGameDirectory(tauri, selected);
        showDirError('');
        dirDisplay.textContent = selectedDir;
        dirDisplay.classList.add('selected');
      }
    } catch (error) {
      showDirError(error);
    } finally {
      dirBtn.disabled = false;
      confirmBtn.disabled = !selectedDir;
    }
  });

  confirmBtn.addEventListener('click', async () => {
    if (!selectedDir || confirmBtn.disabled) return;
    dirBtn.disabled = true;
    confirmBtn.disabled = true;
    try {
      // 用户可能在选择后更换了目录内容，保存前再次核对最终路径。
      selectedDir = await validateSelectedGameDirectory(await waitForTauri(), selectedDir);
      localStorage.setItem('gameDir', selectedDir);
    } catch (error) {
      showDirError(error);
      return;
    } finally {
      dirBtn.disabled = false;
      confirmBtn.disabled = !selectedDir;
    }
    if (modal.open) modal.close();
    modal.classList.add('hidden');
    const gameDirDisplay = document.getElementById('gameDirDisplay');
    if (gameDirDisplay) {
      gameDirDisplay.textContent = selectedDir;
      gameDirDisplay.title = selectedDir;
    }
    if (typeof syncGameDirSummary === 'function') syncGameDirSummary(selectedDir);
    try {
      if (typeof loadInstalledVersions === 'function') await loadInstalledVersions();
    } catch (err) {
      console.warn('首次选择目录后刷新版本列表失败:', err);
    }
  });
}
