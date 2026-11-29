use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

const MS_LOGIN_SCOPE: &str = "XboxLive.signin XboxLive.offline_access";
const AUTH_RESPONSE_MAX_BYTES: u64 = 1024 * 1024;

pub(crate) fn ms_client_id() -> Result<String, String> {
    let client_id = crate::secrets::get_ms_client_id();
    if client_id.trim().is_empty() {
        return Err("此构建未配置微软登录 Client ID，请使用配置完整的正式版".to_string());
    }
    Ok(client_id)
}

struct ActiveLogin {
    id: Option<String>,
    cancelled: Arc<CancellationToken>,
}

struct LoginState {
    active: Option<ActiveLogin>,
    cancelled_ids: VecDeque<(String, Instant)>,
}

static LOGIN_STATE: Mutex<LoginState> = Mutex::new(LoginState {
    active: None,
    cancelled_ids: VecDeque::new(),
});

impl LoginState {
    fn prune_cancelled(&mut self, now: Instant) {
        self.cancelled_ids
            .retain(|(_, time)| now.duration_since(*time) < Duration::from_secs(300));
    }
}

fn validate_login_id(id: Option<&str>) -> Result<(), String> {
    if id.is_some_and(|id| {
        id.is_empty() || id.len() > 128 || !id.bytes().all(|byte| byte.is_ascii_graphic())
    }) {
        return Err("登录会话标识无效".to_string());
    }
    Ok(())
}

struct LoginAttempt(Arc<CancellationToken>);

impl LoginAttempt {
    fn start(id: Option<String>) -> Result<Self, String> {
        validate_login_id(id.as_deref())?;
        let mut state = LOGIN_STATE.lock().map_err(|_| "无法获取登录状态")?;
        state.prune_cancelled(Instant::now());
        if let Some(id) = id.as_ref() {
            if state
                .cancelled_ids
                .iter()
                .any(|(cancelled, _)| cancelled == id)
            {
                return Err("用户取消了登录".to_string());
            }
            if state.active.as_ref().and_then(|active| active.id.as_ref()) == Some(id) {
                return Err("登录会话正在等待授权".to_string());
            }
        }
        let flag = Arc::new(CancellationToken::new());
        // 已取消的迟到请求不能取代正在运行的另一次登录。
        if let Some(previous) = state.active.replace(ActiveLogin {
            id,
            cancelled: flag.clone(),
        }) {
            previous.cancelled.cancel();
        }
        Ok(Self(flag))
    }

    async fn run_until_cancelled<T>(
        &self,
        flow: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        tokio::select! {
            biased;
            _ = self.0.cancelled() => Err("用户取消了登录".to_string()),
            value = flow => value,
        }
    }

    fn ensure_active(&self) -> Result<(), String> {
        if self.0.is_cancelled() {
            Err("用户取消了登录".to_string())
        } else {
            Ok(())
        }
    }
}

impl Drop for LoginAttempt {
    fn drop(&mut self) {
        if let Ok(mut state) = LOGIN_STATE.lock() {
            if state
                .active
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&active.cancelled, &self.0))
            {
                state.active = None;
            }
        }
    }
}

#[tauri::command]
pub fn cancel_ms_login(attempt_id: Option<String>) -> Result<String, String> {
    validate_login_id(attempt_id.as_deref())?;
    let mut state = LOGIN_STATE.lock().map_err(|_| "无法获取登录状态")?;
    if let Some(active) = state
        .active
        .as_ref()
        .filter(|active| active.id == attempt_id)
    {
        active.cancelled.cancel();
    } else if attempt_id.is_none() {
        return Ok("idle".to_string());
    }
    if let Some(id) = attempt_id {
        // 窗口线程的取消命令可能先于异步启动命令到达。
        let now = Instant::now();
        state.prune_cancelled(now);
        state
            .cancelled_ids
            .retain(|(cancelled, _)| cancelled != &id);
        if state.cancelled_ids.len() >= 128 {
            state.cancelled_ids.pop_front();
        }
        state.cancelled_ids.push_back((id, now));
    }
    Ok("cancelled".to_string())
}

#[derive(Serialize, Clone)]
pub struct McProfile {
    pub name: String,
    pub uuid: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub access_token_expires_at_ms: Option<u64>,
}

fn login_callback_result(
    method: &tiny_http::Method,
    path: &str,
    expected_state: &str,
) -> Option<Result<String, String>> {
    if *method != tiny_http::Method::Get || !path.starts_with('/') {
        return None;
    }
    let url = url::Url::parse(&format!("http://localhost{path}")).ok()?;
    if url.path() != "/" {
        return None;
    }
    // 回调只处理与本次授权 state 匹配的请求。
    let mut states = url.query_pairs().filter(|(key, _)| key == "state");
    if !states
        .next()
        .is_some_and(|(_, state)| state == expected_state)
        || states.next().is_some()
    {
        return None;
    }
    let code = url
        .query_pairs()
        .find(|(key, value)| key == "code" && !value.is_empty());
    if let Some((_, code)) = code {
        return Some(Ok(code.into_owned()));
    }
    let denied = url
        .query_pairs()
        .find(|(key, value)| key == "error_description" && !value.is_empty())
        .or_else(|| url.query_pairs().find(|(key, _)| key == "error"));
    denied.map(|(_, message)| Err(format!("登录被拒绝: {}", message)))
}

fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn microsoft_authorize_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
) -> url::Url {
    let mut url =
        url::Url::parse("https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize")
            .expect("微软授权地址应为合法的固定 URL");
    url.query_pairs_mut().extend_pairs([
        ("client_id", client_id),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("response_mode", "query"),
        ("scope", MS_LOGIN_SCOPE),
        ("prompt", "select_account"),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ]);
    url
}

fn authorization_code_form<'a>(
    client_id: &'a str,
    code: &'a str,
    redirect_uri: &'a str,
    verifier: &'a str,
) -> [(&'static str, &'a str); 6] {
    [
        ("client_id", client_id),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("grant_type", "authorization_code"),
        ("scope", MS_LOGIN_SCOPE),
        ("code_verifier", verifier),
    ]
}

#[cfg(windows)]
fn browser_open_result(result: isize, label: &str, scheme: &str) -> Result<(), String> {
    match result {
        33.. => Ok(()),
        27 | 31 => Err(format!("无法打开{label}，请先在 Windows 设置中为 {scheme} 选择默认浏览器。")),
        code => Err(format!("无法打开{label}，Windows 浏览器启动错误码 {code}。")),
    }
}

#[cfg(windows)]
pub(crate) fn open_default_browser(url: &url::Url, label: &str) -> Result<(), String> {
    use std::ptr::null;
    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(reserved: *const std::ffi::c_void, flags: u32) -> i32;
        fn CoUninitialize();
    }
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            window: *const std::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
    }
    let scheme = url.scheme().to_ascii_uppercase();
    let url: Vec<_> = url.as_str().encode_utf16().chain([0]).collect();
    // 部分默认浏览器通过 COM 打开链接。已有其他 COM 模型的工作线程沿用原模型。
    let com = unsafe { CoInitializeEx(null(), 0x2 | 0x4) };
    if com < 0 && com as u32 != 0x80010106 {
        return Err(format!("无法初始化 Windows 默认浏览器，错误码 {com:#x}。"));
    }
    let result = unsafe { ShellExecuteW(null(), null(), url.as_ptr(), null(), null(), 1) };
    if com >= 0 {
        unsafe { CoUninitialize() };
    }
    browser_open_result(result, label, &scheme)
}

#[tauri::command]
pub async fn start_ms_login(attempt_id: Option<String>) -> Result<McProfile, String> {
    let attempt = LoginAttempt::start(attempt_id)?;
    let client_id = ms_client_id()?;

    let callback_client_id = client_id.clone();
    let (attempt, code, redirect_uri, verifier) = tauri::async_runtime::spawn_blocking(move || {
        attempt.ensure_active()?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("无法绑定端口: {}", e))?;
        let port = listener.local_addr()
            .map_err(|e| format!("获取端口失败: {}", e))?.port();
        let redirect_uri = format!("http://localhost:{}", port);

        let server = tiny_http::Server::from_listener(listener, None)
            .map_err(|e| format!("无法启动服务器: {}", e))?;

        attempt.ensure_active()?;
        let state = format!("{:032x}", rand::random::<u128>());
        // PKCE 校验值仅用于本次授权，回调使用已注册的 localhost。
        let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let auth_url = microsoft_authorize_url(
            &callback_client_id,
            &redirect_uri,
            &state,
            &pkce_challenge(&verifier),
        );
        open_default_browser(&auth_url, "微软登录页面")?;

        // 所有回环请求共用同一个截止时间。
        let deadline = Instant::now() + Duration::from_secs(120);
        let (request, code) = loop {
            attempt.ensure_active()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("登录超时（2分钟）".to_string());
            }
            let Some(request) = server.recv_timeout(remaining.min(Duration::from_secs(1)))
                .map_err(|error| format!("监听失败: {}", error))?
            else {
                continue;
            };
            match login_callback_result(request.method(), request.url(), &state) {
                Some(Ok(code)) => break (request, code),
                Some(Err(error)) => {
                    let _ = request.respond(tiny_http::Response::empty(400));
                    return Err(error);
                }
                None => {
                    let _ = request.respond(tiny_http::Response::empty(404));
                }
            }
        };
        attempt.ensure_active()?;

        // 浏览器只确认授权码已收到，账号档案验证完成后才算登录成功。
        let resp = tiny_http::Response::from_string(
            "<html><body style='text-align:center;font-family:sans-serif;padding:50px'>\
             <h1>已收到微软授权</h1><p>请返回启动器查看登录结果</p>\
             <script>setTimeout(()=>window.close(),2000)</script></body></html>"
        ).with_header("Content-Type: text/html; charset=utf-8".parse::<tiny_http::Header>().unwrap());
        let _ = request.respond(resp);

        Ok::<_, String>((attempt, code, redirect_uri, verifier))
    })
    .await
    .map_err(|error| format!("登录线程崩溃: {error}"))??;

    let profile = attempt.run_until_cancelled(async {
        let client = build_signin_client()?;
        let token_resp = client
            .post("https://login.microsoftonline.com/consumers/oauth2/v2.0/token")
            .form(&authorization_code_form(
                &client_id,
                &code,
                &redirect_uri,
                &verifier,
            ))
            .send()
            .await
            .map_err(|error| format!("换取Token失败: {error}"))?;
        let token_json = parse_signin_response(token_resp, "微软换取令牌").await?;
        let ms_token = token_json["access_token"].as_str()
            .ok_or_else(|| "微软授权响应缺少访问令牌，请重新登录。".to_string())?;
        let refresh_token = token_json["refresh_token"].as_str().map(str::to_string);

        exchange_to_mc_profile(&client, ms_token, refresh_token).await
    }).await?;
    attempt.ensure_active()?;
    cache_verified_profile(&profile);
    Ok(profile)
}

