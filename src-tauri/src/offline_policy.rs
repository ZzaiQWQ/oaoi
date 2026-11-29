use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const OFFLINE_REGION_MESSAGE: &str = "当前地区暂不开放离线模式，请先登录正版账号后再启动游戏。";

#[derive(Clone, Copy)]
struct VerifiedAccount {
    checked_at: Instant,
    expires_at_ms: Option<u64>,
}

impl VerifiedAccount {
    fn is_current(self) -> bool {
        self.expires_at_ms.map_or_else(
            || self.checked_at.elapsed() < Duration::from_secs(300),
            |expires| current_unix_millis() < expires,
        )
    }
}

fn verified_online_accounts() -> &'static Mutex<HashMap<String, VerifiedAccount>> {
    static VERIFIED: OnceLock<Mutex<HashMap<String, VerifiedAccount>>> = OnceLock::new();
    VERIFIED.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone, Deserialize, Serialize)]
pub struct OfflinePolicy {
    pub offline_allowed: bool,
    pub score: u8,
    pub region_cn: bool,
    pub language_zh_cn: bool,
    pub timezone_cn: bool,
    pub geo_name: Option<String>,
    pub locale_name: Option<String>,
    pub timezone_name: Option<String>,
    pub message: String,
}

#[tauri::command]
pub fn get_offline_policy() -> OfflinePolicy {
    evaluate_offline_policy()
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OfflineAccess {
    Allowed,
    Denied {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<&'static str>,
    },
    Unavailable { message: String },
}

impl OfflineAccess {
    fn into_result(self) -> Result<(), AccountVerificationError> {
        match self {
            Self::Allowed => Ok(()),
            Self::Denied { reason: Some("token_expired"), .. } => Err(AccountVerificationError::TokenExpired),
            Self::Denied { message, .. } => Err(AccountVerificationError::Denied(message)),
            Self::Unavailable { message } => Err(AccountVerificationError::Unavailable(message)),
        }
    }
}

#[tauri::command]
pub async fn get_offline_access(
    online_account_access_token: Option<String>,
    online_account_uuid: Option<String>,
) -> Result<OfflineAccess, String> {
    tokio::task::spawn_blocking(move || {
        offline_access(
            online_account_access_token.as_deref(),
            online_account_uuid.as_deref(),
        )
    })
    .await
    .map_err(|error| format!("查询离线启动资格失败：{error}"))
}

pub(crate) fn ensure_launch_allowed(
    access_token: Option<&str>,
    uuid: Option<&str>,
    online_account_access_token: Option<&str>,
    online_account_uuid: Option<&str>,
) -> Result<(), AccountVerificationError> {
    if let Some(token) = access_token
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "0")
    {
        let uuid = uuid.ok_or_else(|| AccountVerificationError::Denied(
            "正版账号凭据不完整，请在设置页重新登录。".to_string(),
        ))?;
        return ensure_current_online_account(uuid, token, verify_online_account);
    }

    offline_access(online_account_access_token, online_account_uuid).into_result()
}

fn offline_access(access_token: Option<&str>, uuid: Option<&str>) -> OfflineAccess {
    let account = uuid.zip(access_token);
    if account.is_some_and(|(uuid, token)| verified_online_account(uuid, token).is_some())
        || evaluate_offline_policy().offline_allowed
    {
        return OfflineAccess::Allowed;
    }
    let Some((uuid, token)) = account else {
        return OfflineAccess::Denied {
            message: OFFLINE_REGION_MESSAGE.to_string(),
            reason: None,
        };
    };
    match verify_online_account(uuid, token) {
        Ok(()) => OfflineAccess::Allowed,
        Err(AccountVerificationError::TokenExpired) => OfflineAccess::Denied {
            message: ONLINE_ACCOUNT_EXPIRED_MESSAGE.to_string(),
            reason: Some("token_expired"),
        },
        Err(AccountVerificationError::Denied(message)) => OfflineAccess::Denied { message, reason: None },
        Err(AccountVerificationError::Unavailable(message)) => {
            OfflineAccess::Unavailable { message }
        }
    }
}

pub fn mark_online_account_verified(uuid: &str, access_token: &str, expires_at_ms: Option<u64>) {
    let Some(key) = verified_account_key(uuid, access_token) else {
        return;
    };
    if let Ok(mut verified) = verified_online_accounts().lock() {
        verified.insert(
            key,
            VerifiedAccount {
                checked_at: Instant::now(),
                expires_at_ms,
            },
        );
    }
}

fn verified_online_account(uuid: &str, access_token: &str) -> Option<VerifiedAccount> {
    let key = verified_account_key(uuid, access_token)?;
    verified_online_accounts().lock().ok()?.get(&key).copied()
}

fn verified_account_key(uuid: &str, access_token: &str) -> Option<String> {
    let uuid = normalize_uuid(uuid);
    let access_token = access_token.trim();
    if !valid_identity(&uuid, access_token) {
        return None;
    }
    let digest = sha1_smol::Sha1::from(access_token).digest().bytes();
    let fingerprint = digest
        .iter()
        .map(|byte| format!("{:02x}", byte))
        .collect::<String>();
    Some(format!("{}:{}", uuid, fingerprint))
}

