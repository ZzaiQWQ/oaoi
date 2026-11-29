use crate::downloader::fs::ensure_managed_path_safe;
use crate::installer::{empty_loader_json, fabric, merge_loader_install_result};
use crate::instance::{
    detect_loader, load_merged_version_json, load_version_json_preserving_library_rules,
    resolve_game_dir, safe_path_name, scoped_task_key, strip_launcher_private_version_fields,
    try_register_cancel_for_progress, unregister_cancel, version_dir, version_json_path,
    VersionConfigSnapshot,
};
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use tauri::Emitter;

fn compare_fabric_loader_versions(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;
    fn parse(value: &str) -> Option<(Vec<&str>, Option<Vec<&str>>)> {
        let value = value.trim();
        let (version, build) = value
            .split_once('+')
            .map_or((value, None), |(a, b)| (a, Some(b)));
        if build.is_some_and(|value| {
            value.split('.').any(|part| {
                part.is_empty() || !part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
        }) {
            return None;
        }
        let (core, pre) = version
            .split_once('-')
            .map_or((version, None), |(a, b)| (a, Some(b)));
        let core: Vec<_> = core.split('.').collect();
        if core.len() != 3
            || core
                .iter()
                .any(|part| part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()))
        {
            return None;
        }
        let pre = pre.map(|value| value.split('.').collect::<Vec<_>>());
        if pre.as_ref().is_some_and(|parts| {
            parts.iter().any(|part| {
                part.is_empty() || !part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
        }) {
            return None;
        }
        Some((core, pre))
    }
    fn numeric(left: &str, right: &str) -> Ordering {
        // 按数字串比较，避免镜像返回异常大版本号时溢出。
        let left = left.trim_start_matches('0');
        let right = right.trim_start_matches('0');
        left.len().cmp(&right.len()).then_with(|| left.cmp(right))
    }
    let (left, left_pre) = parse(left)?;
    let (right, right_pre) = parse(right)?;
    for (left, right) in left.iter().zip(&right) {
        let order = numeric(left, right);
        if order != Ordering::Equal {
            return Some(order);
        }
    }
    match (left_pre, right_pre) {
        (None, None) => Some(Ordering::Equal),
        (None, Some(_)) => Some(Ordering::Greater),
        (Some(_), None) => Some(Ordering::Less),
        (Some(left), Some(right)) => {
            for (left, right) in left.iter().zip(&right) {
                let left_numeric = left.bytes().all(|c| c.is_ascii_digit());
                let right_numeric = right.bytes().all(|c| c.is_ascii_digit());
                let order = match (left_numeric, right_numeric) {
                    (true, true) => numeric(left, right),
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => left.cmp(right),
                };
                if order != Ordering::Equal {
                    return Some(order);
                }
            }
            Some(left.len().cmp(&right.len()))
        }
    }
}

fn fabric_upgrade_locks() -> &'static Mutex<HashSet<String>> {
    static LOCKS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashSet::new()))
}

struct FabricUpgradeGuard {
    key: String,
}

impl FabricUpgradeGuard {
    fn acquire(json_path: &Path) -> Result<Self, String> {
        let key = crate::instance::normalized_path_task_key(json_path);
        let mut active = fabric_upgrade_locks()
            .lock()
            .map_err(|_| "Fabric 更新锁已损坏".to_string())?;
        if !active.insert(key.clone()) {
            return Err("这个实例正在更新 Fabric Loader，请等待当前任务完成".to_string());
        }
        Ok(Self { key })
    }
}

impl Drop for FabricUpgradeGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = fabric_upgrade_locks().lock() {
            active.remove(&self.key);
        }
    }
}

struct FabricCancelRegistration {
    key: String,
}

impl FabricCancelRegistration {
    fn register(game_dir: &str, name: &str, progress_id: Option<&str>) -> Result<Self, String> {
        let key = scoped_task_key(game_dir, name);
        try_register_cancel_for_progress(&key, progress_id, Some(game_dir))?;
        Ok(Self { key })
    }
}

impl Drop for FabricCancelRegistration {
    fn drop(&mut self) {
        unregister_cancel(&self.key);
    }
}

#[derive(Serialize)]
pub struct FabricUpgradeResult {
    #[serde(rename = "mcVersion")]
    pub mc_version: String,
    #[serde(rename = "oldLoaderVersion")]
    pub old_loader_version: String,
    #[serde(rename = "newLoaderVersion")]
    pub new_loader_version: String,
}