#[tauri::command]
pub async fn refresh_ms_login(refresh_token: String) -> Result<McProfile, String> {
    let client = build_signin_client()?;
    let client_id = ms_client_id()?;
    let token_resp = client
        .post("https://login.microsoftonline.com/consumers/oauth2/v2.0/token")
        .form(&[
            ("client_id", client_id.as_str()),
            ("refresh_token", refresh_token.as_str()),
            ("grant_type", "refresh_token"),
            ("scope", MS_LOGIN_SCOPE),
        ])
        .send()
        .await
        .map_err(|error| format!("刷新Token失败: {error}"))?;
    let token_json = parse_signin_response(token_resp, "微软刷新令牌").await?;
    let ms_token = token_json["access_token"]
        .as_str()
        .ok_or_else(|| "微软刷新响应缺少访问令牌，请重新登录。".to_string())?;
    let new_refresh = token_json["refresh_token"].as_str().map(str::to_string);

    let profile = exchange_to_mc_profile(&client, ms_token, new_refresh).await?;
    cache_verified_profile(&profile);
    Ok(profile)
}

fn cache_verified_profile(profile: &McProfile) {
    crate::offline_policy::mark_online_account_verified(
        &profile.uuid,
        &profile.access_token,
        profile.access_token_expires_at_ms,
    );
}

fn no_minecraft_profile_message() -> String {
    "这个微软账号没有 Minecraft Java 版，无法作为正版账号登录。请确认这个账号已经购买 Minecraft Java 版，并且已经在 Minecraft 官网创建过游戏名。".to_string()
}

fn minecraft_service_error(prefix: &str, status: u16, body: &serde_json::Value) -> String {
    let detail = body
        .get("errorMessage")
        .or_else(|| body.get("message"))
        .and_then(|v| v.as_str())
        .or_else(|| body.get("error").and_then(|v| v.as_str()))
        .unwrap_or("");

    match status {
        401 => format!("{}失败：登录状态已失效，请重新登录微软账号。", prefix),
        429 => format!("{}失败：请求太频繁，请稍后再试。", prefix),
        500..=599 => format!("{}失败：服务暂时异常，请稍后再试。", prefix),
        _ if !detail.is_empty() => format!("{}失败({}): {}", prefix, status, detail),
        _ => format!("{}失败({})，请稍后重试。", prefix, status),
    }
}

fn signin_redirect_allowed(origin: &url::Url, destination: &url::Url) -> bool {
    destination.scheme() == "https"
        && destination.origin() == origin.origin()
        && destination.username().is_empty()
        && destination.password().is_none()
}

fn build_signin_client() -> Result<reqwest::Client, String> {
    let default_redirects = reqwest::redirect::Policy::default();
    reqwest::Client::builder()
        // 请求期限同时覆盖响应头与正文。
        .timeout(Duration::from_secs(30))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            // 授权凭据只允许跟随同源 HTTPS 跳转。
            if attempt
                .previous()
                .first()
                .is_some_and(|source| signin_redirect_allowed(source, attempt.url()))
            {
                default_redirects.redirect(attempt)
            } else {
                attempt.error("登录服务跳转到了不同站点")
            }
        }))
        .build()
        .map_err(|error| format!("创建登录连接失败：{error}"))
}

pub(crate) fn read_auth_json(
    reader: impl std::io::Read,
    stage: &str,
) -> Result<serde_json::Value, String> {
    use std::io::Read;

    // 上限以解压后实际读取的字节为准，处理没有 Content-Length 的响应。
    let mut body = Vec::new();
    reader
        .take(AUTH_RESPONSE_MAX_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|error| format!("读取{stage}响应失败：{error}"))?;
    if body.len() as u64 > AUTH_RESPONSE_MAX_BYTES {
        return Err(format!("{stage}响应超过大小限制"));
    }
    serde_json::from_slice(&body).map_err(|error| format!("{stage}响应解析失败：{error}"))
}

async fn read_signin_json(
    mut response: reqwest::Response,
    stage: &str,
    limit: usize,
) -> Result<serde_json::Value, String> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await
        .map_err(|error| format!("读取{stage}响应失败：{error}"))?
    {
        if chunk.len() > limit - body.len() {
            return Err(format!("{stage}响应超过大小限制"));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|error| format!("{stage}响应解析失败：{error}"))
}

async fn parse_signin_response(
    response: reqwest::Response,
    stage: &str,
) -> Result<serde_json::Value, String> {
    let status = response.status();
    if status.is_success() {
        return read_signin_json(response, stage, AUTH_RESPONSE_MAX_BYTES as usize).await;
    }
    // HTTP 限流和服务故障优先于令牌字段。只识别标准错误代码，不显示响应正文。
    if status == reqwest::StatusCode::BAD_REQUEST {
        let body = read_signin_json(response, stage, 64 * 1024).await;
        if body.is_ok_and(|body| {
            matches!(
                body["error"].as_str(),
                Some("invalid_grant" | "interaction_required")
            )
        }) {
            return Err(format!("{stage}失败：授权已失效，请重新登录微软账号。"));
        }
    }
    Err(minecraft_service_error(
        stage,
        status.as_u16(),
        &serde_json::Value::Null,
    ))
}

