const OAOI_OFFLINE_REGION_MESSAGE = '当前地区暂不开放离线模式，请先登录正版账号后再启动游戏。';
const OAOI_OFFLINE_UNAVAILABLE_MESSAGE = '暂时无法确认离线启动资格，请检查网络后重试。';
let pendingOfflineAccess = null;
let offlineAvailabilityRevision = 0;

async function getOfflinePolicy() {
  const tauri = await waitForTauri();
  return tauri.core.invoke('get_offline_policy');
}

function offlineAccountCredentials() {
  const account = readActiveMsAccount();
  return {
    onlineAccountAccessToken: account?.access_token || null,
    onlineAccountUuid: account?.uuid || null,
  };
}

function sameOfflineCredentials(left, right) {
  return left.onlineAccountUuid === right.onlineAccountUuid
    && left.onlineAccountAccessToken === right.onlineAccountAccessToken;
}

function offlineAccessMessage(access) {
  return access.status === 'unavailable' ? OAOI_OFFLINE_UNAVAILABLE_MESSAGE
    : access.message || OAOI_OFFLINE_REGION_MESSAGE;
}

function requestOfflineAccess(credentials) {
  if (pendingOfflineAccess && sameOfflineCredentials(pendingOfflineAccess.credentials, credentials)) {
    return pendingOfflineAccess.promise;
  }
  const promise = (async () => {
    const tauri = await waitForTauri();
    return tauri.core.invoke('get_offline_access', credentials);
  })();
  const request = { credentials, promise };
  pendingOfflineAccess = request;
  const clear = () => { if (pendingOfflineAccess === request) pendingOfflineAccess = null; };
  void promise.then(clear, clear);
  return promise;
}

async function getOfflineAccess({ expectedAccountUuid, waitForAccountRefresh = false, retryAccountRefresh = false } = {}) {
  let checkedRefresh = false;
  for (;;) {
    const credentials = offlineAccountCredentials();
    if (expectedAccountUuid !== undefined && expectedAccountUuid !== credentials.onlineAccountUuid) {
      return { status: 'account_changed', message: '启动所选账号已改变，请重新启动游戏。' };
    }
    const access = await requestOfflineAccess(credentials).catch(error => {
      console.warn('[offline-policy] 查询离线启动资格失败:', error);
      return { status: 'unavailable' };
    });
    // 同一账号换了令牌可以重新核验，已选择的启动请求不能改用另一个账号。
    if (!sameOfflineCredentials(credentials, offlineAccountCredentials())) continue;
    if (access.status === 'allowed') return access;
    if (waitForAccountRefresh && !checkedRefresh && credentials.onlineAccountUuid) {
      checkedRefresh = true;
      const expiredByServer = access.reason === 'token_expired';
      const pending = prioritizeMsAccountRefresh(credentials.onlineAccountUuid, retryAccountRefresh, expiredByServer);
      if (pending) {
        let refreshError;
        await pending.catch(error => { refreshError = error; });
        if (!sameOfflineCredentials(credentials, offlineAccountCredentials())) continue;
        // 旧令牌被拒不能证明新授权也失效。网络或服务异常时保留偏好，启动仍需核验。
        if (refreshError && !refreshError.accountAccessDenied) return { status: 'unavailable' };
      }
    }
    return access;
  }
}

async function refreshOfflineModeAvailability(knownAccess) {
  const offlineBtn = document.getElementById('modeOffline');
  if (!offlineBtn) return;
  const revision = ++offlineAvailabilityRevision;
  const access = knownAccess ?? await getOfflineAccess();
  if (revision !== offlineAvailabilityRevision) return;
  const allowed = access.status === 'allowed';
  offlineBtn.title = allowed ? '使用离线玩家名启动' : offlineAccessMessage(access);
  offlineBtn.setAttribute('aria-description', offlineBtn.title);
  offlineBtn.classList.toggle('restricted', !allowed);
}

window.OAOI_OFFLINE_REGION_MESSAGE = OAOI_OFFLINE_REGION_MESSAGE;
window.getOfflinePolicy = getOfflinePolicy;
window.getOfflineAccess = getOfflineAccess;
window.refreshOfflineModeAvailability = refreshOfflineModeAvailability;
