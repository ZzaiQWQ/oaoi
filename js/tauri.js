let _tauriCache = null;
function waitForTauri(maxRetries = 20) {
  if (_tauriCache) return Promise.resolve(_tauriCache);
  return new Promise((resolve, reject) => {
    let retries = 0;
    function check() {
      if (window.__TAURI__) {
        _tauriCache = window.__TAURI__;
        resolve(_tauriCache);
      } else if (retries < maxRetries) {
        retries++;
        setTimeout(check, 100);
      } else {
        reject(new Error('Tauri API 未加载'));
      }
    }
    check();
  });
}

async function initWindowControls() {
  const cleanups = [];
  let active = true;
  let resaveTimer = null;
  let resizeRevision = 0;
  let freezeStyle = null;
  const bindDomEvent = (target, eventName, listener) => {
    if (!target) return;
    target.addEventListener(eventName, listener);
    cleanups.push(() => target.removeEventListener(eventName, listener));
  };
  try {
    const tauri = await waitForTauri();
    const appWindow = tauri.window.getCurrentWindow();
    const listenWindow = async (eventName, listener) => {
      // 注册完成才算初始化成功，异步失败必须交给主入口的更新健康检查。
      const unlisten = await appWindow.listen(eventName, event => {
        if (active) return listener(event);
      });
      if (typeof unlisten === 'function') cleanups.push(unlisten);
    };

    bindDomEvent(document.getElementById('winMinimize'), 'click', (e) => {
      e.stopPropagation();
      appWindow.minimize();
    });
    bindDomEvent(document.getElementById('winMaximize'), 'click', async (e) => {
      e.stopPropagation();
      const isMaximized = await appWindow.isMaximized();
      isMaximized ? appWindow.unmaximize() : appWindow.maximize();
    });
    bindDomEvent(document.getElementById('winClose'), 'click', (e) => {
      e.stopPropagation();
      appWindow.close();
    });

    bindDomEvent(document.getElementById('diyResetWindowSize'), 'click', async (e) => {
      e.stopPropagation();
      await appWindow.setSize(new tauri.window.LogicalSize(800, 480));
      await appWindow.center();
      localStorage.removeItem('diy_windowWidth');
      localStorage.removeItem('diy_windowHeight');
    });

    bindDomEvent(document.body, 'mousedown', async (e) => {
      if (e.button !== 0) return;
      if (getReadonlyLogTarget(e.target)) return;
      const nativeNoDrag = 'button, a, input, select, textarea, [contenteditable="true"]';
      const diySurface = e.target.closest('#pageDiy .diy-scroll');
      const diyControl = e.target.closest([
        nativeNoDrag,
        '.diy-bg-item',
        '.diy-row',
        '.diy-slider-row',
        '.diy-color-row',
        '.diy-style-grid',
        '.diy-theme-grid',
        '.diy-reset-btn'
      ].join(', '));

      // DIY 滚动区本身有 data-no-drag，单独放开空白和标题区域用于拖动窗口。
      if (diySurface && !diyControl) {
        await appWindow.startDragging();
        return;
      }

      if (e.target.closest(`${nativeNoDrag}, [data-no-drag]`)) return;
      await appWindow.startDragging();
    });

    const savedW = localStorage.getItem('diy_windowWidth');
    const savedH = localStorage.getItem('diy_windowHeight');
    if (savedW && savedH) {
      const w = parseInt(savedW, 10);
      const h = parseInt(savedH, 10);
      if (w >= 400 && h >= 225) {
        await appWindow.setSize(new tauri.window.LogicalSize(w, h));
        await appWindow.center();
      }
    }

    // 最大化及恢复期间可能连续发出 resize，只有最新的普通窗口尺寸可以写入。
    await listenWindow('tauri://resize', () => {
      const revision = ++resizeRevision;
      clearTimeout(resaveTimer);
      resaveTimer = setTimeout(async () => {
        try {
          if (!active || revision !== resizeRevision || await appWindow.isMaximized()) return;
          const [factor, phys] = await Promise.all([appWindow.scaleFactor(), appWindow.innerSize()]);
          const maximized = await appWindow.isMaximized();
          if (!active || revision !== resizeRevision || maximized) return;
          const w = Math.round(phys.width / factor);
          const h = Math.round(phys.height / factor);
          if (!Number.isFinite(w) || !Number.isFinite(h) || w < 400 || h < 225) return;
          localStorage.setItem('diy_windowWidth', w);
          localStorage.setItem('diy_windowHeight', h);
        } catch (e) { console.warn('[tauri] 保存窗口尺寸失败:', e); }
      }, 500);
    });

    freezeStyle = document.createElement('style');
    freezeStyle.id = 'freeze-on-hide';
    const freezeCSS = `
      *, *::before, *::after {
        animation-play-state: paused !important;
        transition: none !important;
      }
      :root {
        --blur-radius: 0px !important;
      }
    `;

    // 用 Tauri 原生窗口事件（visibilitychange 在 Tauri 最小化时可能不触发）
    await listenWindow('tauri://blur', () => {
      if (window._blurPauseEnabled === false) return;
      freezeStyle.textContent = freezeCSS;
      if (!freezeStyle.parentNode) document.head.appendChild(freezeStyle);
    });
    await listenWindow('tauri://focus', () => {
      freezeStyle.remove();
    });

    console.log('🖥️ Tauri 窗口控制已初始化（全窗口拖拽 + 尺寸记忆）');
  } catch (e) {
    active = false;
    clearTimeout(resaveTimer);
    freezeStyle?.remove();
    // 撤销本次部分注册，清理失败也不能掩盖最初的初始化错误。
    for (const cleanup of cleanups.reverse()) {
      try {
        Promise.resolve(cleanup()).catch(error => console.warn('[tauri] 清理窗口监听器失败:', error));
      } catch (error) {
        console.warn('[tauri] 清理窗口监听器失败:', error);
      }
    }
    console.warn('[tauri] 窗口控制初始化失败:', e);
    throw e;
  }
}