async fn parse_minecraft_response(
    response: reqwest::Response,
    stage: &str,
    missing_profile_on_404: bool,
) -> Result<serde_json::Value, String> {
    let status = response.status().as_u16();
    match status {
        200 => read_signin_json(response, stage, AUTH_RESPONSE_MAX_BYTES as usize).await,
        404 if missing_profile_on_404 => Err(no_minecraft_profile_message()),
        401 | 429 | 500..=599 => Err(minecraft_service_error(
            stage,
            status,
            &serde_json::Value::Null,
        )),
        _ => {
            let body = read_signin_json(response, stage, 64 * 1024).await
                .unwrap_or(serde_json::Value::Null);
            Err(minecraft_service_error(stage, status, &body))
        }
    }
}

fn friendly_xsts_error(status: u16, xsts_json: &serde_json::Value) -> String {
    if status == 429 {
        return "Xbox 授权请求过于频繁，请稍后再试。".to_string();
    }
    if status >= 500 {
        return "Xbox 授权服务暂时异常，请稍后再试。".to_string();
    }
    match xsts_json.get("XErr").and_then(|v| v.as_i64()) {
        Some(2148916233) => "这个微软账号还没有 Xbox 档案，无法完成 Minecraft 正版登录。请先打开 Xbox 官网或 Minecraft 官网完成账号档案设置。".to_string(),
        Some(2148916235) => "这个微软账号所在地区暂时无法使用 Xbox Live，请检查账号地区设置。".to_string(),
        Some(2148916236) | Some(2148916237) => "这个微软账号需要成人账号完成家庭/年龄验证后，才能用于 Minecraft 正版登录。".to_string(),
        Some(2148916238) => "这个微软账号是儿童账号，当前家庭设置不允许登录 Xbox Live / Minecraft。请在 Microsoft 家庭安全设置里放行。".to_string(),
        _ if status == 200 => "Xbox 授权响应缺少有效令牌，请稍后再试。".to_string(),
        _ => minecraft_service_error("Xbox 授权", status, xsts_json),
    }
}

fn xbox_credentials(response: &serde_json::Value) -> Result<(&str, &str), String> {
    // 非完整响应也可能已返回令牌，错误消息只指出缺少的字段。
    let token = response["Token"].as_str().ok_or("Xbox 登录响应缺少访问令牌")?;
    let user_hash = response["DisplayClaims"]["xui"][0]["uhs"]
        .as_str()
        .ok_or("Xbox 登录响应缺少用户标识")?;
    Ok((token, user_hash))
}

async fn exchange_to_mc_profile(
    client: &reqwest::Client,
    ms_token: &str,
    refresh_token: Option<String>,
) -> Result<McProfile, String> {
    let xbox_resp = client.post("https://user.auth.xboxlive.com/user/authenticate")
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "Properties": { "AuthMethod": "RPS", "SiteName": "user.auth.xboxlive.com", "RpsTicket": format!("d={}", ms_token) },
            "RelyingParty": "http://auth.xboxlive.com", "TokenType": "JWT"
        })).send().await.map_err(|e| format!("Xbox失败: {}", e))?;
    let xbox_json = parse_signin_response(xbox_resp, "Xbox 登录").await?;
    let (xbox_token, user_hash) = xbox_credentials(&xbox_json)?;

    let xsts_resp = client
        .post("https://xsts.auth.xboxlive.com/xsts/authorize")
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "Properties": { "SandboxId": "RETAIL", "UserTokens": [xbox_token] },
            "RelyingParty": "rp://api.minecraftservices.com/", "TokenType": "JWT"
        }))
        .send()
        .await
        .map_err(|e| format!("XSTS失败: {}", e))?;
    let xsts_status = xsts_resp.status().as_u16();
    let xsts_json = read_signin_json(xsts_resp, "Xbox 授权", AUTH_RESPONSE_MAX_BYTES as usize).await.map_err(|error| {
        if xsts_status == 200 {
            error
        } else {
            friendly_xsts_error(xsts_status, &serde_json::Value::Null)
        }
    })?;
    if xsts_status != 200 {
        return Err(friendly_xsts_error(xsts_status, &xsts_json));
    }
    let xsts_token = xsts_json["Token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| friendly_xsts_error(xsts_status, &xsts_json))?;

    let mc_resp = client.post("https://api.minecraftservices.com/authentication/login_with_xbox")
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "identityToken": format!("XBL3.0 x={};{}", user_hash, xsts_token) }))
        .send().await.map_err(|e| format!("MC认证失败: {}", e))?;
    let mc_json = parse_minecraft_response(mc_resp, "Minecraft 认证", false).await?;
    let mc_token = mc_json["access_token"]
        .as_str()
        .ok_or_else(|| "Minecraft 认证响应缺少访问令牌，请重新登录。".to_string())?;
    let access_token_expires_at_ms = mc_json["expires_in"].as_u64().and_then(|seconds| {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis()
            .try_into()
            .ok()?;
        seconds.checked_mul(1000)?.checked_add(now_ms)
    });

    let profile_resp = client
        .get("https://api.minecraftservices.com/minecraft/profile")
        .header("Authorization", format!("Bearer {}", mc_token))
        .send()
        .await
        .map_err(|e| format!("档案失败: {}", e))?;
    let profile_json = parse_minecraft_response(profile_resp, "读取 Minecraft 档案", true).await?;
    let name = profile_json["name"].as_str().ok_or_else(|| {
        "Minecraft 档案信息不完整：没有玩家名。请先在 Minecraft 官网创建游戏名。".to_string()
    })?;
    let uuid = profile_json["id"]
        .as_str()
        .ok_or_else(|| "Minecraft 档案信息不完整：没有 UUID。请稍后重试。".to_string())?;

    Ok(McProfile {
        name: name.to_string(),
        uuid: uuid.to_string(),
        access_token: mc_token.to_string(),
        refresh_token,
        access_token_expires_at_ms,
    })
}