#[tauri::command]
pub async fn upgrade_fabric_loader(
    app_handle: tauri::AppHandle,
    game_dir: String,
    name: String,
    mc_version: String,
    expected_instance_identity: String,
    current_loader_version: String,
    target_loader_version: String,
    use_mirror: bool,
    progress_id: Option<String>,
) -> Result<FabricUpgradeResult, String> {
    drop(current_loader_version);
    let safe_name = safe_path_name(&name, "版本名")?;
    let cancel_registration =
        FabricCancelRegistration::register(&game_dir, &safe_name, progress_id.as_deref())?;
    let cancel_name = cancel_registration.key.clone();
    let progress_registration =
        crate::installer::ProgressRegistration::new(&cancel_name, progress_id);
    tokio::task::spawn_blocking(move || {
        let _progress_registration = progress_registration;
        let _cancel_registration = cancel_registration;
        do_upgrade_fabric_loader(
            &app_handle,
            &game_dir,
            &name,
            &mc_version,
            &expected_instance_identity,
            &target_loader_version,
            use_mirror,
            &cancel_name,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

fn do_upgrade_fabric_loader(
    app_handle: &tauri::AppHandle,
    game_dir_input: &str,
    name: &str,
    mc_version_input: &str,
    expected_instance_identity: &str,
    target_loader_version: &str,
    use_mirror: bool,
    cancel_name: &str,
) -> Result<FabricUpgradeResult, String> {
    let safe_name = safe_path_name(name, "版本名")?;
    let target_loader_version = target_loader_version.trim();
    if target_loader_version.is_empty() {
        return Err("目标 Fabric Loader 版本不能为空".to_string());
    }
    ensure_upgrade_not_cancelled(cancel_name)?;

    emit_upgrade(
        app_handle,
        &safe_name,
        cancel_name,
        0,
        4,
        "准备更新 Fabric Loader...",
    );

    let game_dir = resolve_game_dir(game_dir_input);
    let inst_dir = version_dir(&game_dir, &safe_name);
    let json_path = version_json_path(&inst_dir, &safe_name);
    let mutation_lock = crate::mod_manager::mod_mutation_lock(game_dir_input, &safe_name)?;
    let _mutation_guard = match mutation_lock.try_lock() {
        Ok(guard) => guard,
        Err(crate::transaction_lock::LockError::Busy) => {
            return Err("当前实例正在启动或执行文件任务，请稍后再更新 Fabric Loader".to_string());
        }
        Err(crate::transaction_lock::LockError::Failed(message)) => return Err(message),
    };
    // 升级绑定用户打开的目录，排队前后同名重建的实例不能继承旧请求。
    let _directory = crate::mod_update::hold_instance_directory(&inst_dir, expected_instance_identity)?;
    // 与启动互斥的锁覆盖运行状态检查及配置的最终提交。
    crate::mod_manager::ensure_instance_not_running(game_dir_input, &safe_name)?;
    let _upgrade_guard = FabricUpgradeGuard::acquire(&json_path)?;
    let backup_dir = inst_dir.join(".oaoi_fabric_upgrade_backup");
    let backup_json = backup_dir.join(format!("{:032x}.json", rand::random::<u128>()));

    let (mut ver_json, sources) = prepare_upgrade_version_json(&game_dir, &safe_name)?;
    let (original, parents) = sources.split_first().ok_or("缺少 Fabric 版本配置快照")?;

    let effective_version = {
        let _sources = lock_current_version_sources(&sources)?;
        load_merged_version_json(&game_dir, &safe_name)?
    };
    let (loader_type, detected_loader_version) = detect_loader(&effective_version.json, &safe_name);
    if loader_type != "fabric" {
        return Err("当前版本不是 Fabric，不能执行 Fabric Loader 更新".to_string());
    }

    // 当前 Loader 版本从有效继承配置识别，前端缓存不能参与更新判断。
    let old_loader_version = detected_loader_version;
    let order = compare_fabric_loader_versions(target_loader_version, &old_loader_version)
        .ok_or("无法比较 Fabric Loader 版本，请检查当前版本与目标版本")?;
    if order == std::cmp::Ordering::Less {
        return Err(format!(
            "目标 Fabric Loader {} 低于当前版本 {}，更新操作不能降级",
            target_loader_version, old_loader_version
        ));
    }
    if order == std::cmp::Ordering::Equal {
        return Ok(FabricUpgradeResult {
            mc_version: resolve_mc_version(mc_version_input, &ver_json),
            new_loader_version: old_loader_version.clone(),
            old_loader_version,
        });
    }

    let result = (|| {
        ensure_upgrade_not_cancelled(cancel_name)?;
        let mc_version = resolve_mc_version(mc_version_input, &ver_json);
        if mc_version.is_empty() || mc_version == "unknown" {
            return Err("无法识别当前 Minecraft 版本".to_string());
        }

        emit_upgrade(
            app_handle,
            &safe_name,
            cancel_name,
            1,
            4,
            "下载新版 Fabric 配置...",
        );
        let http = reqwest::blocking::Client::builder()
            .pool_max_idle_per_host(32)
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(300))
            .user_agent("OAOI-Launcher/1.0")
            .build()
            .map_err(|e| format!("创建 Fabric 更新下载客户端失败: {}", e))?;

        let old_profile =
            fabric::fetch_fabric_profile(&mc_version, &old_loader_version, cancel_name)
                .map_err(|error| format!("获取当前 Fabric Loader 配置失败: {}", error))?;

        ensure_libraries_array(&mut ver_json);
        remove_old_fabric_libraries(&mut ver_json, &old_profile);
        remove_old_fabric_jvm_args(&mut ver_json);

        emit_upgrade(
            app_handle,
            &safe_name,
            cancel_name,
            2,
            4,
            "下载新版 Fabric 组件...",
        );
        let mut loader_json = empty_loader_json();
        fabric::install_fabric_with_cancel_name(
            app_handle,
            &safe_name,
            cancel_name,
            &mc_version,
            target_loader_version,
            &game_dir,
            &http,
            use_mirror,
            &mut loader_json,
        )?;
        append_fabric_profile(&mut ver_json, loader_json)?;

        ensure_upgrade_not_cancelled(cancel_name)?;
        emit_upgrade(
            app_handle,
            &safe_name,
            cancel_name,
            3,
            4,
            "写入新版 Fabric 配置...",
        );
        strip_launcher_private_version_fields(&mut ver_json);
        let _parents = lock_current_version_sources(parents)?;
        crate::mod_update::require_published_instance_token(&inst_dir, expected_instance_identity)?;
        crate::instance::begin_install_commit(cancel_name)?;
        write_version_json_if_current(&json_path, &backup_json, &original.contents, &ver_json)?;

        Ok(FabricUpgradeResult {
            mc_version,
            old_loader_version: old_loader_version.clone(),
            new_loader_version: target_loader_version.to_string(),
        })
    })();

    match result {
        Ok(result) => {
            emit_upgrade(
                app_handle,
                &safe_name,
                cancel_name,
                4,
                4,
                "Fabric Loader 更新完成",
            );
            Ok(result)
        }
        Err(error) => {
            emit_upgrade(
                app_handle,
                &safe_name,
                cancel_name,
                0,
                0,
                &format!("Fabric Loader 更新失败: {}", error),
            );
            Err(error)
        }
    }
}

fn prepare_upgrade_version_json(
    game_dir: &Path,
    safe_name: &str,
) -> Result<(serde_json::Value, Vec<VersionConfigSnapshot>), String> {
    let (merged, sources) = load_version_json_preserving_library_rules(game_dir, safe_name)?;
    let mut json = merged.json;
    // 固化继承后的配置并保留原客户端来源，避免旧 Loader 依赖从父版本重新进入。
    json["jar"] = serde_json::Value::String(merged.jar_version);
    if let Some(object) = json.as_object_mut() {
        object.remove("inheritsFrom");
    }
    Ok((json, sources))
}

pub(crate) fn lock_current_version_sources(
    sources: &[VersionConfigSnapshot],
) -> Result<Vec<fs::File>, String> {
    sources
        .iter()
        .map(|source| {
            ensure_managed_path_safe(&source.path)?;
            let mut options = fs::OpenOptions::new();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // 父配置验证后保留句柄，直到子配置提交结束才允许写入或替换父文件。
                const FILE_SHARE_READ: u32 = 1;
                options.share_mode(FILE_SHARE_READ);
            }
            let changed = || {
                format!(
                    "版本配置在读取期间已更改或无法读取，请刷新后重试: {}",
                    source.path.display()
                )
            };
            let mut file = options.open(&source.path).map_err(|_| changed())?;
            let mut current = Vec::new();
            (&mut file)
                .take(source.contents.len() as u64 + 1)
                .read_to_end(&mut current)
                .map_err(|_| changed())?;
            if current != source.contents {
                return Err(changed());
            }
            Ok(file)
        })
        .collect()
}

fn ensure_upgrade_not_cancelled(cancel_name: &str) -> Result<(), String> {
    if crate::instance::is_cancelled(cancel_name) {
        Err("用户取消 Fabric Loader 更新".to_string())
    } else {
        Ok(())
    }
}

fn emit_upgrade(
    app_handle: &tauri::AppHandle,
    name: &str,
    cancel_name: &str,
    current: u32,
    total: u32,
    detail: &str,
) {
    let _ = app_handle.emit(
        "install-progress",
        serde_json::json!({
            "name": name,
            "task_id": crate::installer::progress_task_id(cancel_name),
            "stage": "fabric-upgrade",
            "current": current,
            "total": total,
            "detail": detail
        }),
    );
}

fn resolve_mc_version(input: &str, json: &serde_json::Value) -> String {
    if let Some(version) = json.get("clientVersion").and_then(|v| v.as_str()) {
        return version.to_string();
    }
    if let Some(version) = json.get("mcVersion").and_then(|v| v.as_str()) {
        return version.to_string();
    }
    if let Some(version) = json
        .get("libraries")
        .and_then(|v| v.as_array())
        .and_then(|libs| {
            libs.iter().find_map(|lib| {
                lib.get("name")
                    .and_then(|v| v.as_str())
                    .and_then(|name| name.strip_prefix("net.fabricmc:intermediary:"))
                    .map(|version| version.to_string())
            })
        })
    {
        return version;
    }
    let input = input.trim();
    if !input.is_empty() {
        return input.to_string();
    }
    json.get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string()
}

fn ensure_libraries_array(json: &mut serde_json::Value) {
    if !json.get("libraries").is_some_and(|value| value.is_array()) {
        json["libraries"] = serde_json::json!([]);
    }
}

fn append_fabric_profile(
    json: &mut serde_json::Value,
    mut profile: serde_json::Value,
) -> Result<(), String> {
    let libraries = profile
        .as_object_mut()
        .and_then(|profile| profile.remove("libraries"));
    merge_loader_install_result(json, &profile)?;
    if let Some(libraries) = libraries.as_ref().and_then(|value| value.as_array()) {
        // 固化时只追加新版条目，启动时按 Java 架构过滤后再应用覆盖。
        ensure_libraries_array(json);
        json["libraries"]
            .as_array_mut()
            .unwrap()
            .extend(libraries.iter().cloned());
    }
    Ok(())
}

fn remove_old_fabric_libraries(json: &mut serde_json::Value, old_profile: &serde_json::Value) {
    let Some(libraries) = json
        .get_mut("libraries")
        .and_then(|value| value.as_array_mut())
    else {
        return;
    };
    let old_libraries = old_profile
        .get("libraries")
        .and_then(|value| value.as_array())
        .map_or(&[][..], Vec::as_slice);

    // 同坐标可能同时来自原版和 Loader，只删除来自旧 Fabric 清单的最后一项。
    for old in old_libraries {
        let Some(name) = old["name"].as_str() else {
            continue;
        };
        let matching = libraries.iter().rposition(|library| {
            if library["name"] != name || library["rules"] != old["rules"] {
                return false;
            }
            if library["downloads"]["artifact"].is_object()
                && !old["downloads"]["artifact"].is_object()
            {
                return false;
            }
            match (library["url"].as_str(), old["url"].as_str()) {
                (Some(url), Some(old_url)) => {
                    url.trim_end_matches('/') == old_url.trim_end_matches('/')
                }
                _ => true,
            }
        });
        if let Some(index) = matching {
            libraries.remove(index);
        }
    }
}

fn remove_old_fabric_jvm_args(json: &mut serde_json::Value) {
    let Some(args) = json
        .get_mut("arguments")
        .and_then(|value| value.get_mut("jvm"))
        .and_then(|value| value.as_array_mut())
    else {
        return;
    };

    // Fabric Loader 的 JVM 参数需要整组替换，否则多次更新会留下旧版本参数。
    args.retain(|arg| {
        !arg.as_str().is_some_and(|text| {
            matches!(text, "-Dfabric.side=client" | "-Dfabric.development=false")
                || text.starts_with("-Dfabric.gameVersion=")
                || text.starts_with("-Dfabric.loader.version=")
        })
    });
}

fn remove_safe_temp_file(path: &Path) {
    if ensure_managed_path_safe(path).is_ok() {
        let _ = fs::remove_file(path);
    }
}

fn write_version_json_if_current(
    json_path: &Path,
    backup_json: &Path,
    original: &[u8],
    json: &serde_json::Value,
) -> Result<(), String> {
    let tmp_path = backup_json.with_extension("oaoi_tmp");
    for path in [json_path, backup_json, &tmp_path] {
        ensure_managed_path_safe(path)?;
    }
    let backup_dir = backup_json
        .parent()
        .ok_or("Fabric 更新备份路径缺少父目录")?;
    fs::create_dir_all(backup_dir).map_err(|e| format!("创建 Fabric 更新备份目录失败: {e}"))?;
    ensure_managed_path_safe(&tmp_path)?;
    let data =
        serde_json::to_string_pretty(json).map_err(|e| format!("序列化版本配置失败: {}", e))?;
    let mut tmp = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| format!("写入临时版本配置失败: {}", e))?;
    let result = (|| {
        tmp.write_all(data.as_bytes())
            .and_then(|_| tmp.sync_all())
            .map_err(|e| format!("写入临时版本配置失败: {}", e))?;
        drop(tmp);
        ensure_managed_path_safe(backup_json)?;
        if backup_json
            .try_exists()
            .map_err(|e| format!("检查 Fabric 更新备份路径失败: {e}"))?
        {
            return Err("Fabric 更新备份路径已被占用".to_string());
        }
        ensure_managed_path_safe(json_path)?;
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // 比较期间禁止写入原文件，允许原生替换操作打开它。
            const FILE_SHARE_READ: u32 = 1;
            const FILE_SHARE_DELETE: u32 = 4;
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
        }
        let mut current = options
            .open(json_path)
            .map_err(|e| format!("重新读取版本配置失败: {e}"))?;
        let mut bytes = Vec::new();
        current
            .read_to_end(&mut bytes)
            .map_err(|e| format!("重新读取版本配置失败: {e}"))?;
        if bytes != original {
            return Err("版本配置在 Fabric 更新期间已更改，请刷新后重试".to_string());
        }
        #[cfg(windows)]
        let published = crate::mod_update::required_regular_file_identity(&tmp_path)?;
        let replaced = atomic_replace_file(json_path, &tmp_path, backup_json);
        drop(current);
        if let Err(error) = replaced {
            // 原生替换如果已移走旧文件，只能恢复到空路径，避免覆盖其他程序新写入的配置。
            if backup_json.exists() {
                restore_missing_upgrade_config(backup_json, json_path)
                    .map_err(|restore| format!("写入新版版本配置失败: {error}；{restore}"))?;
            }
            return Err(format!("写入新版版本配置失败: {error}"));
        }
        // 将替换时实际移出的文件核对后再清理，外部重命名产生的版本仍有可恢复的副本。
        ensure_managed_path_safe(backup_json)?;
        match fs::read(backup_json) {
            Ok(displaced) if displaced == original => {}
            Ok(displaced) => {
                let reason = "替换时移出的配置与更新开始时不同";
                #[cfg(windows)]
                return match restore_displaced_upgrade_config(
                    json_path, backup_json, &published, data.as_bytes(), &displaced,
                ) {
                    Ok(()) => Err(format!("{reason}，已恢复外部编辑的配置，请刷新后重试")),
                    Err(error) => Err(format!(
                        "{reason}，已保留在 {}：{error}", crate::instance::explorer_path(backup_json),
                    )),
                };
                #[cfg(not(windows))]
                return Err(format!("{reason}，已保留在 {}", crate::instance::explorer_path(backup_json)));
            }
            Err(error) => return Err(format!(
                "升级配置已写入，替换备份暂时无法核对，已保留在 {}: {error}",
                crate::instance::explorer_path(backup_json),
            )),
        }
        remove_safe_temp_file(backup_json);
        Ok(())
    })();
    remove_safe_temp_file(&tmp_path);
    if ensure_managed_path_safe(backup_dir).is_ok() {
        let _ = fs::remove_dir(backup_dir);
    }
    result
}

