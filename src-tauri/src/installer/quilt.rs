use super::{
    library_maven_base_for_loader, make_emitter, maven_name_to_path, merge_libraries,
    parallel_install_libraries, safe_maven_path, LoaderDownloadTask,
};
use crate::instance::libraries_dir;
use tauri::Emitter;

pub(crate) const QUILT_META_API: &str = "https://meta.quiltmc.org/v3";
const MAX_QUILT_PROFILE_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn fetch_quilt_profile(
    mc_version: &str,
    loader_version: &str,
    cancel_name: Option<&str>,
    timeout: std::time::Duration,
) -> Result<serde_json::Value, String> {
    let profile_url = format!(
        "{QUILT_META_API}/versions/loader/{}/{}/profile/json",
        urlencoding::encode(mc_version),
        urlencoding::encode(loader_version)
    );
    let bytes = super::fetch_install_bytes_with_redirect(
        &profile_url,
        cancel_name,
        timeout,
        MAX_QUILT_PROFILE_BYTES,
        true,
    )
    .map_err(|error| format!("获取 Quilt 官方配置失败: {error}"))?;
    let profile = serde_json::from_slice(&bytes)
        .map_err(|error| format!("解析 Quilt 官方配置失败: {error}"))?;
    validate_loader_profile(&profile, mc_version, loader_version)?;
    Ok(profile)
}