// 开关仅控制游戏下载校验。
pub(crate) const GAME_DOWNLOAD_REQUIRES_ACCOUNT: bool = false;

#[tauri::command]
pub fn game_download_requires_account() -> bool {
    GAME_DOWNLOAD_REQUIRES_ACCOUNT
}

fn game_download_uuid(value: &str) -> Option<String> {
    let valid_shape = value.len() == 32
        || (value.len() == 36
            && [8, 13, 18, 23]
                .into_iter()
                .all(|index| value.as_bytes()[index] == b'-'));
    if !valid_shape {
        return None;
    }
    let normalized = value.replace('-', "");
    (normalized.len() == 32 && normalized.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| normalized.to_ascii_lowercase())
}

pub(crate) const GAME_DOWNLOAD_LOGIN_REQUIRED_MESSAGE: &str =
    "下载游戏前请先登录有效的 Minecraft Java 正版账号。";

fn game_download_credentials<'a>(
    access_token: Option<&'a str>,
    uuid: Option<&str>,
) -> Result<(&'a str, String), String> {
    let token = access_token
        .filter(|token| {
            !token.is_empty()
                && *token != "0"
                && token.len() <= 16 * 1024
                && token.bytes().all(|byte| byte.is_ascii_graphic())
        })
        .ok_or_else(|| GAME_DOWNLOAD_LOGIN_REQUIRED_MESSAGE.to_string())?;
    let uuid = uuid
        .and_then(game_download_uuid)
        .ok_or_else(|| "正版账号信息不完整，请重新登录后再下载游戏。".to_string())?;
    Ok((token, uuid))
}

const GAME_DOWNLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const GAME_DOWNLOAD_PROFILE_URL: &str = "https://api.minecraftservices.com/minecraft/profile";
const GAME_DOWNLOAD_MAX_PROFILE_SIZE: usize = 64 * 1024;
const GAME_DOWNLOAD_CONNECTION_ERROR: &str =
    "无法连接 Minecraft 官方服务验证正版账号，请检查网络后重试。";
const GAME_DOWNLOAD_READ_ERROR: &str = "读取正版账号验证结果失败，请检查网络后重试。";

fn build_game_download_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(GAME_DOWNLOAD_REQUEST_TIMEOUT)
        // 档案验证固定使用官方地址，禁止跳转。
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|_| "无法创建正版账号验证连接，请稍后重试。".to_string())
}

pub(crate) const GAME_DOWNLOAD_ACCOUNT_EXPIRED_MESSAGE: &str =
    "正版账号登录状态已失效，请重新登录后再下载游戏。";

pub(crate) fn ensure_game_download_allowed(
    access_token: Option<&str>,
    uuid: Option<&str>,
) -> Result<(), String> {
    if !GAME_DOWNLOAD_REQUIRES_ACCOUNT {
        return Ok(());
    }
    let (token, expected_uuid) = game_download_credentials(access_token, uuid)?;
    let client = build_game_download_client()?;
    verify_game_download_profile(
        &client,
        GAME_DOWNLOAD_PROFILE_URL,
        token,
        &expected_uuid,
        GAME_DOWNLOAD_REQUEST_TIMEOUT,
    )
}

pub(crate) async fn ensure_game_download_allowed_async(
    access_token: Option<&str>,
    uuid: Option<&str>,
) -> Result<(), String> {
    let (token, expected_uuid) = game_download_credentials(access_token, uuid)?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(GAME_DOWNLOAD_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("OAOI-Launcher/1.0")
        .build()
        .map_err(|_| "无法创建正版账号验证连接，请稍后重试。".to_string())?;
    let mut response = client
        .get(GAME_DOWNLOAD_PROFILE_URL)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| GAME_DOWNLOAD_CONNECTION_ERROR.to_string())?;
    validate_game_download_status(response.status().as_u16())?;
    // 异步验证支持取消，并与同步验证使用相同的正文大小上限。
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| GAME_DOWNLOAD_READ_ERROR.to_string())? {
        if chunk.len() > GAME_DOWNLOAD_MAX_PROFILE_SIZE - body.len() {
            return Err("正版账号验证结果异常，请稍后重试。".to_string());
        }
        body.extend_from_slice(&chunk);
    }
    validate_game_download_profile(&body, &expected_uuid)
}

