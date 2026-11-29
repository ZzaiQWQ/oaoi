function normalizeModpackIconUrls(iconUrl, iconUrls = []) {
  const urls = Array.isArray(iconUrls) ? iconUrls : [];
  const out = [];
  [iconUrl, ...urls].forEach(url => {
    const text = String(url || '').trim();
    if (text && !out.includes(text)) out.push(text);
  });
  return out;
}

function handleModpackIconError(img) {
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
  placeholder.className = img.className || 'modpack-icon';
  img.replaceWith(placeholder);
}

function renderModpackIcon(modpack) {
  const urls = normalizeModpackIconUrls(modpack?.icon_url || '', modpack?.icon_urls || []);
  if (!urls.length) return '<span class="modpack-icon"></span>';
  const encodedUrls = escapeHtml(JSON.stringify(urls));
  return `<img class="modpack-icon" src="${escapeHtml(urls[0])}" data-icon-index="0" data-icon-urls="${encodedUrls}" alt="" onerror="handleModpackIconError(this)">`;
}

function getModpackProjectIdentityKeys(modpack) {
  const keys = [];
  const source = String(modpack?.source || '').trim();
  const projectId = String(modpack?.project_id || '').trim();
  const mrProjectId = String(modpack?.mr_project_id || '').trim()
    || (source === 'modrinth' ? projectId : '');
  const cfProjectId = String(modpack?.cf_project_id || '').trim()
    || (source === 'curseforge' ? projectId : '');
  if (mrProjectId) keys.push(`mr:${mrProjectId}`);
  if (cfProjectId) keys.push(`cf:${cfProjectId}`);

  // 分页只按平台项目 ID 去重，显示名和作者名可能在两个平台重名。
  if (keys.length === 0 && projectId) keys.push(`${source || 'project'}:${projectId}`);
  return [...new Set(keys)];
}

function mergeModpackProject(existing, incoming) {
  const existingHasMr = !!String(existing?.mr_project_id || '').trim() || existing?.source === 'modrinth';
  const incomingHasMr = !!String(incoming?.mr_project_id || '').trim() || incoming?.source === 'modrinth';
  const primary = !existingHasMr && incomingHasMr ? incoming : existing;
  const secondary = primary === existing ? incoming : existing;
  const mrProjectId = String(primary?.mr_project_id || secondary?.mr_project_id || '').trim();
  const cfProjectId = String(primary?.cf_project_id || secondary?.cf_project_id || '').trim();
  const iconUrls = normalizeModpackIconUrls(
    primary?.icon_url || secondary?.icon_url || '',
    [...(primary?.icon_urls || []), ...(secondary?.icon_urls || [])]
  );
  return {
    ...primary,
    title: primary?.title || secondary?.title || '',
    description: primary?.description || secondary?.description || '',
    author: primary?.author || secondary?.author || '',
    slug: primary?.slug || secondary?.slug || '',
    downloads: Math.max(Number(existing?.downloads || 0), Number(incoming?.downloads || 0)),
    icon_url: primary?.icon_url || secondary?.icon_url || iconUrls[0] || '',
    icon_urls: iconUrls,
    mr_url: primary?.mr_url || secondary?.mr_url || '',
    cf_url: primary?.cf_url || secondary?.cf_url || '',
    mr_project_id: mrProjectId,
    cf_project_id: cfProjectId,
    source: mrProjectId && cfProjectId ? 'both' : (mrProjectId ? 'modrinth' : 'curseforge'),
    project_id: mrProjectId && cfProjectId
      ? `${mrProjectId}@@cf@@${cfProjectId}`
      : (mrProjectId || cfProjectId || primary?.project_id || secondary?.project_id || ''),
  };
}

function getModpackVersionArtifacts(version) {
  const usable = artifact => {
    const urls = Array.isArray(artifact.download_urls) ? artifact.download_urls : [];
    const downloadUrls = [...new Set([...urls, artifact.download_url]
      .filter(url => typeof url === 'string' && url.trim())
      .map(url => url.trim()))];
    if (!downloadUrls.length || !artifact.file_name) return null;
    return { ...artifact, downloadUrls };
  };
  // 两个平台的文件即使对应同一版本，下载地址、长度和校验值也必须独立。
  const artifacts = (Array.isArray(version.artifacts) ? version.artifacts : [])
    .filter(artifact => artifact && typeof artifact === 'object').map(usable).filter(Boolean);
  if (artifacts.length) return artifacts;
  const legacy = usable({ ...version, source: version.artifact_source });
  return legacy ? [legacy] : [];
}