#[cfg(windows)]
fn restore_displaced_upgrade_config(
    active_path: &Path,
    backup_path: &Path,
    installed_id: &crate::mod_update::InstanceDirectoryIdentity,
    installed_bytes: &[u8],
    displaced_bytes: &[u8],
) -> Result<(), String> {
    use crate::mod_update::{
        mark_open_regular_file_for_deletion, move_opened_mod_to_vacant_path, open_mod_to_rename,
        opened_mod_file_identity,
    };

    let mut active = open_mod_to_rename(active_path)?;
    let mut bytes = Vec::new();
    (&mut active).take(installed_bytes.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("核对新版配置失败: {error}"))?;
    if !installed_id.same_file_id(&opened_mod_file_identity(active_path, &active)?)
        || bytes != installed_bytes
    {
        return Err("当前版本配置已被再次编辑，保留现有配置".into());
    }
    let mut backup = open_mod_to_rename(backup_path)?;
    bytes.clear();
    (&mut backup).take(displaced_bytes.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("核对移出的配置失败: {error}"))?;
    if bytes != displaced_bytes {
        return Err("移出的配置又被修改，请检查备份".into());
    }
    let rejected = backup_path.with_extension("oaoi_rejected");
    // 持有两个文件的句柄，外部新建的活动配置也不会被恢复操作覆盖。
    move_opened_mod_to_vacant_path(active_path, &active, &rejected)?;
    if let Err(error) = move_opened_mod_to_vacant_path(backup_path, &backup, active_path) {
        let retained = move_opened_mod_to_vacant_path(&rejected, &active, active_path);
        return Err(match retained {
            Ok(()) => format!("恢复外部编辑的配置失败: {error}"),
            Err(retain_error) => format!(
                "恢复外部编辑的配置失败: {error}，本次生成的配置仍在 {}: {retain_error}",
                crate::instance::explorer_path(&rejected),
            ),
        });
    }
    // 只清理已核验的这一份生成配置，释放句柄后临时路径可能再次被占用。
    if let Err(error) = mark_open_regular_file_for_deletion(&active) {
        eprintln!("Fabric 回滚后暂存配置仍在 {}: {error}", rejected.display());
    }
    Ok(())
}