fn verify_game_download_profile(
    client: &reqwest::blocking::Client,
    profile_url: &str,
    token: &str,
    expected_uuid: &str,
    request_timeout: Duration,
) -> Result<(), String> {
    use std::io::Read;

    let response = client
        .get(profile_url)
        // 请求级期限覆盖响应正文，不能靠每次读到少量内容把验证一直拖下去。
        .timeout(request_timeout)
        .bearer_auth(token)
        .send()
        .map_err(|_| GAME_DOWNLOAD_CONNECTION_ERROR.to_string())?;
    validate_game_download_status(response.status().as_u16())?;

    // 限制响应体积；错误信息不包含官方响应正文或账号凭据。
    let mut body = Vec::new();
    response
        .take(GAME_DOWNLOAD_MAX_PROFILE_SIZE as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| GAME_DOWNLOAD_READ_ERROR.to_string())?;
    validate_game_download_profile(&body, expected_uuid)
}

fn validate_game_download_status(status: u16) -> Result<(), String> {
    match status {
        200 => Ok(()),
        401 => Err(GAME_DOWNLOAD_ACCOUNT_EXPIRED_MESSAGE.to_string()),
        403 => Err("无法验证此账号的 Minecraft Java 权限，请重新登录正版账号。".to_string()),
        404 => Err(no_minecraft_profile_message()),
        429 => Err("正版账号验证过于频繁，请稍后再下载游戏。".to_string()),
        _ => Err("Minecraft 官方账号验证服务暂时不可用，请稍后重试。".to_string()),
    }
}