function isEditableTarget(target) {
  return target && target.closest && target.closest('input, textarea, [contenteditable="true"]');
}

function getReadonlyLogTarget(target) {
  const element = target?.closest ? target : target?.parentElement;
  return element?.closest('.oaoi-toast-msg, [data-copyable-text]') || null;
}

function getReadonlyLogSelection() {
  const selection = window.getSelection?.();
  if (!selection || selection.isCollapsed || selection.rangeCount !== 1) return null;
  const range = selection.getRangeAt(0);
  const target = getReadonlyLogTarget(range.startContainer);
  // 只放行完整落在同一日志区内的选区，不能借日志选区复制页面其他文字。
  if (!target || target !== getReadonlyLogTarget(range.endContainer)) return null;
  return { target, range, text: selection.toString() };
}

let oaoiTextContextTarget = null;
let oaoiTextContextMenu = null;
let oaoiTextContextSelection = null;

function getTextContextMenu() {
  if (oaoiTextContextMenu) return oaoiTextContextMenu;
  const menu = document.createElement('div');
  menu.id = 'oaoiTextContextMenu';
  menu.innerHTML = `
    <button type="button" data-action="copy">复制</button>
    <button type="button" data-action="paste">粘贴</button>
    <button type="button" data-action="cut">剪切</button>
  `;
  const style = document.createElement('style');
  style.textContent = `
    #oaoiTextContextMenu {
      position: fixed;
      z-index: 999999;
      display: none;
      min-width: 92px;
      padding: 5px;
      border-radius: 12px;
      border: 1px solid var(--theme-panel-border, rgba(255, 133, 169, 0.28));
      background: var(--modal-surface-white-96, rgba(255, 255, 255, 0.96));
      box-shadow: 0 12px 28px var(--theme-accent-border, rgba(255, 83, 134, 0.2));
      backdrop-filter: blur(12px);
      -webkit-user-select: none;
      user-select: none;
    }
    #oaoiTextContextMenu button {
      display: block;
      width: 100%;
      height: 28px;
      border: 0;
      border-radius: 8px;
      background: transparent;
      color: var(--theme-drop-status, #8a3d59);
      font: inherit;
      font-size: 12px;
      font-weight: 800;
      text-align: left;
      padding: 0 10px;
      cursor: pointer;
    }
    #oaoiTextContextMenu button:hover {
      background: var(--theme-accent-soft, rgba(255, 107, 138, 0.14));
      color: var(--theme-accent-strong, #e84574);
    }
  `;
  document.head.appendChild(style);
  document.body.appendChild(menu);
  menu.addEventListener('click', async e => {
    const button = e.target.closest('button[data-action]');
    if (!button || !oaoiTextContextTarget) return;
    await runTextContextAction(button.dataset.action, oaoiTextContextTarget);
    hideTextContextMenu();
  });
  oaoiTextContextMenu = menu;
  return menu;
}

function hideTextContextMenu() {
  if (oaoiTextContextMenu) oaoiTextContextMenu.style.display = 'none';
}