fn valid_identity(uuid: &str, token: &str) -> bool {
    uuid.len() == 32
        && uuid.bytes().all(|byte| byte.is_ascii_hexdigit())
        && !token.is_empty()
        && token != "0"
        && token.len() <= 16 * 1024
        && token.bytes().all(|byte| byte.is_ascii_graphic())
}

fn ensure_current_online_account(
    uuid: &str,
    token: &str,
    verify: impl FnOnce(&str, &str) -> Result<(), AccountVerificationError>,
) -> Result<(), AccountVerificationError> {
    // 正版启动复用未过期令牌，离线许可可使用历史核验记录。
    if verified_online_account(uuid, token).is_some_and(VerifiedAccount::is_current) {
        Ok(())
    } else {
        verify(uuid, token)
    }
}

pub(crate) const ONLINE_ACCOUNT_EXPIRED_MESSAGE: &str = "正版账号访问令牌已失效，请刷新账号后再启动。";

#[derive(Debug)]
pub(crate) enum AccountVerificationError {
    TokenExpired,
    Denied(String),
    Unavailable(String),
}

fn ensure_profile_response(status: reqwest::StatusCode) -> Result<(), AccountVerificationError> {
    use AccountVerificationError::{Denied, TokenExpired, Unavailable};

    // 只有 401 证明访问令牌失效，档案缺失和网络异常不能触发反复换票。
    match status.as_u16() {
        200 => Ok(()),
        401 => Err(TokenExpired),
        403 | 404 => Err(Denied(
            "正版账号缺少 Java 版档案或访问权限，请在设置页检查账号。".to_string(),
        )),
        _ => Err(Unavailable(format!("验证正版账号失败: HTTP {status}"))),
    }
}

fn verify_online_account(uuid: &str, access_token: &str) -> Result<(), AccountVerificationError> {
    use AccountVerificationError::{Denied, Unavailable};

    let expected_uuid = normalize_uuid(uuid);
    if !valid_identity(&expected_uuid, access_token.trim()) {
        return Err(Denied(
            "正版账号凭据不完整，请在设置页重新登录。".to_string(),
        ));
    }
    let request_timeout = Duration::from_secs(15);
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(request_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|e| Unavailable(format!("创建正版账号验证客户端失败: {}", e)))?;
    let response = client
        .get("https://api.minecraftservices.com/minecraft/profile")
        .timeout(request_timeout)
        .bearer_auth(access_token.trim())
        .send()
        .map_err(|e| Unavailable(format!("验证正版账号失败: {}", e)))?;
    ensure_profile_response(response.status())?;
    let profile = crate::auth::read_auth_json(response, "正版账号档案").map_err(Unavailable)?;
    let actual_uuid = profile
        .get("id")
        .and_then(|value| value.as_str())
        .map(normalize_uuid)
        .ok_or_else(|| Unavailable("正版账号信息缺少 UUID".to_string()))?;
    if actual_uuid != expected_uuid {
        return Err(Denied("正版账号 UUID 与登录凭据不匹配".to_string()));
    }
    mark_online_account_verified(&expected_uuid, access_token, None);
    Ok(())
}

fn normalize_uuid(uuid: &str) -> String {
    uuid.trim().replace('-', "").to_ascii_lowercase()
}

#[cfg(test)]
mod account_tests {
    use super::*;

    #[test]
    fn 正版启动复用未过期凭据并核验其他凭据() {
        let uuid = "1234567890abcdef1234567890abcdef";
        let expires = current_unix_millis().saturating_add(60_000);
        mark_online_account_verified(uuid, "login-token-fixture", Some(expires));
        ensure_current_online_account(uuid, "login-token-fixture", |_, _| {
            panic!("有效的同一令牌不重复请求官方服务")
        })
        .unwrap();

        mark_online_account_verified(uuid, "expired-token-fixture", Some(1));
        for token in ["expired-token-fixture", "previous-version-token"] {
            let result = ensure_current_online_account(uuid, token, |actual_uuid, actual_token| {
                assert_eq!(actual_uuid, uuid);
                assert_eq!(actual_token, token);
                Err(AccountVerificationError::TokenExpired)
            });
            assert!(matches!(result, Err(AccountVerificationError::TokenExpired)));
        }
        assert!(verified_online_account(uuid, "expired-token-fixture").is_some());
    }

    #[test]
    fn 仅官方401回执触发正版凭据刷新() {
        use reqwest::StatusCode;
        assert!(matches!(ensure_profile_response(StatusCode::UNAUTHORIZED), Err(AccountVerificationError::TokenExpired)));
        for status in [StatusCode::FORBIDDEN, StatusCode::NOT_FOUND] {
            assert!(matches!(ensure_profile_response(status), Err(AccountVerificationError::Denied(_))));
        }
        for status in [StatusCode::TOO_MANY_REQUESTS, StatusCode::SERVICE_UNAVAILABLE] {
            assert!(matches!(ensure_profile_response(status), Err(AccountVerificationError::Unavailable(_))));
        }
    }
}

