async function initModpackDrop() {
  const overlay = document.getElementById('modpackDropOverlay');
  const pill = document.getElementById('modpackDropPill');
  if (!overlay || !pill) return;
  pill.setAttribute('data-no-drag', '');
  pill.addEventListener('mousedown', (event) => {
    event.preventDefault();
    event.stopPropagation();
  });
  pill.addEventListener('click', (event) => {
    event.stopPropagation();
  });
  let activeDropId = '';
  let hideTimer = null;
  let cleanupTimer = null;
  let receiveTimer = null;

  function setOverlayText(title, desc, icon = '📦') {
    const iconEl = overlay.querySelector('.drop-icon');
    const titleEl = overlay.querySelector('.drop-title');
    const descEl = overlay.querySelector('.drop-desc');
    if (iconEl) iconEl.textContent = icon;
    if (titleEl) titleEl.textContent = title;
    if (descEl) descEl.textContent = desc;
  }

  function showDropOverlay(mode, fileName = '') {
    if (receiveTimer) {
      clearTimeout(receiveTimer);
      receiveTimer = null;
    }
    overlay.classList.toggle('is-received', mode === 'received' || mode === 'blocked');
    overlay.classList.add('is-visible');
    overlay.style.visibility = 'visible';
    overlay.style.opacity = '1';
    if (mode === 'received') {
      setOverlayText('正在导入整合包', fileName || '后台开始处理整合包', '✓');
    } else if (mode === 'blocked' || mode === 'blocked-hover') {
      setOverlayText('请先选择游戏目录', '整合包尚未开始导入', '!');
    } else {
      setOverlayText('松开以导入整合包', '支持 CurseForge (.zip) 和 Modrinth (.mrpack)', '📦');
    }
  }

  function hideDropOverlay(delay = 0) {
    if (receiveTimer) clearTimeout(receiveTimer);
    receiveTimer = setTimeout(() => {
      overlay.classList.remove('is-visible', 'is-received');
      overlay.style.visibility = 'hidden';
      overlay.style.opacity = '0';
      receiveTimer = null;
    }, delay);
  }

  function clearDropTimers() {
    if (hideTimer) {
      clearTimeout(hideTimer);
      hideTimer = null;
    }
    if (cleanupTimer) {
      clearTimeout(cleanupTimer);
      cleanupTimer = null;
    }
  }

  function hidePillLater(dropId, delay) {
    clearDropTimers();
    hideTimer = setTimeout(() => {
      if (activeDropId !== dropId) return;
      pill.style.animation = 'dropPillSlideOut 0.3s ease forwards';
      cleanupTimer = setTimeout(() => {
        if (activeDropId !== dropId) return;
        pill.style.display = 'none';
        pill.innerHTML = '';
      }, 300);
    }, delay);
  }

  const tauri = await waitForTauri();
  const pageEventUnlisteners = [];
  const listenPageEvent = async (eventName, handler) => {
    try {
      const unlisten = await tauri.event.listen(eventName, handler);
      pageEventUnlisteners.push(unlisten);
      return unlisten;
    } catch (error) {
      const cleanup = await Promise.allSettled(pageEventUnlisteners.splice(0).map(async unlisten => unlisten()));
      for (const result of cleanup) {
        if (result.status === 'rejected') console.warn('[modpack-drop] 清理页面监听器失败:', result.reason);
      }
      throw error;
    }
  };
  let dragDepth = 0;
  let dragHoverTimer = null;

  function hasDraggedFiles(event) {
    const types = event.dataTransfer?.types;
    return !!types && Array.from(types).includes('Files');
  }

  function scheduleDragOverlayHide(delay = 260) {
    if (dragHoverTimer) clearTimeout(dragHoverTimer);
    dragHoverTimer = setTimeout(() => {
      dragHoverTimer = null;
      dragDepth = 0;
      if (!overlay.classList.contains('is-received')) hideDropOverlay();
    }, delay);
  }

  function keepDragOverlayVisible() {
    if (overlay.classList.contains('is-received')) return;
    if (dragHoverTimer) {
      clearTimeout(dragHoverTimer);
      dragHoverTimer = null;
    }
    showDropOverlay(localStorage.getItem('gameDir') ? 'ready' : 'blocked-hover');
    scheduleDragOverlayHide(420);
  }

  document.addEventListener('dragenter', (event) => {
    if (!hasDraggedFiles(event)) return;
    event.preventDefault();
    dragDepth += 1;
    keepDragOverlayVisible();
  }, true);

  document.addEventListener('dragover', (event) => {
    if (!hasDraggedFiles(event)) return;
    event.preventDefault();
    keepDragOverlayVisible();
  }, true);

  document.addEventListener('dragleave', (event) => {
    if (!hasDraggedFiles(event)) return;
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) scheduleDragOverlayHide(180);
  }, true);

  document.addEventListener('drop', (event) => {
    if (!hasDraggedFiles(event)) return;
    event.preventDefault();
    scheduleDragOverlayHide(0);
  }, true);

  await listenPageEvent('modpack-drag-enter', () => {
    dragDepth = Math.max(1, dragDepth);
    keepDragOverlayVisible();
  });
  await listenPageEvent('modpack-drag-leave', () => {
    dragDepth = 0;
    scheduleDragOverlayHide(220);
  });

  const dropQueue = [];
  let dropQueueRunning = false;

  async function processDroppedModpack(job) {
    const { filePath, gameDir, javaPath, javaMode, useMirror, accountUuid } = job;
    const displayName = filePath.split(/[/\\]/).pop() || '整合包';
    if (!String(gameDir || '').trim()) {
      showDropOverlay('blocked');
      hideDropOverlay(2200);
      showToast('请先选择游戏目录，再导入整合包', 'warn');
      return;
    }
    if (!acquireInstallEventName(displayName, gameDir)) {
      showToast(`同名安装任务正在进行: ${displayName}`, 'warn');
      return;
    }
    const dlId = createUiTaskId('droppill');
    dragDepth = 0;
    if (dragHoverTimer) {
      clearTimeout(dragHoverTimer);
      dragHoverTimer = null;
    }
    showDropOverlay('received', displayName);
    hideDropOverlay(900);
    activeDropId = dlId;
    clearDropTimers();

    pill.className = 'drop-pill';
    pill.setAttribute('data-no-drag', '');
    pill.dataset.dropId = dlId;
    pill.style.display = 'block';
    pill.style.animation = '';
    pill.innerHTML = `
      <div class="drop-pill-header">
        <div class="drop-pill-title">
          <span class="drop-pill-icon">📦</span>
          <span id="${dlId}-name">${escapeHtml(displayName)}</span>
        </div>
        <button class="dl-cancel-btn" id="${dlId}-cancel" type="button" title="取消安装" disabled>✕</button>
        <button class="drop-pill-expand" type="button" aria-haspopup="dialog">查看详情 ›</button>
      </div>
      <div class="drop-pill-status" id="${dlId}-status">准备中...</div>
      <div class="drop-pill-bar-wrap">
        <div class="drop-pill-bar" id="${dlId}-bar"></div>
      </div>
    `;

    const stagesData = document.createElement('div');
    stagesData.id = `${dlId}-stages`;
    stagesData.className = 'dl-progress-stages';
    stagesData.style.display = 'none';
    pill.appendChild(stagesData);

    pill.onclick = (event) => {
      event.preventDefault();
      event.stopPropagation();
      openDownloadDetail(dlId, displayName, stagesData);
    };

    const statusEl = document.getElementById(`${dlId}-status`);
    const barEl = document.getElementById(`${dlId}-bar`);
    const cancelBtn = document.getElementById(`${dlId}-cancel`);
    let unlisten = null;
    let installFlow = null;
    let terminalSettled = false;
    let resolveTerminal = null;
    // 队列只等待后端明确终态，长时间没有进度事件也不能擅自取消安装。
    const terminalPromise = new Promise(resolve => {
      resolveTerminal = resolve;
    });

    cancelBtn?.addEventListener('click', async (event) => {
      event.preventDefault();
      event.stopPropagation();
      await installFlow?.requestCancel();
    });

    const finishTask = (stage) => {
      if (terminalSettled) return;
      terminalSettled = true;
      installFlow?.settle();
      releaseInstallEventName(displayName, gameDir);
      try {
        Promise.resolve(unlisten?.()).catch(err => console.warn('[modpack-drop] 清理进度监听失败:', err));
      } catch (err) {
        console.warn('[modpack-drop] 清理进度监听失败:', err);
      }
      resolveTerminal(stage);
    };

    try {
      installFlow = createModpackInstallFlow({
        tauri, fileName: displayName, gameDir, accountUuid, progressId: dlId, logPrefix: 'modpack-drop',
        getCancelButton: () => cancelBtn,
        getStatusElement: () => statusEl,
        onProgress: (stage, current, total, detail, preserveSummary) => {
          renderInstallProgress({ taskId: dlId, stage, current, total, detail, statusElement: statusEl,
            mainBar: barEl, stagesContainer: stagesData, preserveSummary });
        },
        onTerminal: (stage, detail, retainedPath) => {
          renderInstallTerminal({ taskId: dlId, stage, detail, statusElement: statusEl, mainBar: barEl,
            stagesContainer: stagesData, cancelButton: cancelBtn });
          if (stage === 'error') reportDownloadFailure(dlId, '导入 ' + displayName + ' 失败', detail, retainedPath);
          if (stage === 'unknown') showToast(`${displayName}：${detail}`, 'warn', 8000);
          const done = stage === 'done';
          if (done || stage === 'unknown') {
            if (typeof loadInstalledVersions === 'function') loadInstalledVersions({ fresh: true });
          } else if (typeof loadInterruptedInstances === 'function') {
            loadInterruptedInstances();
          }
          pill.classList.toggle('done', done);
          pill.classList.toggle('error', stage === 'error');
          // 下一项导入只接管胶囊，已完成任务仍按自己的编号关闭详情。
          if (done) setTimeout(() => closeDownloadDetail(dlId), 2500);
          hidePillLater(dlId, done ? 2500 : 3000);
          finishTask(stage);
        },
        install: (progressId, credentials) => tauri.core.invoke('import_modpack', {
          progressId,
          zipPath: filePath,
          gameDir,
          javaPath,
          javaMode,
          useMirror,
          displayName,
          ...credentials,
        }),
      });
      unlisten = await tauri.event.listen('install-progress', event => installFlow.receive(event.payload));
      await installFlow.start();
    } catch (err) {
      if (!terminalSettled) {
        const errorMessage = sanitizeUiError(err);
        renderInstallTerminal({ taskId: dlId, stage: 'error', detail: `导入失败: ${errorMessage}`, statusElement: statusEl, mainBar: barEl, stagesContainer: stagesData, cancelButton: cancelBtn });
        reportDownloadFailure(dlId, '导入 ' + displayName + ' 失败', err);
        pill.classList.add('error');
        console.error('[modpack-drop]', errorMessage);
        hidePillLater(dlId, 4000);
        finishTask('setup-error');
      }
    }
    await terminalPromise;
  }

  async function processDropQueue() {
    if (dropQueueRunning) return;
    dropQueueRunning = true;
    try {
      while (dropQueue.length > 0) {
        const job = dropQueue.shift();
        try {
          await processDroppedModpack(job);
        } catch (err) {
          console.error('[modpack-drop] 处理队列失败:', err);
        }
      }
    } finally {
      dropQueueRunning = false;
      if (dropQueue.length > 0) processDropQueue();
    }
  }

  await listenPageEvent('modpack-drop', async (evt) => {
    const filePath = evt.payload?.path;
    if (!filePath) {
      hideDropOverlay();
      return;
    }
    const displayName = filePath.split(/[/\\]/).pop() || '整合包';
    const gameDir = localStorage.getItem('gameDir') || '';
    if (!String(gameDir).trim()) {
      // 首次目录尚未确认时绝不把空目录交给后端，避免回退到系统默认目录。
      showDropOverlay('blocked');
      hideDropOverlay(2200);
      showToast('请先选择游戏目录，再导入整合包', 'warn');
      return;
    }
    showDropOverlay('received', displayName);
    hideDropOverlay(900);
    // 保留拖入瞬间的目录和 Java 设置，切换设置不能改变已入队任务。
    const job = {
      filePath,
      gameDir,
      javaPath: localStorage.getItem('selectedJavaPath') || '',
      javaMode: localStorage.getItem('javaMode') || 'auto',
      useMirror: (localStorage.getItem('downloadSource') || 'official') === 'bmcl',
    };
    try {
      const requirement = readGameDownloadAccountRequirement(tauri);
      const accountRequired = typeof requirement === 'boolean' ? requirement : await requirement;
      job.accountUuid = accountRequired ? getGameDownloadAccount()?.uuid || null : null;
    } catch (error) {
      showToast('读取游戏下载设置失败：' + sanitizeUiError(error), 'warn');
      return;
    }
    dropQueue.push(job);
    processDropQueue();
  });
}