function initModpackTab() {
  let modpacksLoaded = false;
  const dlPage = document.getElementById('pageDownload');
  const dlTabs = dlPage ? dlPage.querySelectorAll('.dl-top-tab') : [];
  dlTabs.forEach(tab => {
    tab.addEventListener('click', () => {
      dlTabs.forEach(t => t.classList.remove('active'));
      tab.classList.add('active');
      (dlPage || document).querySelectorAll('.dl-tab-content').forEach(c => c.classList.remove('active'));
      const target = tab.dataset.dlTab === 'versions' ? 'dlTabVersions' : 'dlTabModpacks';
      document.getElementById(target)?.classList.add('active');
      if (tab.dataset.dlTab === 'modpacks' && !modpacksLoaded) {
        modpacksLoaded = true;
        doModpackSearch('');
      }
    });
  });

  const modpackSearchBtn = document.getElementById('modpackSearchBtn');
  const modpackSearchInput = document.getElementById('modpackSearch');
  let modpackCurrentQuery = '';
  let modpackCursor = null;
  let modpackLoading = false;
  let modpackNoMore = true;
  let modpackLoadError = '';
  let modpackSearchSeq = 0;
  const modpackProjects = [];
  const modpackProjectIndex = new Map();
  const modpackSourceErrors = new Map();
  const MAX_CONSECUTIVE_DUPLICATE_MODPACK_PAGES = 5;

  if (modpackSearchBtn) {
    modpackSearchBtn.addEventListener('click', () => {
      doModpackSearch(modpackSearchInput?.value?.trim() || '');
    });
  }
  if (modpackSearchInput) {
    modpackSearchInput.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') doModpackSearch(modpackSearchInput.value.trim());
    });
  }

  const modpackListEl = document.getElementById('modpackList');
  if (modpackListEl) {
    modpackListEl.addEventListener('scroll', () => {
      if (modpackLoading || modpackNoMore || modpackLoadError) return;
      if (modpackListEl.scrollTop + modpackListEl.clientHeight >= modpackListEl.scrollHeight - 80) {
        loadMoreModpacks();
      }
    });
  }

  function acceptModpackSearchPage(page) {
    // 失败源本轮不再请求，保留其诊断，健康源继续按实际游标分页。
    for (const error of page.sourceErrors) modpackSourceErrors.set(error.source, error);
    modpackCursor = page.nextCursor;
    modpackNoMore = !page.hasMore;
    return appendModpackCards(page.projects);
  }

  function renderModpackSearchFeedback() {
    const listEl = document.getElementById('modpackList');
    listEl.querySelector('.modpack-search-feedback')?.remove();
    const failures = formatSearchSourceErrors([...modpackSourceErrors.values()]);
    const messages = [
      failures && `部分来源搜索失败（${failures}）`,
      modpackLoadError,
      !modpackProjects.length && modpackNoMore && !failures && !modpackLoadError && '未找到整合包',
    ].filter(Boolean);
    const canRetry = Boolean(failures || modpackLoadError);
    if (!messages.length && modpackNoMore) return;
    listEl.insertAdjacentHTML('beforeend', `
      <div class="dl-loading modpack-search-feedback">
        ${messages.map(message => `<div>${escapeHtml(message)}</div>`).join('')}
        ${canRetry ? '<button type="button" class="btn-secondary modpack-search-retry">重试搜索</button>' : ''}
        ${modpackNoMore ? '' : '<button type="button" class="btn-secondary modpack-search-more">加载更多</button>'}
      </div>`);
    listEl.querySelector('.modpack-search-retry')?.addEventListener('click', () => doModpackSearch(modpackCurrentQuery));
    listEl.querySelector('.modpack-search-more')?.addEventListener('click', () => loadMoreModpacks());
  }

  async function doModpackSearch(query) {
    const listEl = document.getElementById('modpackList');
    if (!listEl) return;
    const searchSeq = ++modpackSearchSeq;
    modpackCurrentQuery = query;
    modpackCursor = null;
    modpackNoMore = true;
    modpackLoadError = '';
    modpackLoading = true;
    modpackProjects.length = 0;
    modpackProjectIndex.clear();
    modpackSourceErrors.clear();
    listEl.innerHTML = '<div class="dl-loading">搜索中...</div>';

    try {
      const tauri = await waitForTauri();
      const page = await tauri.core.invoke('search_modpacks', { query, includePageInfo: true });
      if (searchSeq !== modpackSearchSeq || query !== modpackCurrentQuery) return;
      listEl.innerHTML = '';
      acceptModpackSearchPage(page);
    } catch (err) {
      if (searchSeq !== modpackSearchSeq) return;
      listEl.innerHTML = '';
      modpackLoadError = `搜索失败：${sanitizeUiError(err)}`;
    } finally {
      if (searchSeq === modpackSearchSeq) {
        modpackLoading = false;
        renderModpackSearchFeedback();
      }
    }
  }

  async function loadMoreModpacks() {
    if (modpackLoading || modpackNoMore) return;
    const listEl = document.getElementById('modpackList');
    if (!listEl) return;
    const searchSeq = modpackSearchSeq;
    const query = modpackCurrentQuery;
    modpackLoading = true;
    modpackLoadError = '';
    listEl.querySelector('.modpack-search-feedback')?.remove();
    listEl.insertAdjacentHTML('beforeend', '<div class="dl-loading modpack-load-more">加载更多...</div>');

    try {
      const tauri = await waitForTauri();
      for (let pageIndex = 0; pageIndex < MAX_CONSECUTIVE_DUPLICATE_MODPACK_PAGES; pageIndex++) {
        if (searchSeq !== modpackSearchSeq) return;
        const page = await tauri.core.invoke('search_modpacks', {
          query, cursor: modpackCursor, includePageInfo: true,
        });
        if (searchSeq !== modpackSearchSeq) return;
        const added = acceptModpackSearchPage(page);
        if (modpackNoMore || added > 0) break;
      }
    } catch (err) {
      if (searchSeq !== modpackSearchSeq) return;
      modpackLoadError = `加载更多失败：${sanitizeUiError(err)}`;
    } finally {
      if (searchSeq === modpackSearchSeq) {
        listEl.querySelector('.modpack-load-more')?.remove();
        modpackLoading = false;
        renderModpackSearchFeedback();
      }
    }
  }

  function renderModpackCard(mp, index) {
    const esc = escapeHtml;
    const dlCount = formatDownloads(mp.downloads);
    const src = getSourceInfo(mp);
    const sourceLabel = src.label;
    const sourceClass = src.cssClass;
    const hasMR = src.hasMR;
    const hasCF = src.hasCF;
    const iconHtml = renderModpackIcon(mp);
    const mrUrl = esc(mp.mr_url || '');
    const cfUrl = esc(mp.cf_url || '');
    const projectId = esc(mp.project_id || '');
    const source = esc(mp.source || '');
    const title = esc(mp.title || '');
    return `
      <div class="modpack-card" data-modpack-index="${index}">
        ${iconHtml}
        <div class="modpack-info">
          <div class="modpack-title" title="${title}">
            <span class="mod-source-tag ${sourceClass}">${esc(sourceLabel)}</span> ${title}
          </div>
          <div class="modpack-desc" title="${esc(mp.description)}">${esc(mp.description)}</div>
          <div class="modpack-meta">
            <span>${esc(mp.author)}</span>
            <span>⬇ ${esc(dlCount)}</span>
          </div>
        </div>
        <div class="modpack-actions">
          <div class="modpack-link-row">
            ${hasMR ? `<button class="modpack-link-btn mr" data-url="${mrUrl}" title="Modrinth">MR</button>` : ''}
            ${hasCF ? `<button class="modpack-link-btn cf" data-url="${cfUrl}" title="CurseForge">CF</button>` : ''}
          </div>
          <button class="modpack-install-btn" data-project-id="${projectId}" data-source="${source}" data-title="${title}">安装</button>
        </div>
      </div>
    `;
  }

  function appendModpackCards(results) {
    const listEl = document.getElementById('modpackList');
    if (!listEl || results.length === 0) return 0;

    let added = 0;
    const newCards = [];
    results.forEach(modpack => {
      const keys = getModpackProjectIdentityKeys(modpack);
      const existingIndex = keys
        .map(key => modpackProjectIndex.get(key))
        .find(index => Number.isInteger(index));
      if (Number.isInteger(existingIndex)) {
        const merged = mergeModpackProject(modpackProjects[existingIndex], modpack);
        modpackProjects[existingIndex] = merged;
        getModpackProjectIdentityKeys(merged).forEach(key => {
          modpackProjectIndex.set(key, existingIndex);
        });
        const existingCard = listEl.querySelector(`[data-modpack-index="${existingIndex}"]`);
        if (existingCard) existingCard.outerHTML = renderModpackCard(merged, existingIndex);
        return;
      }

      const index = modpackProjects.length;
      modpackProjects.push(modpack);
      keys.forEach(key => modpackProjectIndex.set(key, index));
      newCards.push(renderModpackCard(modpack, index));
      added += 1;
    });

    if (newCards.length > 0) listEl.insertAdjacentHTML('beforeend', newCards.join(''));
    bindModpackButtons();
    return added;
  }

  function bindModpackButtons() {
    const listEl = document.getElementById('modpackList');
    if (!listEl) return;

    listEl.querySelectorAll('.modpack-link-btn:not([data-bound])').forEach(btn => {
      btn.dataset.bound = '1';
      btn.addEventListener('click', async (e) => {
        e.stopPropagation();
        await openExternalUrl(btn.dataset.url);
      });
    });

    listEl.querySelectorAll('.modpack-install-btn:not([data-bound])').forEach(btn => {
      btn.dataset.bound = '1';
      btn.addEventListener('click', async (e) => {
        e.stopPropagation();
        const projectId = btn.dataset.projectId;
        const source = btn.dataset.source;
        const title = btn.dataset.title;
        await showModpackVersionModal(projectId, source, title, btn);
      });
    });
  }

  const modpackVersionModal = document.getElementById('modpackVersionModal');
  const modpackVersionCancel = document.getElementById('modpackVersionCancel');
  const MAX_CONSECUTIVE_DUPLICATE_VERSION_PAGES = 5;
  const modpackVersionState = {
    projectId: '',
    source: '',
    title: '',
    offset: 0,
    loading: false,
    noMore: false,
    requestId: 0,
    querySessionId: '',
    versions: [],
    seenVersionKeys: new Set(),
    rowIndexes: new Map(),
  };
  function closeModpackVersionModal() {
    modpackVersionState.requestId++;
    modpackVersionState.loading = false;
    if (modpackVersionModal?.open) modpackVersionModal.close();
    modpackVersionModal?.classList.add('hidden');
  }
  if (modpackVersionModal) bindAppModalCancel(modpackVersionModal, closeModpackVersionModal);
  modpackVersionCancel?.addEventListener('click', closeModpackVersionModal);
  const modpackVersionListEl = document.getElementById('modpackVersionList');
  const modpackVersionStatus = document.getElementById('modpackVersionStatus');
  const modpackVersionRetry = document.getElementById('modpackVersionRetry');
  const modpackVersionMore = document.getElementById('modpackVersionMore');
  modpackVersionMore?.addEventListener('click', () => loadMoreModpackVersions());
  modpackVersionRetry?.addEventListener('click', () => {
    if (modpackVersionState.loading) return;
    const { projectId, source, title } = modpackVersionState;
    showModpackVersionModal(projectId, source, title);
  });

  function renderModpackVersionStatus(message) {
    if (modpackVersionStatus) {
      modpackVersionStatus.textContent = message;
      modpackVersionStatus.classList.toggle('hidden', !message);
    }
    modpackVersionRetry?.classList.toggle('hidden', !message);
  }
  const modpackVersionScrollRoot = modpackVersionListEl?.closest('.modal-body') || modpackVersionListEl;
  const handleModpackVersionScroll = () => {
    if (modpackVersionModal?.classList.contains('hidden') || modpackVersionState.loading || modpackVersionState.noMore) return;
    const root = modpackVersionScrollRoot;
    if (!root) return;
    if (root.scrollTop + root.clientHeight >= root.scrollHeight - 80) {
      loadMoreModpackVersions();
    }
  };
  modpackVersionListEl?.addEventListener('scroll', handleModpackVersionScroll);
  if (modpackVersionScrollRoot && modpackVersionScrollRoot !== modpackVersionListEl) {
    modpackVersionScrollRoot.addEventListener('scroll', handleModpackVersionScroll);
  }

  async function showModpackVersionModal(projectId, source, title, opener) {
    const modal = document.getElementById('modpackVersionModal');
    const titleEl = document.getElementById('modpackVersionTitle');
    const listEl = document.getElementById('modpackVersionList');
    if (!modal || !listEl) return;

    titleEl.textContent = `${title} - 选择版本`;
    listEl.innerHTML = '<div class="dl-loading">正在加载版本列表...</div>';
    Object.assign(modpackVersionState, {
      projectId,
      source,
      title,
      offset: 0,
      loading: false,
      noMore: false,
      requestId: modpackVersionState.requestId + 1,
      querySessionId: createUiTaskId('modpack-versions'),
      versions: [],
      seenVersionKeys: new Set(),
      rowIndexes: new Map(),
    });
    renderModpackVersionStatus('');
    modpackVersionMore?.classList.add('hidden');
    if (!modal.open) {
      opener?.focus();
      modal.classList.remove('hidden');
      openAppModal(modal);
    }

    await loadMoreModpackVersions({ initial: true });
  }

  async function loadMoreModpackVersions(options = {}) {
    const { initial = false } = options;
    const listEl = document.getElementById('modpackVersionList');
    if (!listEl || modpackVersionState.loading || modpackVersionState.noMore) return;
    const requestId = modpackVersionState.requestId;
    modpackVersionState.loading = true;
    if (modpackVersionMore) modpackVersionMore.disabled = true;
    if (modpackVersionRetry) modpackVersionRetry.disabled = true;
    if (!initial) {
      listEl.insertAdjacentHTML('beforeend', '<div class="dl-loading modpack-version-load-more">加载更多...</div>');
    }
    try {
      const tauri = await waitForTauri();
      if (requestId !== modpackVersionState.requestId) return;
      for (let pageIndex = 0; pageIndex < MAX_CONSECUTIVE_DUPLICATE_VERSION_PAGES; pageIndex++) {
        const offset = modpackVersionState.offset;
        const page = await tauri.core.invoke('get_modpack_versions', {
          projectId: modpackVersionState.projectId,
          source: modpackVersionState.source,
          offset,
          querySessionId: modpackVersionState.querySessionId,
          includePageInfo: true,
        });
        if (requestId !== modpackVersionState.requestId) return;
        if (page.resetRequired) {
          if (offset === 0) throw new Error('版本列表会话无法建立，请重试');
          // 旧偏移对应的列表已失效，重建会话后从首页加载。
          const { projectId, source, title } = modpackVersionState;
          await showModpackVersionModal(projectId, source, title);
          return;
        }
        if (initial && pageIndex === 0) listEl.innerHTML = '';
        if (!Number.isInteger(page.nextOffset) || page.nextOffset < offset) {
          throw new Error('版本列表分页未推进，请重试');
        }

        // 后续页可能只补全已展示版本的来源，先更新原行再插入新行。
        applyModpackVersionPatches(page.updatedVersions);
        const added = appendModpackVersions(page.versions, offset);
        modpackVersionState.offset = page.nextOffset;
        modpackVersionState.noMore = !page.hasMore;
        const errors = formatSearchSourceErrors(page.sourceErrors);
        renderModpackVersionStatus(errors ? `部分来源加载失败（${errors}）` : '');
        // 若后端只推进平台游标，交由用户继续加载。
        if (modpackVersionState.noMore || added > 0 || page.nextOffset === offset) break;
      }
      if (!modpackVersionState.versions.length && modpackVersionState.noMore) {
        listEl.innerHTML = '<div class="dl-loading">暂无可用版本</div>';
      }
    } catch (err) {
      if (requestId !== modpackVersionState.requestId) return;
      modpackVersionState.noMore = true;
      if (initial && !modpackVersionState.versions.length) listEl.innerHTML = '';
      renderModpackVersionStatus(`加载版本失败：${sanitizeUiError(err)}`);
    } finally {
      if (requestId === modpackVersionState.requestId) {
        listEl.querySelector('.modpack-version-load-more')?.remove();
        modpackVersionState.loading = false;
        if (modpackVersionMore) {
          modpackVersionMore.disabled = false;
          modpackVersionMore.classList.toggle('hidden', modpackVersionState.noMore);
        }
        if (modpackVersionRetry) modpackVersionRetry.disabled = false;
      }
    }
  }

  function renderModpackVersionRow({ version: v, artifacts }, index) {
    const esc = escapeHtml;
    const size = artifacts.length === 1 ? formatFileSize(artifacts[0].file_size) : '';
    const choices = artifacts.map((artifact, artifactIndex) => {
      const source = artifact.source === 'modrinth' ? 'Modrinth'
        : artifact.source === 'curseforge' ? 'CurseForge' : '安装';
      const artifactSize = formatFileSize(artifact.file_size);
      const label = artifacts.length === 1 ? '安装' : source;
      const description = source + ' · ' + artifact.file_name + (artifactSize ? ' · ' + artifactSize : '');
      return `<button type="button" class="dl-install-btn" data-index="${index}" data-artifact="${artifactIndex}" title="${esc(description)}">${esc(label)}</button>`;
    }).join('');
    return `
      <div class="dl-item" data-version-index="${index}">
        <div class="dl-item-info">
          <div class="dl-item-name">${esc(v.version_name)}</div>
          <div class="dl-item-meta">
            <span class="dl-item-type release">🎮 ${esc(v.mc_versions)}</span>
            ${size ? `📦 ${esc(size)}` : ''} ${v.date ? `· ${esc(v.date)}` : ''}
          </div>
        </div>
        <div class="modpack-version-artifacts">${choices}</div>
      </div>
    `;
  }

  function applyModpackVersionPatches(updatedVersions) {
    if (!updatedVersions.length) return;
    const listEl = document.getElementById('modpackVersionList');
    if (!listEl) return;
    for (const { offset, version } of updatedVersions) {
      const index = modpackVersionState.rowIndexes.get(offset);
      const artifacts = getModpackVersionArtifacts(version);
      if (index === undefined || artifacts.length <= modpackVersionState.versions[index].artifacts.length) continue;
      const entry = { version, artifacts };
      modpackVersionState.versions[index] = entry;
      const row = listEl.querySelector(`[data-version-index="${index}"]`);
      if (row) row.outerHTML = renderModpackVersionRow(entry, index);
    }
    bindModpackVersionInstallButtons(listEl);
  }

  function appendModpackVersions(versions, offset = modpackVersionState.offset) {
    const listEl = document.getElementById('modpackVersionList');
    if (!listEl) return 0;
    const rows = [];
    versions.forEach((version, pageIndex) => {
      const artifacts = getModpackVersionArtifacts(version);
      if (!artifacts.length) return;
      const key = (artifacts[0].source || '') + ':' + (version.version_id || artifacts[0].downloadUrls[0]);
      if (modpackVersionState.seenVersionKeys.has(key)) return;
      modpackVersionState.seenVersionKeys.add(key);
      const index = modpackVersionState.versions.length;
      const entry = { version, artifacts };
      modpackVersionState.rowIndexes.set(offset + pageIndex, index);
      modpackVersionState.versions.push(entry);
      rows.push(renderModpackVersionRow(entry, index));
    });
    if (!rows.length) return 0;
    listEl.insertAdjacentHTML('beforeend', rows.join(''));
    bindModpackVersionInstallButtons(listEl);
    return rows.length;
  }

  function bindModpackVersionInstallButtons(listEl) {
    listEl.querySelectorAll('.dl-install-btn:not([data-bound])').forEach(btn => {
      btn.dataset.bound = '1';
      btn.addEventListener('click', async () => {
        const selection = modpackVersionState.versions[Number(btn.dataset.index)];
        const artifact = selection?.artifacts[Number(btn.dataset.artifact || 0)];
        if (!artifact) return;
        const { downloadUrls, file_name: fileName } = artifact;
        const gameDir = localStorage.getItem('gameDir') || '';
        const javaPath = localStorage.getItem('selectedJavaPath') || '';
        const javaMode = localStorage.getItem('javaMode') || 'auto';
        const useMirror = (localStorage.getItem('downloadSource') || 'official') === 'bmcl';
        if (!acquireInstallEventName(fileName, gameDir)) {
          showToast(`同名安装任务正在进行: ${fileName}`, 'warn');
          return;
        }

        const buttonLabel = btn.textContent;
        btn.textContent = '下载中...';
        btn.disabled = true;
        const dlActiveList = document.getElementById('dlActiveList');
        let dlId = '';
        let unlisten = null;
        let installFlow = null;
        let terminalSettled = false;
        const finishInstall = (stage, detail, removalDelay, retainedPath) => {
          if (terminalSettled) return;
          terminalSettled = true;
          installFlow?.settle();
          releaseInstallEventName(fileName, gameDir);
          try {
            Promise.resolve(unlisten?.()).catch(error => console.warn('清理整合包监听器失败:', error));
          } catch (error) {
            console.warn('清理整合包监听器失败:', error);
          }
          renderInstallTerminal({
            taskId: dlId, stage, detail,
            statusElement: document.getElementById(`${dlId}-summary-text`),
            mainBar: document.getElementById(`${dlId}-main-bar`),
            stagesContainer: document.getElementById(`${dlId}-stages`),
            cancelButton: document.getElementById(`${dlId}-cancel`),
          });
          if (stage === 'error') reportDownloadFailure(dlId, '安装 ' + fileName + ' 失败', detail, retainedPath);
          if (stage === 'unknown') showToast(`${fileName}：${detail}`, 'warn', 8000);
          if (stage === 'done' || stage === 'unknown') loadInstalledVersions({ fresh: true });
          else loadInterruptedInstances();
          if (dlId) setTimeout(() => removeInstallProgressCard(dlActiveList, dlId), removalDelay);
        };

        try {
          closeModpackVersionModal();
          const requirement = readGameDownloadAccountRequirement();
          const accountRequired = typeof requirement === 'boolean' ? requirement : await requirement;
          const accountUuid = accountRequired ? getGameDownloadAccount()?.uuid || null : null;
          const tauri = await waitForTauri();
          dlId = createUiTaskId('dl');
          installFlow = createModpackInstallFlow({
            tauri, fileName, gameDir, accountUuid, progressId: dlId, logPrefix: 'modpack',
            getCancelButton: () => document.getElementById(`${dlId}-cancel`),
            getStatusElement: () => document.getElementById(`${dlId}-summary-text`),
            onTerminal: (stage, detail, retainedPath) => finishInstall(stage, detail, stage === 'done' ? 2000 : 3000, retainedPath),
            onProgress: (stage, current, total, detail, preserveSummary) => {
              const stagesContainer = document.getElementById(`${dlId}-stages`);
              if (stagesContainer) {
                renderInstallProgress({
                  taskId: dlId, stage, current, total, detail, stagesContainer, preserveSummary,
                  statusElement: document.getElementById(`${dlId}-summary-text`),
                  mainBar: document.getElementById(`${dlId}-main-bar`),
                });
              }
            },
            install: (progressId, credentials) => tauri.core.invoke('install_modpack_direct', {
              progressId,
              downloadUrl: downloadUrls[0],
              downloadUrls,
              fileName,
              gameDir,
              javaPath,
              javaMode,
              useMirror,
              expectedSize: Number(artifact.file_size) || null,
              expectedSha1: artifact.sha1 || null,
              ...credentials,
            }),
          });
          if (dlActiveList) {
            createInstallProgressCard(dlActiveList, dlId, fileName);
            const cancelButton = document.getElementById(`${dlId}-cancel`);
            if (cancelButton) {
              cancelButton.disabled = true;
              cancelButton.setAttribute('title', '任务开始后可取消下载');
            }
            document.getElementById(`${dlId}-summary`)?.addEventListener('click', () => {
              openDownloadDetail(dlId, fileName, document.getElementById(`${dlId}-stages`));
            });
            cancelButton?.addEventListener('click', async (event) => {
              event.preventDefault();
              event.stopPropagation();
              await installFlow.requestCancel();
            });
          }

          unlisten = await tauri.event.listen('install-progress', event => installFlow.receive(event.payload));
          await installFlow.start();
        } catch (err) {
          if (terminalSettled) return;
          const errorMessage = sanitizeUiError(err);
          console.error('整合包安装失败:', errorMessage);
          finishInstall('error', errorMessage, 8000);
          btn.textContent = '❌ 失败';
          setTimeout(() => { btn.textContent = buttonLabel; btn.disabled = false; }, 2000);
        }
      });
    });
  }
}