pub fn install_quilt_with_cancel_name(
    app_handle: &tauri::AppHandle,
    name: &str,
    cancel_name: &str,
    mc_version: &str,
    loader_version: &str,
    game_dir: &std::path::Path,
    _inst_dir: &std::path::Path,
    _http: &reqwest::blocking::Client,
    use_mirror: bool,
    ver_json: &mut serde_json::Value,
) -> Result<(), String> {
    let emit = make_emitter(app_handle, name, cancel_name);

    emit(
        "quilt",
        0,
        1,
        &format!("处理 Quilt Loader {}...", loader_version),
    );

    let quilt_profile = fetch_quilt_profile(
        mc_version,
        loader_version,
        Some(cancel_name),
        std::time::Duration::from_secs(30),
    )?;

    if let Some(quilt_libs) = quilt_profile["libraries"].as_array() {
        let mut quilt_tasks: Vec<LoaderDownloadTask> = Vec::new();

        for lib in quilt_libs {
            let name_str = lib["name"].as_str().ok_or("Quilt 依赖库缺少 name")?;
            let maven_url = lib["url"]
                .as_str()
                .unwrap_or_else(|| library_maven_base_for_loader(name_str, "quilt", false));
            let sha1 = lib["sha1"].as_str();
            let size = lib["size"].as_u64();
            let relative_path = maven_name_to_path(name_str);
            let url = format!("{}/{}", maven_url.trim_end_matches('/'), relative_path);
            let relative_path = safe_maven_path(&relative_path)
                .map_err(|e| format!("Quilt 依赖库路径无效 {}: {}", name_str, e))?;
            let dest = libraries_dir(game_dir).join(relative_path);
            quilt_tasks.push((url, dest, sha1.map(|s| s.to_string()), size));
        }
        let total = quilt_tasks.len();
        emit("quilt", 0, total, &format!("下载 Quilt 库 0/{}", total));

        let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app_clone = app_handle.clone();
        let done_reporter = done.clone();
        let inst_name_copy = name.to_string();
        let task_id = super::progress_task_id(cancel_name);
        let reporter = std::thread::Builder::new()
            .spawn(move || loop {
                let finished = done_reporter.load(std::sync::atomic::Ordering::Relaxed);
                let _ = app_clone.emit(
                    "install-progress",
                    serde_json::json!({
                        "name": inst_name_copy,
                        "task_id": task_id,
                        "stage": "quilt",
                        "current": finished,
                        "total": total,
                        "detail": format!("Quilt 库 {}/{}", finished, total)
                    }),
                );
                if finished >= total {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            })
            .map_err(|error| format!("创建 Quilt 安装进度线程失败: {error}"))?;
        let download_result =
            parallel_install_libraries(app_handle, quilt_tasks, &done, 32, use_mirror, cancel_name);
        let _ = reporter.join();
        download_result.map_err(|e| format!("Quilt libraries failed: {}", e))?;
        emit("quilt", total, total, "Quilt 库下载完成");
    }

    if let Some(main_class) = quilt_profile["mainClass"].as_str() {
        ver_json["mainClass"] = serde_json::Value::String(main_class.to_string());
    }
    if let Some(quilt_libs) = quilt_profile["libraries"].as_array() {
        if let Some(existing_libs) = ver_json["libraries"].as_array_mut() {
            merge_libraries(existing_libs, quilt_libs);
        }
    }
    let quilt_arguments = &quilt_profile["arguments"];
    if !quilt_arguments.is_null() {
        if let Some(jvm_args) = quilt_arguments["jvm"].as_array() {
            if !jvm_args.is_empty() {
                if ver_json["arguments"].is_null() {
                    ver_json["arguments"] = serde_json::json!({"jvm": jvm_args, "game": []});
                } else if let Some(existing_jvm) = ver_json["arguments"]["jvm"].as_array_mut() {
                    for arg in jvm_args {
                        existing_jvm.push(arg.clone());
                    }
                }
            }
        }
        if let Some(game_args) = quilt_arguments["game"].as_array() {
            if !game_args.is_empty() {
                if ver_json["arguments"].is_null() {
                    ver_json["arguments"] = serde_json::json!({"jvm": [], "game": game_args});
                } else if let Some(existing_game) = ver_json["arguments"]["game"].as_array_mut() {
                    for arg in game_args {
                        existing_game.push(arg.clone());
                    }
                }
            }
        }
    }

    ver_json["loader"] = serde_json::json!({
        "type": "quilt",
        "version": loader_version
    });
    emit("quilt", 1, 1, "Quilt 配置完成");
    Ok(())
}

pub(crate) fn validate_loader_profile(
    profile: &serde_json::Value,
    mc_version: &str,
    loader_version: &str,
) -> Result<(), String> {
    if profile["inheritsFrom"].as_str() != Some(mc_version) {
        return Err(format!("Quilt 配置与 Minecraft {mc_version} 不匹配"));
    }
    if profile["mainClass"]
        .as_str()
        .map_or(true, |value| value.trim().is_empty())
    {
        return Err("Quilt 配置缺少 mainClass".to_string());
    }
    let libraries = profile["libraries"]
        .as_array()
        .ok_or("Quilt 配置缺少 libraries")?;
    let mut found_loader = false;
    for library in libraries {
        let name = library["name"].as_str().ok_or("Quilt 依赖库缺少 name")?;
        let parts: Vec<_> = name.split(':').collect();
        if !matches!(parts.len(), 3 | 4)
            || parts
                .iter()
                .any(|part| part.trim().is_empty() || part.contains(['/', '\\']))
        {
            return Err(format!("Quilt 依赖库坐标无效: {name}"));
        }
        safe_maven_path(&maven_name_to_path(name))
            .map_err(|error| format!("Quilt 依赖库路径无效 {name}: {error}"))?;
        if let Some(url) = library.get("url") {
            let valid = url
                .as_str()
                .and_then(|url| reqwest::Url::parse(url).ok())
                .is_some_and(|url| {
                    url.scheme() == "https"
                        && url.host_str().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none()
                });
            if !valid {
                return Err(format!("Quilt 依赖库要求有效的 HTTPS Maven 地址: {name}"));
            }
        }
        match (parts[0], parts[1]) {
            ("org.quiltmc", "quilt-loader") => {
                if parts[2] != loader_version || parts.len() != 3 {
                    return Err(format!("Quilt 配置与 Loader {loader_version} 不匹配"));
                }
                found_loader = true;
            }
            ("org.quiltmc", "hashed") | ("net.fabricmc", "intermediary")
                if parts[2] != mc_version || parts.len() != 3 =>
            {
                return Err(format!("Quilt 映射库与 Minecraft {mc_version} 不匹配"));
            }
            _ => {}
        }
    }
    if !found_loader {
        return Err(format!("Quilt 配置缺少 Loader {loader_version} 依赖库"));
    }
    Ok(())
}