fn validate_game_download_profile(body: &[u8], expected_uuid: &str) -> Result<(), String> {
    if body.len() > GAME_DOWNLOAD_MAX_PROFILE_SIZE {
        return Err("正版账号验证结果异常，请稍后重试。".to_string());
    }
    let profile: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| "正版账号验证结果异常，请稍后重试。".to_string())?;
    let profile_uuid = profile["id"]
        .as_str()
        .and_then(game_download_uuid)
        .ok_or_else(|| "正版账号缺少有效的 Minecraft Java 档案，请重新登录。".to_string())?;
    let valid_name = profile["name"].as_str().is_some_and(|name| {
        !name.is_empty()
            && name.len() <= 16
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    });
    if !valid_name {
        return Err("正版账号缺少有效的 Minecraft Java 玩家名，请重新登录。".to_string());
    }
    if profile_uuid != expected_uuid {
        return Err("正版账号凭据与当前账号不匹配，请重新登录后再下载游戏。".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 登录请求仅接受原站点的加密跳转且响应有界() {
        let original = url::Url::parse("https://login.example.invalid/authorize").unwrap();
        let next = url::Url::parse("https://login.example.invalid/token").unwrap();
        assert!(signin_redirect_allowed(&original, &next));
        for next in [
            "https://other.example.invalid/token",
            "http://login.example.invalid/token",
        ] {
            let next = url::Url::parse(next).unwrap();
            assert!(!signin_redirect_allowed(&original, &next));
        }
        let too_large = vec![b' '; (AUTH_RESPONSE_MAX_BYTES + 1) as usize];
        assert!(read_auth_json(too_large.as_slice(), "测试")
            .unwrap_err()
            .contains("超过大小限制"));
        assert!(read_auth_json(b"{}".as_slice(), "测试")
            .unwrap()
            .is_object());
    }

    #[test]
    #[cfg(windows)]
    fn 默认浏览器拒绝时立即返回可见错误() {
        assert!(super::browser_open_result(31, "微软登录页面", "HTTPS").unwrap_err().contains("默认浏览器"));
        assert!(super::browser_open_result(5, "微软登录页面", "HTTPS").unwrap_err().contains('5'));
        assert!(super::browser_open_result(32, "外部链接", "HTTP").is_err());
        assert!(super::browser_open_result(33, "外部链接", "HTTP").is_ok());
    }

    #[test]
    fn 首次授权和换取令牌复用回调配置并绑定同一校验值() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = pkce_challenge(verifier);
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let redirect = "http://localhost:12345";
        let url = microsoft_authorize_url("test-client", redirect, "state", &challenge);
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        let form = authorization_code_form("test-client", "test-code", redirect, verifier);
        assert_eq!(query["redirect_uri"], redirect);
        assert_eq!(query["scope"], MS_LOGIN_SCOPE);
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["code_challenge"], challenge);
        assert!(!query.contains_key("code_verifier"));
        assert!(form.contains(&("redirect_uri", redirect)));
        assert!(form.contains(&("scope", MS_LOGIN_SCOPE)));
        assert!(form.contains(&("code_verifier", verifier)));
    }

    #[test]
    fn 回环登录只处理本次授权的根路径请求() {
        use tiny_http::Method;
        assert!(login_callback_result(&Method::Get, "/favicon.ico", "expected").is_none());
        assert!(login_callback_result(&Method::Get, "/?code=code&state=old", "expected").is_none());
        assert!(
            login_callback_result(&Method::Post, "/?code=code&state=expected", "expected")
                .is_none()
        );
        assert_eq!(
            login_callback_result(&Method::Get, "/?code=code&state=expected", "expected")
                .unwrap()
                .unwrap(),
            "code"
        );
        assert!(login_callback_result(
            &Method::Get,
            "/?error=access_denied&state=expected",
            "expected"
        )
        .unwrap()
        .is_err());
    }

    #[test]
    fn xbox_响应缺少字段时错误不含已返回凭据() {
        let mut body = serde_json::json!({"Token": "synthetic-token"});
        assert_eq!(xbox_credentials(&body).unwrap_err(), "Xbox 登录响应缺少用户标识");
        body["DisplayClaims"] = serde_json::json!({"xui":[{"uhs":"synthetic-hash"}]});
        assert_eq!(xbox_credentials(&body).unwrap(), ("synthetic-token", "synthetic-hash"));
    }

    #[test]
    fn xbox_临时故障不误报没有购买游戏() {
        let body = serde_json::json!({"XErr": 2148916233u64});
        assert!(friendly_xsts_error(503, &body).contains("暂时异常"));
        assert!(friendly_xsts_error(429, &body).contains("过于频繁"));
        assert!(friendly_xsts_error(401, &body).contains("Xbox 档案"));
    }

    #[tokio::test]
    async fn 登录服务先按状态判断限流和异常而非缺令牌() {
        for (status, response, expected, minecraft_profile) in [
            (429, "<html>rate limited</html>", "请求太频繁", None),
            (503, "upstream unavailable", "服务暂时异常", None),
            (
                400,
                r#"{"error":"invalid_grant","error_description":"内部详情"}"#,
                "重新登录",
                None,
            ),
            (429, "<html>rate limited</html>", "请求太频繁", Some(false)),
            (503, "upstream unavailable", "服务暂时异常", Some(true)),
            (404, "", "没有 Minecraft Java 版", Some(true)),
            (
                403,
                r#"{"errorMessage":"服务器明确拒绝"}"#,
                "服务器明确拒绝",
                Some(false),
            ),
            (200, "invalid JSON", "响应解析失败", Some(true)),
        ] {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let address = server.server_addr().to_ip().unwrap();
            let worker = std::thread::spawn(move || {
                let request = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                request
                    .respond(tiny_http::Response::from_string(response).with_status_code(status))
                    .unwrap();
            });
            let reply = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap()
                .get(format!("http://{address}/token"))
                .send()
                .await
                .unwrap();
            let error = match minecraft_profile {
                Some(profile) => parse_minecraft_response(reply, "Minecraft", profile).await,
                None => parse_signin_response(reply, "微软刷新令牌").await,
            }
            .unwrap_err();
            worker.join().unwrap();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("内部详情"));
        }
    }

    #[tokio::test]
    async fn 取消能结束已经开始但迟迟未返回的换票() {
        let attempt = LoginAttempt(Arc::new(CancellationToken::new()));
        let token = attempt.0.clone();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let cancel = tokio::spawn(async move {
            waiting.await.unwrap();
            token.cancel();
        });
        let result = tokio::time::timeout(Duration::from_secs(2), attempt.run_until_cancelled(async {
            started.send(()).unwrap();
            std::future::pending::<Result<(), String>>().await
        })).await.unwrap();
        cancel.await.unwrap();
        assert_eq!(result.unwrap_err(), "用户取消了登录");
    }

    #[test]
    fn 取消先到和迟到都只作用于对应登录会话() {
        let old_id = || Some("login-old".to_string());
        let next_id = || Some("login-next".to_string());
        let late_id = || Some("login-starts-late".to_string());
        let old = LoginAttempt::start(old_id()).unwrap();
        cancel_ms_login(old_id()).unwrap();
        cancel_ms_login(late_id()).unwrap();
        let next = LoginAttempt::start(next_id()).unwrap();
        assert!(old.ensure_active().is_err());
        assert!(LoginAttempt::start(late_id()).is_err());
        cancel_ms_login(old_id()).unwrap();
        drop(old);
        assert!(next.ensure_active().is_ok());
        cancel_ms_login(next_id()).unwrap();
        assert!(next.ensure_active().is_err());
    }

    const DOWNLOAD_TEST_UUID: &str = "1234567890abcdef1234567890abcdef";
    const DOWNLOAD_TEST_TOKEN: &str = "test-download-token";

    #[test]
    fn 整合包补下载与界面使用同一个账号开关() {
        let result = ensure_game_download_allowed(None, None);
        if game_download_requires_account() {
            assert_eq!(result.unwrap_err(), GAME_DOWNLOAD_LOGIN_REQUIRED_MESSAGE);
        } else {
            assert_eq!(result, Ok(()));
        }
    }

    fn download_profile_response(status: u16, body: &str) -> Result<(), String> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = tiny_http::Server::from_listener(listener, None).unwrap();
        let body = body.to_string();
        let worker = std::thread::spawn(move || {
            let request = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            assert_eq!(request.method().as_str(), "GET");
            assert_eq!(request.url(), "/minecraft/profile");
            assert!(request.headers().iter().any(|header| {
                header.field.equiv("Authorization")
                    && header.value.as_str() == format!("Bearer {DOWNLOAD_TEST_TOKEN}")
            }));
            request
                .respond(tiny_http::Response::from_string(body).with_status_code(status))
                .unwrap();
        });
        let result = verify_game_download_profile(
            &build_game_download_client().unwrap(),
            &format!("http://{address}/minecraft/profile"),
            DOWNLOAD_TEST_TOKEN,
            DOWNLOAD_TEST_UUID,
            Duration::from_millis(200),
        );
        worker.join().unwrap();
        result
    }

    #[test]
    fn 游戏下载接受官方有效档案并规范化_uuid() {
        let normalized = game_download_credentials(
            Some(DOWNLOAD_TEST_TOKEN),
            Some("12345678-90AB-CDEF-1234-567890ABCDEF"),
        )
        .unwrap();
        assert_eq!(normalized.1, DOWNLOAD_TEST_UUID);
        for uuid in [DOWNLOAD_TEST_UUID, "12345678-90AB-CDEF-1234-567890ABCDEF"] {
            download_profile_response(
                200,
                &serde_json::json!({"id": uuid, "name": "Player_123"}).to_string(),
            )
            .unwrap();
        }
    }

    #[test]
    fn 游戏下载启用验证时拒绝缺失或离线凭据() {
        for (token, uuid) in [
            (None, None),
            (None, Some(DOWNLOAD_TEST_UUID)),
            (Some(""), Some(DOWNLOAD_TEST_UUID)),
            (Some("0"), Some(DOWNLOAD_TEST_UUID)),
            (Some("token\r\nInjected: yes"), Some(DOWNLOAD_TEST_UUID)),
            (Some(DOWNLOAD_TEST_TOKEN), None),
            (Some(DOWNLOAD_TEST_TOKEN), Some("fake-uuid")),
            (
                Some(DOWNLOAD_TEST_TOKEN),
                Some("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"),
            ),
        ] {
            assert!(game_download_credentials(token, uuid).is_err());
        }
    }

    #[test]
    fn 游戏下载拒绝伪造失效和无正版权限凭据且不泄露响应() {
        crate::offline_policy::mark_online_account_verified(
            DOWNLOAD_TEST_UUID,
            DOWNLOAD_TEST_TOKEN,
            None,
        );
        for (status, message) in [
            (401, "登录状态已失效"),
            (403, "Java 权限"),
            (404, "没有 Minecraft Java 版"),
            (429, "过于频繁"),
            (503, "暂时不可用"),
        ] {
            let error = download_profile_response(
                status,
                &serde_json::json!({"errorMessage": DOWNLOAD_TEST_TOKEN}).to_string(),
            )
            .unwrap_err();
            assert!(error.contains(message), "{error}");
            assert!(!error.contains(DOWNLOAD_TEST_TOKEN));
            assert!(!error.contains("errorMessage"));
        }
    }

    #[test]
    fn 游戏下载拒绝账号不匹配与异常档案() {
        let mismatch = download_profile_response(
            200,
            r#"{"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","name":"Player"}"#,
        )
        .unwrap_err();
        assert!(mismatch.contains("不匹配"));
        for body in [
            "not-json",
            "[]",
            "null",
            r#"{"id":"fake","name":"Player"}"#,
            r#"{"id":"1234567890abcdef1234567890abcdef"}"#,
            r#"{"id":"1234567890abcdef1234567890abcdef","name":""}"#,
            r#"{"id":"1234567890abcdef1234567890abcdef","name":"invalid name"}"#,
        ] {
            assert!(download_profile_response(200, body).is_err());
        }
        assert!(download_profile_response(200, &" ".repeat(64 * 1024 + 1)).is_err());
    }

    #[test]
    fn 游戏下载验证不跟随重定向() {
        let source_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let source_address = source_listener.local_addr().unwrap();
        let source = tiny_http::Server::from_listener(source_listener, None).unwrap();
        let target_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target_address = target_listener.local_addr().unwrap();
        let target = tiny_http::Server::from_listener(target_listener, None).unwrap();
        let worker = std::thread::spawn(move || {
            let request = source
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            request
                .respond(
                    tiny_http::Response::empty(302).with_header(
                        format!("Location: http://{target_address}/minecraft/profile")
                            .parse::<tiny_http::Header>()
                            .unwrap(),
                    ),
                )
                .unwrap();
        });
        assert!(verify_game_download_profile(
            &build_game_download_client().unwrap(),
            &format!("http://{source_address}/minecraft/profile"),
            DOWNLOAD_TEST_TOKEN,
            DOWNLOAD_TEST_UUID,
            Duration::from_millis(200),
        )
        .is_err());
        worker.join().unwrap();
        assert!(target
            .recv_timeout(Duration::from_millis(100))
            .unwrap()
            .is_none());
    }

    #[test]
    fn 游戏下载验证网络失败和正文超时不放行() {
        use std::io::{Read, Write};
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_millis(100))
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        // 保持端口占用但不响应，稳定复现请求超时而不依赖外部网络。
        let error = verify_game_download_profile(
            &client,
            &format!("http://{address}/minecraft/profile"),
            DOWNLOAD_TEST_TOKEN,
            DOWNLOAD_TEST_UUID,
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(error.contains("无法连接"));
        assert!(!error.contains(DOWNLOAD_TEST_TOKEN));
        drop(listener);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let worker = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(std::time::Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("测试连接失败: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0u8];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
                assert!(request.len() <= 16 * 1024);
            }
            let body = serde_json::json!({"id": DOWNLOAD_TEST_UUID, "name": "Player"}).to_string();
            write!(
                stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            ).unwrap();
            stream.flush().unwrap();
            // 每块间隔小于单次读取超时，但完整正文超过请求期限。
            for chunk in body.as_bytes().chunks(9) {
                std::thread::sleep(Duration::from_millis(60));
                if stream.write_all(chunk).and_then(|()| stream.flush()).is_err() {
                    break;
                }
            }
        });
        let error = verify_game_download_profile(
            &client,
            &format!("http://{address}/minecraft/profile"),
            DOWNLOAD_TEST_TOKEN,
            DOWNLOAD_TEST_UUID,
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(error.contains("读取正版账号验证结果失败"));
        worker.join().unwrap();
    }
}