fn evaluate_offline_policy() -> OfflinePolicy {
    let geo_name = platform::geo_name();
    let locale_name = platform::locale_name();
    let timezone_name = platform::timezone_name();

    let region_cn = geo_name
        .as_deref()
        .map(|value| value.eq_ignore_ascii_case("CN"))
        .unwrap_or(false);
    let language_zh_cn = locale_name.as_deref().map(is_zh_cn_locale).unwrap_or(false)
        || platform::ui_language_is_zh_cn();
    let timezone_cn = timezone_name
        .as_deref()
        .map(is_china_timezone)
        .unwrap_or(false);
    let score = [region_cn, language_zh_cn, timezone_cn]
        .into_iter()
        .filter(|value| *value)
        .count() as u8;

    OfflinePolicy {
        offline_allowed: score >= 2,
        score,
        region_cn,
        language_zh_cn,
        timezone_cn,
        geo_name,
        locale_name,
        timezone_name,
        message: OFFLINE_REGION_MESSAGE.to_string(),
    }
}

fn current_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn is_zh_cn_locale(value: &str) -> bool {
    let normalized = value.trim().replace('_', "-").to_ascii_lowercase();
    normalized == "zh-cn"
        || normalized.starts_with("zh-cn-")
        || normalized == "zh-hans-cn"
        || normalized.starts_with("zh-hans-cn-")
}

fn is_china_timezone(value: &str) -> bool {
    let normalized = value.trim().to_ascii_lowercase();
    normalized == "china standard time"
        || normalized == "asia/shanghai"
        || normalized.contains("中国标准时间")
}

#[cfg(windows)]
mod platform {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[repr(C)]
    struct DynamicTimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: SystemTime,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: SystemTime,
        daylight_bias: i32,
        timezone_key_name: [u16; 128],
        dynamic_daylight_time_disabled: u8,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetUserDefaultGeoName(geo_name: *mut u16, geo_name_count: i32) -> i32;
        fn GetUserDefaultLocaleName(locale_name: *mut u16, locale_name_count: i32) -> i32;
        fn GetSystemDefaultLocaleName(locale_name: *mut u16, locale_name_count: i32) -> i32;
        fn GetUserDefaultUILanguage() -> u16;
        fn GetSystemDefaultUILanguage() -> u16;
        fn GetDynamicTimeZoneInformation(info: *mut DynamicTimeZoneInformation) -> u32;
    }

    pub fn geo_name() -> Option<String> {
        read_win_string(16, |buf, len| unsafe { GetUserDefaultGeoName(buf, len) })
    }

    pub fn locale_name() -> Option<String> {
        read_win_string(85, |buf, len| unsafe { GetUserDefaultLocaleName(buf, len) }).or_else(
            || {
                read_win_string(85, |buf, len| unsafe {
                    GetSystemDefaultLocaleName(buf, len)
                })
            },
        )
    }

    pub fn ui_language_is_zh_cn() -> bool {
        unsafe { GetUserDefaultUILanguage() == 0x0804 || GetSystemDefaultUILanguage() == 0x0804 }
    }

    pub fn timezone_name() -> Option<String> {
        let mut info: DynamicTimeZoneInformation = unsafe { std::mem::zeroed() };
        let _ = unsafe { GetDynamicTimeZoneInformation(&mut info) };
        wide_array_to_string(&info.timezone_key_name)
            .or_else(|| wide_array_to_string(&info.standard_name))
    }

    fn read_win_string<F>(capacity: usize, reader: F) -> Option<String>
    where
        F: FnOnce(*mut u16, i32) -> i32,
    {
        let mut buf = vec![0u16; capacity];
        let len = reader(buf.as_mut_ptr(), buf.len() as i32);
        if len <= 1 {
            return None;
        }
        wide_array_to_string(&buf[..len as usize])
    }

    fn wide_array_to_string(value: &[u16]) -> Option<String> {
        let len = value.iter().position(|ch| *ch == 0).unwrap_or(value.len());
        if len == 0 {
            return None;
        }
        let text = OsString::from_wide(&value[..len])
            .to_string_lossy()
            .trim()
            .to_string();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }
}

#[cfg(not(windows))]
mod platform {
    pub fn geo_name() -> Option<String> {
        std::env::var("LC_ALL")
            .or_else(|_| std::env::var("LANG"))
            .ok()
            .and_then(|value| value.split('.').next().map(str::to_string))
    }

    pub fn locale_name() -> Option<String> {
        std::env::var("LC_ALL")
            .or_else(|_| std::env::var("LANG"))
            .ok()
            .and_then(|value| value.split('.').next().map(|v| v.replace('_', "-")))
    }

    pub fn ui_language_is_zh_cn() -> bool {
        false
    }

    pub fn timezone_name() -> Option<String> {
        std::env::var("TZ").ok()
    }
}
