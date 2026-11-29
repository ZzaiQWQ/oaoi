const OAOI_DEFAULT_JVM_ARGS = [
  '-XX:+UnlockExperimentalVMOptions',
  '-XX:+UseG1GC',
  '-XX:G1NewSizePercent=20',
  '-XX:G1ReservePercent=20',
  '-XX:MaxGCPauseMillis=50',
  '-XX:G1HeapRegionSize=32M',
  '-XX:-OmitStackTraceInFastThrow',
  '-Dfml.ignoreInvalidMinecraftCertificates=True',
  '-Dfml.ignorePatchDiscrepancies=True',
].join(' ');

const OAOI_COMPAT_JVM_ARGS = [
  '-XX:+UseG1GC',
  '-XX:-UseAdaptiveSizePolicy',
  '-XX:-OmitStackTraceInFastThrow',
  '-Dfml.ignoreInvalidMinecraftCertificates=True',
  '-Dfml.ignorePatchDiscrepancies=True',
].join(' ');

const OAOI_JVM_PRESETS = {
  recommended: {
    name: '推荐',
    description: '适合大多数版本和整合包',
    args: OAOI_DEFAULT_JVM_ARGS,
  },
  compat: {
    name: '兼容',
    description: '参数更保守，适合老 Forge 或特殊整合包',
    args: OAOI_COMPAT_JVM_ARGS,
  },
  clean: {
    name: '纯净',
    description: '不添加额外 JVM 参数，适合排查问题',
    args: '',
  },
  custom: {
    name: '自定义',
    description: '使用你手动编辑的 JVM 参数',
    args: '',
  },
};

function getGlobalJvmArgs() {
  if (localStorage.getItem('customJvmArgs') === null) {
    localStorage.setItem('customJvmArgs', OAOI_DEFAULT_JVM_ARGS);
    localStorage.setItem('jvmArgsPreset', 'recommended');
  }
  return localStorage.getItem('customJvmArgs') || '';
}

function getJvmArgsPresetByValue(value) {
  const normalized = String(value || '').trim();
  for (const key of ['recommended', 'compat', 'clean']) {
    if ((OAOI_JVM_PRESETS[key].args || '').trim() === normalized) return key;
  }
  return 'custom';
}