fn restore_missing_upgrade_config(backup_json: &Path, json_path: &Path) -> Result<(), String> {
    ensure_managed_path_safe(backup_json)?;
    ensure_managed_path_safe(json_path)?;
    #[cfg(windows)]
    let restored = crate::windows_paths::move_path_to_vacant_name(backup_json, json_path);
    #[cfg(not(windows))]
    let restored =
        fs::hard_link(backup_json, json_path).and_then(|()| fs::remove_file(backup_json));
    restored.map_err(|e| {
        format!(
            "无法恢复旧配置，已保留在 {}: {e}",
            crate::instance::explorer_path(backup_json)
        )
    })
}

#[cfg(windows)]
fn atomic_replace_file(target: &Path, replacement: &Path, backup: &Path) -> Result<(), String> {
    for path in [target, replacement, backup] {
        ensure_managed_path_safe(path)?;
    }

    extern "system" {
        fn ReplaceFileW(
            replaced_file_name: *const u16,
            replacement_file_name: *const u16,
            backup_file_name: *const u16,
            replace_flags: u32,
            exclude: *mut std::ffi::c_void,
            reserved: *mut std::ffi::c_void,
        ) -> i32;
    }

    let target_wide = crate::windows_paths::extended_path_wide(target)
        .map_err(|e| format!("解析 Fabric 配置路径失败: {}", e))?;
    let replacement_wide = crate::windows_paths::extended_path_wide(replacement)
        .map_err(|e| format!("解析 Fabric 临时配置路径失败: {}", e))?;
    let backup_wide = crate::windows_paths::extended_path_wide(backup)
        .map_err(|e| format!("解析 Fabric 备份路径失败: {}", e))?;
    let result = unsafe {
        ReplaceFileW(
            target_wide.as_ptr(),
            replacement_wide.as_ptr(),
            backup_wide.as_ptr(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result == 0 {
        Err(std::io::Error::last_os_error().to_string())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn atomic_replace_file(target: &Path, replacement: &Path, backup: &Path) -> Result<(), String> {
    for path in [target, replacement, backup] {
        ensure_managed_path_safe(path)?;
    }
    fs::rename(target, backup).map_err(|e| e.to_string())?;
    if let Err(error) = fs::rename(replacement, target) {
        return Err(error.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn fabric升级比较拒绝旧镜像版本并正确处理预发布() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        for (target, current, expected) in [
            ("0.16.14", "0.17.2", Some(Less)),
            ("0.17.10", "0.17.9", Some(Greater)),
            ("0.17.0", "0.17.0-beta.2", Some(Greater)),
            ("0.17.0-beta.2", "0.17.0", Some(Less)),
            ("0.17.0-beta.10", "0.17.0-beta.2", Some(Greater)),
            ("0.17.0+build.1", "0.17.0+build.2", Some(Equal)),
            ("0.17.0-beta", "0.17.0-beta.1", Some(Less)),
            ("0.17.0-9", "0.17.0-beta", Some(Less)),
            ("unknown", "0.17.0", None),
            ("0.17.0", "custom", None),
            ("0.17.0+", "0.17.0", None),
        ] {
            assert_eq!(
                super::compare_fabric_loader_versions(target, current),
                expected,
                "{target} / {current}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn 中文长路径的_fabric_配置可以升级并从备份恢复() {
        let directory =
            crate::windows_paths::test_support::LongPathDirectory::new("fabric-upgrade");
        let target = directory.path.join("中文实例.json");
        let backup = directory.path.join("旧配置备份.json");
        let original = br#"{"id":"original"}"#;
        std::fs::write(&target, original).unwrap();
        let updated = serde_json::json!({"id": "updated"});

        super::write_version_json_if_current(&target, &backup, original, &updated).unwrap();
        let actual: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
        assert_eq!(actual, updated);
        assert_eq!(std::fs::read_dir(&directory.path).unwrap().count(), 1);

        std::fs::remove_file(&target).unwrap();
        std::fs::write(&backup, original).unwrap();
        super::restore_missing_upgrade_config(&backup, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), original);
        assert!(!backup.exists());
        assert_eq!(std::fs::read_dir(&directory.path).unwrap().count(), 1);
    }

    use super::remove_old_fabric_libraries;

    #[cfg(windows)]
    #[test]
    fn fabric恢复实际移出的配置时只移走本次发布的文件() {
        use crate::mod_update::required_regular_file_identity;

        let fixture = crate::windows_paths::test_support::LongPathDirectory::new("fabric-displaced");
        let target = fixture.path.join("版本.json");
        let backup = fixture.path.join("外部备份.json");
        let saved = br#"{"id":"external-edit"}"#;
        let installed = br#"{"id":"launcher-published"}"#;
        std::fs::write(&target, installed).unwrap();
        std::fs::write(&backup, saved).unwrap();
        let original_id = required_regular_file_identity(&target).unwrap();
        std::fs::rename(&target, fixture.path.join("已移走的发布.json")).unwrap();
        std::fs::write(&target, installed).unwrap();
        assert!(super::restore_displaced_upgrade_config(&target, &backup, &original_id, installed, saved).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), installed);
        assert_eq!(std::fs::read(&backup).unwrap(), saved);

        let active_id = required_regular_file_identity(&target).unwrap();
        super::restore_displaced_upgrade_config(&target, &backup, &active_id, installed, saved).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), saved);
        assert!(!backup.exists());
        assert!(!backup.with_extension("oaoi_rejected").exists());
    }

    struct InheritedFixture {
        root: std::path::PathBuf,
    }

    impl InheritedFixture {
        fn new() -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "oaoi-fabric-inherited-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn write(&self, name: &str, json: &serde_json::Value) -> std::path::PathBuf {
            let dir = super::version_dir(&self.root, name);
            std::fs::create_dir_all(&dir).unwrap();
            let path = super::version_json_path(&dir, name);
            std::fs::write(&path, serde_json::to_vec_pretty(json).unwrap()).unwrap();
            path
        }
    }

    impl Drop for InheritedFixture {
        fn drop(&mut self) {
            let root = self.root.canonicalize().unwrap();
            assert_eq!(
                root.parent(),
                Some(std::env::temp_dir().canonicalize().unwrap().as_path())
            );
            assert!(root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi-fabric-inherited-"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(windows)]
    struct TestJunction(std::path::PathBuf);

    #[cfg(windows)]
    impl TestJunction {
        fn new(link: &std::path::Path, target: &std::path::Path) -> Self {
            use std::os::windows::process::CommandExt;

            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            let output = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .creation_flags(0x08000000)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "创建测试目录联接失败: {:?}",
                output
            );
            Self(link.to_path_buf())
        }
    }

    #[cfg(windows)]
    impl Drop for TestJunction {
        fn drop(&mut self) {
            std::fs::remove_dir(&self.0).unwrap();
        }
    }

    #[test]
    fn fabric更新拒绝覆盖下载期间修改的配置() {
        let fixture = InheritedFixture::new();
        let original = serde_json::json!({"id": "child", "自定义": "保留"});
        let json_path = fixture.write("child", &original);
        let backup_json = json_path
            .parent()
            .unwrap()
            .join(".oaoi_fabric_upgrade_backup/child.json");
        let original_bytes = std::fs::read(&json_path).unwrap();

        let external = br#"{"id":"editor","setting":true}"#;
        std::fs::write(&json_path, external).unwrap();
        let updated = serde_json::json!({"id": "child", "新配置": true});
        let error = super::write_version_json_if_current(
            &json_path,
            &backup_json,
            &original_bytes,
            &updated,
        )
        .unwrap_err();
        assert!(error.contains("期间已更改"));
        assert_eq!(std::fs::read(&json_path).unwrap(), external);
        assert!(!backup_json.parent().unwrap().exists());

        std::fs::create_dir_all(backup_json.parent().unwrap()).unwrap();
        std::fs::write(&backup_json, &original_bytes).unwrap();
        assert!(super::restore_missing_upgrade_config(&backup_json, &json_path).is_err());
        assert_eq!(std::fs::read(&json_path).unwrap(), external);
        assert_eq!(std::fs::read(&backup_json).unwrap(), original_bytes);
    }

    #[test]
    fn fabric更新提交前重新核对完整继承链() {
        let fixture = InheritedFixture::new();
        let base = fixture.write("base", &serde_json::json!({"id":"base", "libraries":[]}));
        let parent = fixture.write("parent", &serde_json::json!({"inheritsFrom":"base"}));
        let child = fixture.write("child", &serde_json::json!({"inheritsFrom":"parent"}));
        let (_, sources) = super::prepare_upgrade_version_json(&fixture.root, "child").unwrap();
        assert_eq!(
            sources
                .iter()
                .map(|source| source.path.as_path())
                .collect::<Vec<_>>(),
            [child.as_path(), parent.as_path(), base.as_path()]
        );
        assert_eq!(
            super::lock_current_version_sources(&sources).unwrap().len(),
            3
        );

        let change = serde_json::json!({"id":"base", "libraries":[{"name":"example:new:1"}]});
        fixture.write("base", &change);
        assert!(super::lock_current_version_sources(&sources[1..])
            .unwrap_err()
            .contains("base.json"));
        assert_eq!(std::fs::read(child).unwrap(), sources[0].contents);
    }

    #[cfg(windows)]
    #[test]
    fn windows备份联接不能写入恢复或清理实例外文件() {
        for redirected in ["backup_dir", "backup_json"] {
            let fixture = InheritedFixture::new();
            let json_path = fixture.write("child", &serde_json::json!({"id": "child"}));
            let original_bytes = std::fs::read(&json_path).unwrap();
            let backup_dir = json_path
                .parent()
                .unwrap()
                .join(".oaoi_fabric_upgrade_backup");
            let backup_json = backup_dir.join("child.json");
            let outside = fixture.root.join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            let external_file = outside.join("child.json");
            std::fs::write(&external_file, b"outside original").unwrap();
            let link = if redirected == "backup_dir" {
                &backup_dir
            } else {
                &backup_json
            };
            let _junction = TestJunction::new(link, &outside);

            assert!(super::restore_missing_upgrade_config(&backup_json, &json_path).is_err());
            assert!(super::write_version_json_if_current(
                &json_path,
                &backup_json,
                &original_bytes,
                &serde_json::json!({"id": "changed"})
            )
            .is_err());
            assert_eq!(std::fs::read(&json_path).unwrap(), original_bytes);
            assert_eq!(std::fs::read(&external_file).unwrap(), b"outside original");
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
            assert!(!backup_json.with_extension("oaoi_tmp").exists());
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows实例目录联接不能创建外部备份目录() {
        let fixture = InheritedFixture::new();
        let outside = fixture.root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let external_file = outside.join("child.json");
        std::fs::write(&external_file, b"outside original").unwrap();
        let instance_dir = super::version_dir(&fixture.root, "child");
        let _junction = TestJunction::new(&instance_dir, &outside);
        let json_path = instance_dir.join("child.json");
        let backup_json = instance_dir.join(".oaoi_fabric_upgrade_backup/child.json");

        assert!(super::write_version_json_if_current(
            &json_path,
            &backup_json,
            b"outside original",
            &serde_json::json!({"id": "changed"}),
        )
        .is_err());
        assert_eq!(std::fs::read(&external_file).unwrap(), b"outside original");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows配置暂存联接不能影响外部文件() {
        let fixture = InheritedFixture::new();
        let json_path = fixture.write("child", &serde_json::json!({"id": "child"}));
        let original_bytes = std::fs::read(&json_path).unwrap();
        let backup_json = json_path
            .parent()
            .unwrap()
            .join(".oaoi_fabric_upgrade_backup")
            .join("child.json");
        let outside = fixture.root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let external_file = outside.join("protected.json");
        std::fs::write(&external_file, b"outside original").unwrap();
        let _junction = TestJunction::new(&backup_json.with_extension("oaoi_tmp"), &outside);
        let result = super::write_version_json_if_current(
            &json_path,
            &backup_json,
            &original_bytes,
            &serde_json::json!({"id": "changed"}),
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(&json_path).unwrap(), original_bytes);
        assert!(!backup_json.exists());
        assert_eq!(std::fs::read(&external_file).unwrap(), b"outside original");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[test]
    fn 继承实例升级固化有效配置且保留客户端来源和父实例() {
        let fixture = InheritedFixture::new();
        let base = fixture.write(
            "base",
            &serde_json::json!({
                "id": "base", "clientVersion": "1.20.1",
                "downloads": {"client": {"url": "https://example.test/client.jar"}},
                "libraries": [{"name": "example:vanilla:1"}],
                "arguments": {"game": ["--username", "${auth_player_name}"], "jvm": ["-Xss1M"]}
            }),
        );
        let parent = fixture.write("fabric-parent", &serde_json::json!({
            "id": "fabric-parent", "inheritsFrom": "base",
            "libraries": [{"name": "net.fabricmc:fabric-loader:0.15.0"}, {"name": "net.fabricmc:removed:1"}],
            "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
            "arguments": {"jvm": ["-Dfabric.loader.version=0.15.0", "-Dfabric.side=client"]}
        }));
        let original = serde_json::json!({
            "id": "child", "inheritsFrom": "fabric-parent", "customSetting": "保留",
            "libraries": [{"name": "example:custom:1"}],
            "arguments": {"jvm": ["-Dcustom=true"]}
        });
        let child = fixture.write("child", &original);
        let base_bytes = std::fs::read(&base).unwrap();
        let parent_bytes = std::fs::read(&parent).unwrap();
        let original_bytes = std::fs::read(&child).unwrap();
        let (mut json, _) = super::prepare_upgrade_version_json(&fixture.root, "child").unwrap();
        assert_eq!(
            super::detect_loader(&json, "child"),
            ("fabric".to_string(), "0.15.0".to_string())
        );
        assert_eq!(super::resolve_mc_version("wrong-cache", &json), "1.20.1");
        assert_eq!(json["jar"], "base");
        assert!(json.get("inheritsFrom").is_none());
        remove_old_fabric_libraries(
            &mut json,
            &serde_json::json!({"libraries": [
                {"name": "net.fabricmc:fabric-loader:0.15.0"}, {"name": "net.fabricmc:removed:1"}
            ]}),
        );
        super::remove_old_fabric_jvm_args(&mut json);
        crate::installer::merge_libraries(
            json["libraries"].as_array_mut().unwrap(),
            &[serde_json::json!({"name": "net.fabricmc:fabric-loader:0.16.0"})],
        );
        json["arguments"]["jvm"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!("-Dfabric.loader.version=0.16.0"));
        let backup = fixture.root.join("child-backup.json");
        super::write_version_json_if_current(&child, &backup, &original_bytes, &json).unwrap();
        let reloaded = super::load_merged_version_json(&fixture.root, "child").unwrap();
        assert_eq!(reloaded.jar_version, "base");
        assert_eq!(super::detect_loader(&reloaded.json, "child").1, "0.16.0");
        assert_eq!(reloaded.json["customSetting"], "保留");
        let names = reloaded.json["libraries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "example:vanilla:1",
                "example:custom:1",
                "net.fabricmc:fabric-loader:0.16.0"
            ]
        );
        assert_eq!(
            reloaded.json["arguments"]["jvm"],
            serde_json::json!(["-Xss1M", "-Dcustom=true", "-Dfabric.loader.version=0.16.0"])
        );
        assert_eq!(std::fs::read(&base).unwrap(), base_bytes);
        assert_eq!(std::fs::read(&parent).unwrap(), parent_bytes);
        assert!(!backup.exists());
    }

    #[test]
    fn 升级固化不会覆盖子实例明确指定的客户端jar() {
        let fixture = InheritedFixture::new();
        fixture.write("parent", &serde_json::json!({"id": "parent"}));
        fixture.write(
            "child",
            &serde_json::json!({"id": "child", "inheritsFrom": "parent", "jar": "explicit-client"}),
        );
        assert_eq!(
            super::prepare_upgrade_version_json(&fixture.root, "child")
                .unwrap()
                .0["jar"],
            "explicit-client"
        );
        fixture.write("owned", &serde_json::json!({"id": "owned", "inheritsFrom": "parent", "downloads": {"client": {}}}));
        assert_eq!(
            super::prepare_upgrade_version_json(&fixture.root, "owned")
                .unwrap()
                .0["jar"],
            "owned"
        );
    }

    #[test]
    fn 升级落盘后依各自架构选择父库和子库() {
        let fixture = InheritedFixture::new();
        fixture.write(
            "base",
            &serde_json::json!({
                "libraries": [{"name": "example:bridge:1"}]
            }),
        );
        fixture.write("child", &serde_json::json!({
            "inheritsFrom": "base",
            "libraries": [
                {"name": "net.fabricmc:fabric-loader:0.15.0"},
                {"name": "example:bridge:2", "rules": [{"action": "allow", "os": {"arch": "arm64"}}]}
            ]
        }));
        let (mut json, _) = super::prepare_upgrade_version_json(&fixture.root, "child").unwrap();
        remove_old_fabric_libraries(
            &mut json,
            &serde_json::json!({
                "libraries": [{"name": "net.fabricmc:fabric-loader:0.15.0"}]
            }),
        );
        super::append_fabric_profile(
            &mut json,
            serde_json::json!({
                "libraries": [{"name": "net.fabricmc:fabric-loader:0.16.0"}]
            }),
        )
        .unwrap();
        fixture.write("child", &json);
        for (arch, expected) in [
            ("x86_64", "example:bridge:1"),
            ("arm64", "example:bridge:2"),
        ] {
            let merged =
                crate::instance::load_merged_version_json_for_launch(&fixture.root, "child", arch)
                    .unwrap();
            let entries = merged.json["libraries"].as_array().unwrap();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0]["name"], expected);
            assert_eq!(entries[1]["name"], "net.fabricmc:fabric-loader:0.16.0");
            if arch == "x86_64" {
                assert_eq!(entries[0]["url"], "https://libraries.minecraft.net");
            }
        }
    }

    #[test]
    fn fabric更新按旧_profile清理并保留第三方库() {
        let mut json = serde_json::json!({
            "libraries": [
                {"name": "com.mojang:logging:1.2.7", "url": "https://libraries.minecraft.net/"},
                {"name": "net.fabricmc:fabric-loader:0.15.0", "url": "https://maven.fabricmc.net/"},
                {"name": "net.fabricmc:intermediary:1.21.1", "url": "https://maven.fabricmc.net/"},
                {"name": "org.ow2.asm:asm:9.5", "url": "https://maven.fabricmc.net/"},
                {"name": "net.fabricmc:removed-loader-component:1.0", "url": "https://maven.fabricmc.net/"},
                {"name": "net.fabricmc:third-party:1.0", "url": "https://maven.fabricmc.net/"},
                {"name": "example:custom:1.0", "url": "https://maven.fabricmc.net/"}
            ]
        });
        let old_profile = serde_json::json!({
            "libraries": [
                {"name": "net.fabricmc:fabric-loader:0.15.0"},
                {"name": "net.fabricmc:intermediary:1.21.1"},
                {"name": "org.ow2.asm:asm:9.5"},
                {"name": "net.fabricmc:removed-loader-component:1.0"}
            ]
        });

        remove_old_fabric_libraries(&mut json, &old_profile);

        let names = json["libraries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|library| library["name"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "com.mojang:logging:1.2.7",
                "net.fabricmc:third-party:1.0",
                "example:custom:1.0"
            ]
        );
    }

    #[test]
    fn fabric更新保留与旧_loader_完整坐标相同的原版库() {
        let old = serde_json::json!({
            "name": "example:bridge:1",
            "url": "https://maven.fabricmc.net/",
        });
        let vanilla = serde_json::json!({
            "name": "example:bridge:1",
            "downloads": {"artifact": {"url":"https://libraries.minecraft.net/example/bridge.jar"}},
        });
        for libraries in [vec![vanilla.clone()], vec![vanilla.clone(), old.clone()]] {
            let mut config = serde_json::json!({"libraries": libraries});
            remove_old_fabric_libraries(&mut config, &serde_json::json!({"libraries":[&old]}));
            assert_eq!(config["libraries"], serde_json::json!([&vanilla]));
        }
    }
}