function showTextContextMenu(x, y, target) {
  oaoiTextContextTarget = target;
  const readonlyLog = getReadonlyLogTarget(target);
  const selection = readonlyLog ? getReadonlyLogSelection() : null;
  oaoiTextContextSelection = selection?.target === readonlyLog
    ? { text: selection.text, range: selection.range.cloneRange() }
    : null;
  const menu = getTextContextMenu();
  // 原生模态层外的节点无法点击，复制菜单应与选区处于同一弹窗。
  const host = target.closest('dialog[open]') || document.body;
  if (menu.parentElement !== host) host.appendChild(menu);
  menu.querySelectorAll('button[data-action]').forEach(button => {
    const copy = button.dataset.action === 'copy';
    button.style.display = readonlyLog && !copy ? 'none' : '';
    button.disabled = !!readonlyLog && copy && !oaoiTextContextSelection;
  });
  menu.style.display = 'block';
  const rect = menu.getBoundingClientRect();
  menu.style.left = `${Math.max(8, Math.min(x, window.innerWidth - rect.width - 8))}px`;
  menu.style.top = `${Math.max(8, Math.min(y, window.innerHeight - rect.height - 8))}px`;
}

async function runTextContextAction(action, target) {
  if (getReadonlyLogTarget(target)) {
    if (action !== 'copy' || !oaoiTextContextSelection) return;
    // 菜单点击会改变焦点，使用打开菜单时保存的日志选区。
    const { text, range } = oaoiTextContextSelection;
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      document.execCommand('copy');
    }
    return;
  }
  target.focus();
  if (action === 'paste') {
    try {
      const text = await navigator.clipboard.readText();
      insertTextAtCursor(target, text);
    } catch {
      document.execCommand('paste');
    }
    return;
  }
  document.execCommand(action);
}

function insertTextAtCursor(target, text) {
  if (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement) {
    const previousValue = target.value;
    const start = target.selectionStart;
    const end = target.selectionEnd;
    if (typeof start === 'number' && typeof end === 'number') {
      // setRangeText 不执行 maxlength 校验，菜单粘贴按剩余选区容量截取。
      const available = target.maxLength - (previousValue.length - (end - start));
      let inserted = text;
      if (target.maxLength >= 0 && available < text.length) {
        inserted = text.slice(0, Math.max(0, available));
        if (/[\uD800-\uDBFF]$/.test(inserted)) inserted = inserted.slice(0, -1);
        if (!inserted) return;
      }
      target.setRangeText(inserted, start, end, 'end');
    } else {
      // 数字框无法选区替换，完整粘贴被浏览器清空时保留原值。
      const isNumber = target.type === 'number';
      target.value = isNumber ? text.trim() : text;
      if (isNumber && target.value === '') {
        target.value = previousValue;
        return;
      }
    }
    if (target.value !== previousValue) {
      // 菜单粘贴属于一次完整编辑，补发提交事件，让仅监听 change 的设置也能保存。
      target.dispatchEvent(new Event('input', { bubbles: true }));
      target.dispatchEvent(new Event('change', { bubbles: true }));
    }
    return;
  }
  document.execCommand('insertText', false, text);
}


document.addEventListener('contextmenu', e => {
  e.preventDefault();
  const target = isEditableTarget(e.target) || getReadonlyLogTarget(e.target);
  if (!target) {
    hideTextContextMenu();
    return;
  }
  showTextContextMenu(e.clientX, e.clientY, target);
}, true);
document.addEventListener('selectstart', e => {
  if (isEditableTarget(e.target) || getReadonlyLogTarget(e.target)) return;
  e.preventDefault();
}, true);
document.addEventListener('dragstart', e => e.preventDefault(), true);
document.addEventListener('copy', e => {
  if (isEditableTarget(e.target) || getReadonlyLogSelection()) return;
  e.preventDefault();
}, true);
document.addEventListener('cut', e => {
  if (isEditableTarget(e.target)) return;
  e.preventDefault();
}, true);
document.addEventListener('keydown', e => {
  if (isEditableTarget(e.target)) return;
  const key = String(e.key || '').toLowerCase();
  if ((e.ctrlKey || e.metaKey) && (key === 'c' || key === 'x')) {
    if (key === 'c' && getReadonlyLogSelection()) return;
    e.preventDefault();
  }
}, true);
document.addEventListener('click', hideTextContextMenu, true);
window.addEventListener('blur', hideTextContextMenu);
window.addEventListener('scroll', hideTextContextMenu, true);
if (!location.hostname.includes('localhost') && !location.port) {
  document.addEventListener('keydown', e => {
    if (e.key === 'F12' || (e.ctrlKey && e.shiftKey && e.key === 'I') || (e.ctrlKey && e.shiftKey && e.key === 'J') || (e.ctrlKey && e.key === 'u')) {
      e.preventDefault();
    }
  });
}