function escapeHtml(s) {
  return String(s).replace(/&/g, '&amp;').replace(/"/g, '&quot;')
                  .replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

function getJavaPathError(value, label = '游戏目录') {
  // Windows Java 会把分号拆成多个类路径，加引号也不能保留原路径。
  return String(value || '').includes(';')
    ? `${label}不能包含分号（;），否则 Java 无法加载游戏文件，请使用不含分号的名称或目录`
    : '';
}

async function validateSelectedGameDirectory(tauri, path) {
  const error = getJavaPathError(path);
  if (error) throw new Error(error);
  return tauri.core.invoke('validate_selected_game_directory', { path });
}

async function confirmJavaExecutable(path, isCurrent) {
  const confirmed = await showConfirm('检测会运行所选的 Java 程序。\n' + path, {
    title: '确认 Java 路径', confirmText: '检测并选择',
  });
  if (!confirmed || !isCurrent()) return null;
  const tauri = await waitForTauri();
  if (!isCurrent()) return null;
  const verified = await tauri.core.invoke('probe_selected_java', { path });
  if (!isCurrent()) return null;
  if (!verified?.path || !verified.major) throw new Error('未识别到 Java 版本');
  return verified;
}

// 隐去后端错误中的令牌、地址和本机路径。
function sanitizeUiError(value, maxLength = 800) {
  const raw = value && typeof value === 'object' && typeof value.message === 'string' ? value.message : value;
  let text = String(raw ?? '').trim() || '未知错误';
  text = text.replace(/\r\n?/g, '\n')
    .replace(/((?:authorization|proxy-authorization|x-api-key|api-key|access[_-]?token|refresh[_-]?token|client[_-]?token|auth[_-]?session|session)["']?\s*[:=]\s*)(?:"[^"\r\n]*"|'[^'\r\n]*'|(?:Bearer|Basic)\s+[^\s"'<>]+|[^\s"'<>]+)/gi, '$1[已脱敏]')
    .replace(/(--(?:accessToken|refreshToken|clientToken|authSession|session)\s+)(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s"'<>]+)/gi, '$1[已脱敏]')
    .replace(/\bBearer\s+[A-Za-z0-9._~+\/-]+=*/gi, 'Bearer [已脱敏]')
    .replace(/\btoken:[^\s:]+(?::[^\s]*)?/gi, 'token:[已脱敏]')
    .replace(/\bhttps?:\/\/[^\s<>'"]+/gi, '[URL]')
    .replace(/(["'])(?:[A-Za-z]:[\\/]|\\\\)[^\r\n]*?\1/g, '[本地路径]')
    .replace(/(?<![A-Za-z0-9])(?:[A-Za-z]:[\\/]|\\\\)[^\s"'<>]+/g, '[本地路径]');
  if (text.length > maxLength) text = text.slice(0, maxLength) + '…';
  return text;
}

const STAGE_LABELS = {
  starting: '准备安装', verifying_account: '正版账号验证',
  downloading: '下载整合包', detecting: '识别格式', installing: '安装中',
  extracting: '解压中', meta: '元数据', client: 'client.jar',
  libraries: '依赖库', assetIndex: '资源索引', assets: '资源文件', mods: 'Mod 文件',
  repair: '游戏文件检查', natives: '原生库',
  resourcepacks: '材质包', shaderpacks: '光影包', config: '配置文件', other: '其他文件',
  java: 'Java 环境', loader: '加载器', forge: 'Forge',
  'forge-installer': 'Forge 安装器', 'forge-libs': 'Forge 依赖库',
  neoforge: 'NeoForge', 'neoforge-installer': 'NeoForge 安装器', 'neoforge-libs': 'NeoForge 依赖库',
  fabric: 'Fabric', 'fabric-libs': 'Fabric 组件', quilt: 'Quilt',
  processors: '处理器', overrides: '覆盖文件', committing: '正在收尾'
};

function formatDownloads(n) {
  if (n > 1000000) return (n / 1000000).toFixed(1) + 'M';
  if (n > 1000) return (n / 1000).toFixed(0) + 'K';
  return String(n);
}

function formatFileSize(bytes) {
  if (bytes > 1048576) return (bytes / 1048576).toFixed(1) + ' MB';
  if (bytes > 1024) return (bytes / 1024).toFixed(0) + ' KB';
  if (bytes > 0) return bytes + ' B';
  return '';
}

function formatProgressSize(bytes) {
  const value = Number(bytes || 0);
  if (value >= 1048576) return `${(value / 1048576).toFixed(1)}MB`;
  if (value >= 1024) return `${(value / 1024).toFixed(0)}KB`;
  return `${value}B`;
}

function formatStageProgress(current, total, stage = '') {
  const cur = Number(current || 0);
  const tot = Number(total || 0);
  const looksLikeBytes = stage === 'downloading' || cur >= 1048576 || tot >= 1048576;
  return looksLikeBytes ? `${formatProgressSize(cur)} / ${formatProgressSize(tot)}` : `${cur}/${tot}`;
}

function getSourceInfo(item) {
  const hasMR = item.mr_url && item.mr_url.length > 0;
  const hasCF = item.cf_url && item.cf_url.length > 0;
  return {
    label: (hasMR && hasCF) ? 'MR+CF' : hasCF ? 'CurseForge' : 'Modrinth',
    cssClass: (hasMR && hasCF) ? 'both' : hasCF ? 'cf' : 'mr',
    hasMR, hasCF
  };
}

function normalizeExternalHttpUrl(url) {
  try {
    const parsed = new URL(url, window.location.href);
    if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
      return parsed.href;
    }
  } catch {}
  return '';
}

// 外部链接交给系统浏览器，避免 WebView 直接跳转。
async function openExternalUrl(url) {
  const externalUrl = normalizeExternalHttpUrl(url);
  if (!externalUrl) {
    showToast('链接格式无效', 'error');
    return;
  }

  try {
    const tauri = await waitForTauri();
    await tauri.core.invoke('open_url', { url: externalUrl });
  } catch (err) {
    console.warn('[external-link] 打开外部链接失败:', err);
    if (window.__TAURI__) {
      showToast('打开外部链接失败，请检查系统默认浏览器', 'error');
      return;
    }
    window.open(externalUrl, '_blank', 'noopener,noreferrer');
  }
}

function bindExternalLinkInterceptor() {
  if (window.__oaoiExternalLinkInterceptorBound) return;
  window.__oaoiExternalLinkInterceptorBound = true;

  document.addEventListener('click', (event) => {
    const link = event.target.closest?.('a[href]');
    if (!link || event.defaultPrevented || event.button !== 0) return;
    if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;

    const externalUrl = normalizeExternalHttpUrl(link.getAttribute('href'));
    if (!externalUrl) return;

    event.preventDefault();
    openExternalUrl(externalUrl);
  });
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', bindExternalLinkInterceptor, { once: true });
} else {
  bindExternalLinkInterceptor();
}


const openAppModals = new Set();
const deferredToasts = [];
const toastDismissals = new Set();

function showToast(message, type = 'warn', duration = 4000) {
  // 原生弹窗位于页面顶层，等全部关闭后再显示弹窗期间收到的提示。
  if (openAppModals.size) {
    deferredToasts.push({ message, type, duration });
    return;
  }
  let container = document.getElementById('toastContainer');
  if (!container) {
    container = document.createElement('div');
    container.id = 'toastContainer';
    document.body.appendChild(container);
  }

  const icons = { warn: '⚠️', error: '❌', info: 'ℹ️', success: '✅' };
  const toast = document.createElement('div');
  toast.className = `oaoi-toast oaoi-toast-${type}`;
  toast.innerHTML = `
    <span class="oaoi-toast-icon" aria-hidden="true">${icons[type] || '⚠️'}</span>
    <span class="oaoi-toast-msg" tabindex="0">${escapeHtml(message)}</span>
    <button class="oaoi-toast-close" type="button" aria-label="关闭提示">✕</button>
  `;

  const followLatest = container.scrollTop + container.clientHeight >= container.scrollHeight - 4;
  container.appendChild(toast);
  const announcement = document.getElementById('oaoiToastAnnouncement');
  if (announcement) announcement.textContent = message;
  if (followLatest) container.scrollTop = container.scrollHeight;
  const messageEl = toast.querySelector('.oaoi-toast-msg');
  const hasScrollableContent = () => messageEl.scrollHeight > messageEl.clientHeight;

  toast.querySelector('.oaoi-toast-close').addEventListener('click', () => dismiss());

  // 长日志需要滚动和选中文字，只允许通过关闭按钮收起。
  toast.addEventListener('click', (e) => {
    if (e.target.closest('.oaoi-toast-close') || hasScrollableContent()) return;
    dismiss();
  });

  // 保留长日志供阅读；计时结束时重新判断，兼容窗口缩小后出现溢出。
  let timer = null;
  const dismissal = {
    pause() {
      clearTimeout(timer);
      timer = null;
    },
    start() {
      if (hasScrollableContent()) {
        toastDismissals.delete(dismissal);
        return;
      }
      timer = setTimeout(() => {
        toastDismissals.delete(dismissal);
        if (!hasScrollableContent()) dismiss();
      }, duration);
    },
  };
  if (duration > 0 && !hasScrollableContent()) {
    toastDismissals.add(dismissal);
    dismissal.start();
  }

  function dismiss() {
    if (toast.classList.contains('oaoi-toast-out')) return;
    dismissal.pause();
    toastDismissals.delete(dismissal);
    toast.classList.add('oaoi-toast-out');
    toast.addEventListener('animationend', () => toast.remove(), { once: true });
  }
}

(function injectToastStyles() {
  if (document.getElementById('oaoiToastStyles')) return;
  const style = document.createElement('style');
  style.id = 'oaoiToastStyles';
  style.textContent = `
    #oaoiToastAnnouncement {
      position: absolute;
      width: 1px;
      height: 1px;
      overflow: hidden;
      clip-path: inset(50%);
    }
    #toastContainer {
      position: fixed;
      top: 40px;
      left: 50%;
      transform: translateX(-50%);
      z-index: 99999;
      display: flex;
      flex-direction: column;
      align-items: center;
      gap: 8px;
      max-height: calc(100vh - 48px);
      max-width: calc(100vw - 16px);
      box-sizing: border-box;
      padding: 3px 6px 6px;
      overflow-y: auto;
      overscroll-behavior: contain;
      pointer-events: auto;
    }
    .oaoi-toast {
      pointer-events: auto;
      flex-shrink: 0;
      box-sizing: border-box;
      display: flex;
      align-items: flex-start;
      gap: 10px;
      padding: 12px 18px;
      border-radius: 14px;
      background: var(--modal-surface-white-92, rgba(255, 255, 255, 0.92));
      backdrop-filter: blur(16px);
      box-shadow: var(--theme-toast-shadow, 0 8px 32px rgba(232, 69, 116, 0.15), 0 0 0 1px rgba(255, 200, 215, 0.25));
      font-size: 13px;
      color: var(--text-dark, #4a2030);
      max-width: min(420px, calc(100vw - 32px));
      min-width: min(200px, calc(100vw - 32px));
      cursor: pointer;
      animation: toastSlideIn 0.35s cubic-bezier(0.34, 1.56, 0.64, 1);
      transition: opacity 0.2s, transform 0.2s;
    }
    .oaoi-toast:hover {
      transform: scale(1.02);
      box-shadow: var(--theme-toast-hover-shadow, 0 10px 40px rgba(232, 69, 116, 0.2), 0 0 0 1px rgba(255, 200, 215, 0.35));
    }
    .oaoi-toast-warn {
      border-left: 4px solid #f59e0b;
    }
    .oaoi-toast-error {
      border-left: 4px solid #ef4444;
      background: var(--modal-surface-pink-100-95, rgba(255, 245, 245, 0.95));
    }
    .oaoi-toast-info {
      border-left: 4px solid var(--pink-500, #ff6b8a);
    }
    .oaoi-toast-success {
      border-left: 4px solid #22c55e;
    }
    .oaoi-toast-icon {
      font-size: 18px;
      flex-shrink: 0;
    }
    .oaoi-toast-msg {
      flex: 1;
      min-width: 0;
      /* 限制日志区高度，让关闭按钮始终留在窗口内，内容超出后自动滚动。 */
      max-height: min(320px, calc(100vh - 120px));
      overflow-y: auto;
      overscroll-behavior: contain;
      white-space: pre-wrap;
      -webkit-user-select: text;
      user-select: text;
      cursor: text;
      line-height: 1.45;
      word-break: break-word;
    }
    .oaoi-toast-close {
      background: none;
      border: none;
      color: var(--text-light, #c4849e);
      font-size: 14px;
      cursor: pointer;
      padding: 2px 4px;
      border-radius: 6px;
      flex-shrink: 0;
      transition: color 0.15s, background 0.15s;
    }
    .oaoi-toast-close:hover {
      color: var(--pink-600, #e84574);
      background: var(--theme-accent-soft, rgba(232, 69, 116, 0.08));
    }
    @keyframes toastSlideIn {
      from { opacity: 0; transform: translateY(-20px) scale(0.95); }
      to   { opacity: 1; transform: translateY(0) scale(1); }
    }
    .oaoi-toast-out {
      animation: toastSlideOut 0.25s ease forwards;
    }
    @keyframes toastSlideOut {
      to { opacity: 0; transform: translateY(-16px) scale(0.95); }
    }
  `;
  document.head.appendChild(style);
})();


function bindAppModalCancel(overlay, cancel) {
  overlay.addEventListener('cancel', event => {
    event.preventDefault();
    cancel();
  });
  // 原生模态层只向顶层发送取消事件，并限制焦点。阻止 Escape 传播给下层自定义弹窗。
  overlay.addEventListener('keydown', event => {
    if (event.key === 'Escape') event.stopPropagation();
  });
}

function showAppModal(overlay, title, cancel) {
  overlay.setAttribute('aria-label', title);
  bindAppModalCancel(overlay, cancel);
  openAppModal(overlay);
}

function openAppModal(overlay) {
  if (overlay.open) return;
  if (!overlay.isConnected) document.body.appendChild(overlay);
  overlay.showModal();
  if (openAppModals.has(overlay)) return;
  openAppModals.add(overlay);
  if (openAppModals.size === 1) {
    for (const dismissal of toastDismissals) dismissal.pause();
  }
  const onClose = () => {
    // 原生关闭事件入队后，复用的弹窗可能已重新打开。
    if (overlay.open) return;
    overlay.removeEventListener('close', onClose);
    openAppModals.delete(overlay);
    if (openAppModals.size) return;
    for (const dismissal of toastDismissals) dismissal.start();
    for (const toast of deferredToasts.splice(0)) showToast(toast.message, toast.type, toast.duration);
  };
  overlay.addEventListener('close', onClose);
}

function showConfirm(message, options = {}) {
  const { title = '确认', confirmText = '确定', cancelText = '取消', kind = 'warning', dialogClass = '' } = options;
  const safeDialogClass = String(dialogClass)
    .split(/\s+/)
    .map(cls => cls.replace(/[^a-zA-Z0-9_-]/g, ''))
    .filter(Boolean)
    .join(' ');

  return new Promise((resolve) => {
    const overlay = document.createElement('dialog');
    overlay.className = 'oaoi-confirm-overlay oaoi-modal-host';
    overlay.innerHTML = `
      <div class="oaoi-confirm-card oaoi-modal-card${safeDialogClass ? ` ${safeDialogClass}` : ''}">
        <div class="oaoi-confirm-header">
          <span class="oaoi-confirm-title">${escapeHtml(title)}</span>
        </div>
        <div class="oaoi-confirm-body">${escapeHtml(message)}</div>
        <div class="oaoi-confirm-actions">
          <button type="button" class="oaoi-confirm-btn cancel"${kind === 'danger' ? ' autofocus' : ''}>${escapeHtml(cancelText)}</button>
          <button type="button" class="oaoi-confirm-btn confirm"${kind === 'danger' ? '' : ' autofocus'}>${escapeHtml(confirmText)}</button>
        </div>
      </div>
    `;

    let closed = false;
    function close(result) {
      if (closed) return;
      closed = true;
      setTimeout(() => {
        overlay.close();
        overlay.remove();
        resolve(result);
      }, 200);
    }

    overlay.querySelector('.oaoi-confirm-btn.cancel').addEventListener('click', () => close(false));
    overlay.querySelector('.oaoi-confirm-btn.confirm').addEventListener('click', () => close(true));
    overlay.addEventListener('click', (e) => { if (e.target === overlay) close(false); });

    showAppModal(overlay, title, () => close(false));
  });
}

function showAlert(message, options = {}) {
  const { title = '提示', confirmText = '我知道了', copyableText = '' } = options;

  return new Promise((resolve) => {
    const overlay = document.createElement('dialog');
    overlay.className = 'oaoi-confirm-overlay oaoi-modal-host';
    overlay.innerHTML = `
      <div class="oaoi-confirm-card oaoi-modal-card oaoi-alert-confirm">
        <div class="oaoi-confirm-header">
          <span class="oaoi-confirm-title">${escapeHtml(title)}</span>
        </div>
        <div class="oaoi-confirm-body">${escapeHtml(message)}${copyableText
          ? `<span data-copyable-text tabindex="0">${escapeHtml(copyableText)}</span>`
          : ''}</div>
        <div class="oaoi-confirm-actions">
          <button type="button" class="oaoi-confirm-btn confirm" autofocus>${escapeHtml(confirmText)}</button>
        </div>
      </div>
    `;

    let closed = false;
    function close() {
      if (closed) return;
      closed = true;
      setTimeout(() => {
        overlay.close();
        overlay.remove();
        resolve(true);
      }, 200);
    }

    overlay.querySelector('.oaoi-confirm-btn.confirm').addEventListener('click', close);
    overlay.addEventListener('click', (e) => { if (e.target === overlay) close(); });

    showAppModal(overlay, title, close);
  });
}

let oaoiUiTaskSequence = 0;
const oaoiInstallEventNames = new Set();

function formatSearchSourceErrors(sourceErrors) {
  return sourceErrors.map(({ source, message }) => {
    const label = source === 'modrinth' ? 'Modrinth' : source === 'curseforge' ? 'CurseForge' : source;
    return `${label}：${sanitizeUiError(message, 200)}`;
  }).join('；');
}

function createUiTaskId(prefix = 'task') {
  oaoiUiTaskSequence += 1;
  const suffix = typeof globalThis.crypto?.randomUUID === 'function'
    ? globalThis.crypto.randomUUID()
    : `${Date.now()}-${oaoiUiTaskSequence}`;
  return `${prefix}-${suffix}`;
}

function acquireInstallEventName(name, gameDir) {
  // 界面只占用本目录的确切名称，真实路径别名由后端的原子登记处理。
  const key = JSON.stringify([gameDir, name]);
  if (!name || oaoiInstallEventNames.has(key)) return false;
  oaoiInstallEventNames.add(key);
  return true;
}

function releaseInstallEventName(name, gameDir) {
  oaoiInstallEventNames.delete(JSON.stringify([gameDir, name]));
}

function ensureDownloadDetailModal() {
  let modal = document.getElementById('dlDetailModal');
  if (modal) return modal;

  document.body.insertAdjacentHTML('beforeend', `
    <dialog class="dl-detail-modal oaoi-modal-host" id="dlDetailModal" aria-labelledby="dlDetailTitle">
      <div class="dl-detail-content">
        <div class="dl-detail-header">
          <span class="dl-detail-title" id="dlDetailTitle">安装详情</span>
          <button type="button" class="dl-detail-close" id="dlDetailClose" aria-label="关闭安装详情" autofocus>✕</button>
        </div>
        <div class="dl-detail-stages" id="dlDetailStages"></div>
      </div>
    </dialog>
  `);
  modal = document.getElementById('dlDetailModal');
  const close = () => closeDownloadDetail();
  document.getElementById('dlDetailClose')?.addEventListener('click', close);
  modal?.addEventListener('click', (event) => {
    if (event.target === modal) close();
  });
  if (modal) bindAppModalCancel(modal, close);
  return modal;
}

function openDownloadDetail(taskId, title, stagesContainer) {
  const modal = ensureDownloadDetailModal();
  if (!modal) return;
  modal.dataset.taskId = taskId;
  const titleEl = modal.querySelector('.dl-detail-title');
  if (titleEl) titleEl.textContent = `📦 ${title}`;
  const modalStages = document.getElementById('dlDetailStages');
  if (modalStages) modalStages.innerHTML = stagesContainer?.innerHTML || '';
  openAppModal(modal);
}

function syncDownloadDetail(taskId, stagesContainer) {
  const modal = document.getElementById('dlDetailModal');
  if (!modal?.open || modal.dataset.taskId !== taskId) return;
  const modalStages = document.getElementById('dlDetailStages');
  if (modalStages) modalStages.innerHTML = stagesContainer?.innerHTML || '';
}

function closeDownloadDetail(taskId) {
  const modal = document.getElementById('dlDetailModal');
  if (!modal || (taskId && modal.dataset.taskId !== taskId)) return;
  if (modal.open) modal.close();
  delete modal.dataset.taskId;
}

function createInstallProgressCard(container, taskId, fileName) {
  if (!container) return null;
  container.querySelector('.dl-active-empty')?.remove();
  if (!container.querySelector('.dl-section-title')) {
    container.insertAdjacentHTML('afterbegin', '<h2 class="dl-section-title">⏳ 活跃下载</h2>');
  }
  container.insertAdjacentHTML('beforeend', `
    <div class="dl-progress-card" id="${taskId}">
      <div class="dl-progress-card-header">
        <div class="dl-progress-name">📦 ${escapeHtml(fileName)}</div>
        <button class="dl-cancel-btn" id="${taskId}-cancel" type="button" title="取消下载">✕</button>
      </div>
      <button type="button" class="dl-progress-summary" id="${taskId}-summary"
        aria-label="查看 ${escapeHtml(fileName)} 的安装详情" aria-haspopup="dialog">
        <span class="dl-summary-text" id="${taskId}-summary-text">准备中...</span>
      </button>
      <div class="dl-progress-bar-wrap" style="height:4px;">
        <div class="dl-progress-bar" id="${taskId}-main-bar" style="width:0%"></div>
      </div>
      <div class="dl-progress-stages" id="${taskId}-stages" style="display:none"></div>
    </div>
  `);
  return document.getElementById(taskId);
}

function removeInstallProgressCard(container, taskId) {
  document.getElementById(taskId)?.remove();
  closeDownloadDetail(taskId);
  if (container && !container.querySelector('.dl-progress-card')) {
    container.innerHTML = `
      <h2 class="dl-section-title">⏳ 活跃下载</h2>
      <div class="dl-active-empty">暂无下载任务</div>
    `;
  }
}

function reportDownloadFailure(taskId, title, error, retainedPath = '') {
  const message = sanitizeUiError(error, 6000) || '任务未提供失败原因';
  const history = document.getElementById('dlFailureHistory');
  if (history) {
    // 同一任务的事件和调用错误可能先后到达，详情只记一次。
    if (taskId && Array.from(history.querySelectorAll('.dl-failure-record'))
      .some(record => record.dataset.taskId === taskId)) return;
    const record = document.createElement('details');
    record.className = 'dl-failure-record';
    record.dataset.taskId = taskId || '';
    const summary = document.createElement('summary');
    summary.textContent = title;
    const detail = document.createElement('p');
    detail.setAttribute('data-copyable-text', '');
    detail.tabIndex = 0;
    // 后端确认的保留目录是本次处理所需信息，只在下载历史中显示。
    detail.textContent = retainedPath ? `${message}\n保留目录：${retainedPath}` : message;
    const dismiss = document.createElement('button');
    dismiss.type = 'button';
    dismiss.className = 'btn btn-secondary';
    dismiss.textContent = '清除记录';
    dismiss.addEventListener('click', () => {
      record.remove();
      history.hidden = !history.querySelector('.dl-failure-record');
    });
    record.append(summary, detail, dismiss);
    history.appendChild(record);
    history.hidden = false;
  }
  showToast(title + '：' + sanitizeUiError(message, 180) + (history ? '。失败详情已保留在下载页。' : ''), 'error', 8000);
}

function createInstallTerminalWatcher({ tauri, fileName, gameDir, progressId, onMissing }) {
  let timer = null;
  let generation = 0;
  let stopped = false;
  const touch = () => {
    if (stopped) return;
    clearTimeout(timer);
    const current = ++generation;
    timer = setTimeout(async () => {
      timer = null;
      let running;
      try {
        running = await tauri.core.invoke('is_install_task_running', { fileName, gameDir, progressId });
      } catch (error) {
        if (!stopped && current === generation) {
          console.warn('查询安装任务状态失败:', sanitizeUiError(error));
          touch();
        }
        return;
      }
      // 进度事件可能在查询期间到达，过期结果不能覆盖新进度。
      if (stopped || current !== generation) return;
      if (running === false) onMissing('任务已结束，未收到安装结果，请检查已安装和中断安装列表。');
      else touch();
    }, 60000);
  };
  const stop = () => {
    stopped = true;
    clearTimeout(timer);
    timer = null;
  };
  return { touch, stop };
}

function createInstallCancelController(options) {
  const {
    tauri,
    fileName,
    gameDir,
    progressId,
    getCancelButton,
    getStatusElement,
    requireBackendReady = false,
    logPrefix = 'install',
  } = options;
  let retryTimer = null;
  let inFlight = false;
  let settled = false;
  let committing = false;
  let backendReady = !requireBackendReady;

  const markBackendReady = () => {
    backendReady = true;
    const button = getCancelButton?.();
    if (button && !inFlight && !settled && !committing) button.disabled = false;
  };

  const clearRetry = () => {
    if (retryTimer) {
      clearTimeout(retryTimer);
      retryTimer = null;
    }
  };
  const settle = () => {
    settled = true;
    clearRetry();
  };
  const markCommitting = () => {
    if (settled) return;
    committing = true;
    clearRetry();
    const button = getCancelButton?.();
    const status = getStatusElement?.();
    if (button) {
      button.disabled = true;
      button.textContent = '…';
    }
    if (status) status.textContent = '正在收尾，请等待任务完成';
  };

  const requestCancel = async (attempt = 0) => {
    if (!backendReady || settled || committing || (inFlight && attempt === 0)) return;
    inFlight = true;
    const button = getCancelButton?.();
    const status = getStatusElement?.();
    if (button) {
      button.disabled = true;
      button.textContent = '…';
    }
    if (status) status.textContent = '正在取消...';
    try {
      await tauri.core.invoke('cancel_modpack_install', { fileName, gameDir, progressId });
    } catch (error) {
      // 后端终态可能先于取消响应到达，迟到错误不能覆盖已经结束的任务。
      if (settled || committing) return;
      if (String(error || '').includes('正在提交')) {
        markCommitting();
        return;
      }
      const missingTask = /未找到.*(?:安装)?任务|任务.*不存在|not found/i.test(String(error || ''));
      if (missingTask && attempt < 8 && !settled) {
        retryTimer = setTimeout(() => requestCancel(attempt + 1), 150);
        return;
      }
      inFlight = false;
      if (button) {
        button.disabled = requireBackendReady && !backendReady;
        button.textContent = '✕';
      }
      if (status) status.textContent = `取消失败: ${error}`;
      console.warn(`[${logPrefix}] 取消安装失败:`, error);
    }
  };

  return {
    markBackendReady,
    markCommitting,
    requestCancel,
    settle,
    isSettled: () => settled,
    isCancelling: () => inFlight && !committing,
    shouldKeepSummary: () => inFlight || committing,
  };
}

function renderInstallProgress(options) {
  const { taskId, stage, current, total, detail, statusElement, mainBar, stagesContainer, preserveSummary = false } = options;
  const label = STAGE_LABELS[stage] || stage;
  const hasTotal = Number(total) > 0;
  const progressText = hasTotal ? formatStageProgress(current, total, stage) : '';
  const percent = hasTotal
    ? Math.min(100, Math.round((Number(current) / Number(total)) * 100))
    : 0;

  // 延迟到达的进度仍可更新明细，取消和提交中的摘要由任务控制器维护。
  if (statusElement && !preserveSummary) statusElement.textContent = hasTotal ? `${label} ${progressText}` : label;
  if (mainBar && hasTotal) mainBar.style.width = `${percent}%`;
  if (!stagesContainer) return { label, progressText, percent };

  const stageId = `${taskId}-stage-${stage}`;
  let row = document.getElementById(stageId);
  if (!row) {
    stagesContainer.insertAdjacentHTML('beforeend', `
      <div class="dl-stage-row" id="${stageId}">
        <div class="dl-stage-head">
          <span class="dl-stage-label">${escapeHtml(label)}</span>
          <span class="dl-stage-count" id="${stageId}-count"></span>
        </div>
        <div class="dl-progress-bar-wrap" style="height:4px;">
          <div class="dl-progress-bar" id="${stageId}-bar" style="width:0%"></div>
        </div>
      </div>
    `);
    row = document.getElementById(stageId);
  }
  const countElement = document.getElementById(`${stageId}-count`);
  const stageBar = document.getElementById(`${stageId}-bar`);
  if (hasTotal) {
    if (countElement) countElement.textContent = progressText;
    if (stageBar) {
      stageBar.style.width = `${percent}%`;
      if (percent >= 100) stageBar.style.opacity = '0.5';
    }
  } else if (countElement) {
    countElement.textContent = detail || '';
  }
  syncDownloadDetail(taskId, stagesContainer);
  return { label, progressText, percent };
}

function renderInstallTerminal(options) {
  const { taskId, stage, detail, statusElement, mainBar, stagesContainer, cancelButton } = options;
  const done = stage === 'done';
  const cancelled = stage === 'cancelled';
  const unknown = stage === 'unknown';
  const icon = unknown ? '⚠️' : done ? '✅' : cancelled ? '🚫' : '❌';
  const message = done ? '安装完成！' : (cancelled ? '已取消' : String(detail || '安装失败'));
  if (statusElement) statusElement.textContent = `${icon} ${message}`;
  if (mainBar) {
    mainBar.style.width = done ? '100%' : '0%';
    if (done) mainBar.style.opacity = '0.5';
  }
  if (cancelButton) cancelButton.style.display = 'none';
  if (stagesContainer) {
    const color = done || cancelled || unknown ? '' : ' style="color:#ef4444"';
    stagesContainer.innerHTML = `<div class="dl-stage-row"><span class="dl-stage-label"${color}>${icon} ${escapeHtml(message)}</span></div>`;
    syncDownloadDetail(taskId, stagesContainer);
  }
  return { done, cancelled, icon, message };
}

(function injectConfirmStyles() {
  if (document.getElementById('oaoiConfirmStyles')) return;
  const style = document.createElement('style');
  style.id = 'oaoiConfirmStyles';
  style.textContent = `
    .oaoi-confirm-overlay.oaoi-modal-host {
      --modal-z: 99998;
      --modal-width: fit-content;
    }
    .oaoi-confirm-card.oaoi-modal-card {
      min-width: 280px;
      max-width: min(420px, calc(100vw - 48px));
    }
    .oaoi-confirm-card.oaoi-update-confirm {
      width: 460px;
      max-width: calc(100vw - 48px);
      max-height: calc(100vh - 48px);
    }
    .oaoi-confirm-card.oaoi-alert-confirm {
      max-height: calc(100vh - 48px);
    }
    .oaoi-confirm-header {
      flex-shrink: 0;
      display: flex;
      align-items: center;
      gap: 10px;
      padding: 18px 20px 8px;
    }
    .oaoi-confirm-icon {
      font-size: 22px;
    }
    .oaoi-confirm-title {
      font-size: 15px;
      font-weight: 700;
      color: var(--text-dark, #4a2030);
    }
    .oaoi-confirm-body {
      flex: 1 1 auto;
      min-height: 0;
      overflow-y: auto;
      overscroll-behavior: contain;
      padding: 8px 20px 18px;
      font-size: 13px;
      line-height: 1.6;
      color: var(--text-mid, #8a5070);
      word-break: break-word;
      white-space: pre-line;
    }
    .oaoi-confirm-card.oaoi-update-confirm .oaoi-confirm-body {
      max-height: min(260px, calc(100vh - 190px));
      overflow-y: auto;
      overscroll-behavior: contain;
    }
    .oaoi-confirm-card.oaoi-alert-confirm .oaoi-confirm-body {
      max-height: min(260px, calc(100vh - 160px));
      overflow-y: auto;
      overscroll-behavior: contain;
    }
    .oaoi-alert-confirm [data-copyable-text] {
      display: block;
      white-space: pre-wrap;
    }
    .oaoi-confirm-actions {
      flex-shrink: 0;
      display: flex;
      gap: 10px;
      padding: 0 20px 18px;
      justify-content: flex-end;
    }
    .oaoi-confirm-btn {
      padding: 8px 22px;
      border: none;
      border-radius: 10px;
      font-size: 13px;
      font-weight: 600;
      cursor: pointer;
      transition: all 0.2s;
    }
    .oaoi-confirm-btn.cancel {
      background: rgba(0, 0, 0, 0.05);
      color: var(--text-mid, #8a5070);
    }
    .oaoi-confirm-btn.cancel:hover {
      background: rgba(0, 0, 0, 0.1);
    }
    .oaoi-confirm-btn.confirm {
      background: var(--rose-gradient, linear-gradient(135deg, #ff8fab, #ff6b8a, #e84574));
      color: white;
      box-shadow: 0 3px 12px var(--theme-accent-border, rgba(232, 69, 116, 0.3));
    }
    .oaoi-confirm-btn.confirm:hover {
      transform: translateY(-1px);
      box-shadow: 0 5px 18px var(--theme-accent-border, rgba(232, 69, 116, 0.4));
    }
    .oaoi-confirm-btn.confirm:active {
      transform: translateY(0);
    }
    .oaoi-confirm-btn:focus-visible {
      outline: 2px solid var(--pink-400, #ff8fab);
      outline-offset: 2px;
    }
  `;
  document.head.appendChild(style);
})();
