use super::{
    library_maven_base_for_loader, make_emitter, maven_name_to_path, merge_libraries,
    parallel_download_libraries, safe_maven_path, LoaderDownloadTask,
};
use crate::downloader::fs::{ensure_managed_path_safe, prepare_parent};
use crate::downloader::{DownloadCandidate, DownloadRequest};
use crate::instance::{libraries_dir, safe_path_name};
use crate::mod_update::{
    hold_directory_with_token, instance_directory_token, remove_owned_regular_file,
    required_regular_file_identity,
};
use tauri::Emitter;

const FABRIC_META_OFFICIAL_API: &str = "https://meta.fabricmc.net/v2";
const MODRINTH_OFFICIAL_API: &str = "https://api.modrinth.com/v2";
const FABRIC_API_PROJECT_ID: &str = "P7dR8mSH";

pub fn install_fabric_with_cancel_name(
    app_handle: &tauri::AppHandle,
    name: &str,
    cancel_name: &str,
    mc_version: &str,
    loader_version: &str,
    game_dir: &std::path::Path,
    _http: &reqwest::blocking::Client,
    use_mirror: bool,
    ver_json: &mut serde_json::Value,
) -> Result<(), String> {
    let emit = make_emitter(app_handle, name, cancel_name);

    emit(
        "fabric",
        0,
        1,
        &format!("处理 Fabric Loader {}...", loader_version),
    );

    let fabric_profile = fetch_fabric_profile(mc_version, loader_version, cancel_name)
        .map_err(|e| format!("获取 Fabric 配置失败: {}", e))?;

    if let Some(fabric_libs) = fabric_profile["libraries"].as_array() {
        let mut fabric_tasks: Vec<LoaderDownloadTask> = Vec::new();

        for lib in fabric_libs {
            let coordinate = lib["name"].as_str().ok_or("Fabric 依赖库缺少 name")?;
            let maven_url = lib["url"]
                .as_str()
                .unwrap_or_else(|| library_maven_base_for_loader(coordinate, "fabric", false));
            let sha1 = lib["sha1"].as_str();
            let size = lib["size"].as_u64();
            let relative_path = maven_name_to_path(coordinate);
            let url = format!("{}/{}", maven_url.trim_end_matches('/'), relative_path);
            let dest = libraries_dir(game_dir).join(relative_path);

            fabric_tasks.push((url, dest, sha1.map(|s| s.to_string()), size));
        }

        let total = fabric_tasks.len();
        emit(
            "fabric-libs",
            0,
            total,
            &format!("下载 {} 个 Fabric 组件...", total),
        );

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
                        "stage": "fabric-libs",
                        "current": finished,
                        "total": total,
                        "detail": format!("Fabric 组件 {}/{}", finished, total)
                    }),
                );
                if finished >= total {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            })
            .map_err(|error| format!("创建 Fabric 安装进度线程失败: {error}"))?;
        let download_result = parallel_download_libraries(
            fabric_tasks,
            &done,
            32,
            use_mirror,
            Some(cancel_name),
            Some(app_handle),
        );
        let _ = reporter.join();
        download_result.map_err(|e| format!("Fabric libraries failed: {}", e))?;
        emit("fabric-libs", total, total, "Fabric 组件下载完成");
    }

    if let Some(main_class) = fabric_profile["mainClass"].as_str() {
        ver_json["mainClass"] = serde_json::Value::String(main_class.to_string());
    }
    if let Some(fabric_libs) = fabric_profile["libraries"].as_array() {
        if let Some(existing_libs) = ver_json["libraries"].as_array_mut() {
            merge_libraries(existing_libs, fabric_libs);
        }
    }
    let fabric_arguments = &fabric_profile["arguments"];
    if let Some(jvm_args) = fabric_arguments["jvm"].as_array() {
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

    ver_json["loader"] = serde_json::json!({
        "type": "fabric",
        "version": loader_version
    });

    Ok(())
}

pub(super) fn install_fabric_api(
    app_handle: &tauri::AppHandle,
    name: &str,
    cancel_name: &str,
    mc_version: &str,
    loader_version: &str,
    inst_dir: &std::path::Path,
    use_mirror: bool,
) -> Result<(), String> {
    let emit = make_emitter(app_handle, name, cancel_name);
    emit("fabric-api", 0, 0, "下载并检查 Fabric API...");
    let game_versions_filter = serde_json::json!([mc_version]).to_string();
    let loader_filter = urlencoding::encode("[\"fabric\"]");
    let game_version_filter = urlencoding::encode(&game_versions_filter);
    let metadata_url = format!(
        "{MODRINTH_OFFICIAL_API}/project/{FABRIC_API_PROJECT_ID}/version?loaders={loader_filter}&game_versions={game_version_filter}"
    );
    let minecraft_jar = crate::instance::version_jar_path(inst_dir, name);
    // 版本、兼容性及文件摘要均来自 Modrinth，镜像只提供按该摘要校验的文件。
    let result = super::fetch_install_bytes_with_redirect(
        &metadata_url,
        Some(cancel_name),
        std::time::Duration::from_secs(30),
        8 * 1024 * 1024,
        true,
    )
    .and_then(|bytes| {
        serde_json::from_slice(&bytes)
            .map_err(|error| format!("解析 Modrinth 官方 Fabric API 配置失败: {error}"))
    })
    .and_then(|versions| {
        try_fabric_api_files(&versions, mc_version, cancel_name, |file| {
            let url = super::install_artifact_url(
                file["url"].as_str().ok_or("Fabric API 下载地址为空")?,
            )?;
            install_fabric_api_file(
                &url,
                file,
                inst_dir,
                mc_version,
                loader_version,
                use_mirror,
                cancel_name,
                Some(&minecraft_jar),
            )
        })
    });
    match result {
        Ok(filename) => emit(
            "fabric-api",
            1,
            1,
            &format!("Fabric API {} 已安装", filename),
        ),
        Err(error) if crate::instance::is_cancelled(cancel_name) => return Err(error),
        Err(error) => {
            eprintln!("[install] 已跳过 Fabric API 自动安装: {}", error);
            emit(
                "fabric-api",
                0,
                0,
                &format!("已跳过 Fabric API：{}；可稍后手动安装", error),
            );
        }
    }
    Ok(())
}

fn try_fabric_api_files(
    versions: &serde_json::Value,
    mc_version: &str,
    cancel_name: &str,
    mut install: impl FnMut(&serde_json::Value) -> Result<String, String>,
) -> Result<String, String> {
    let versions = versions.as_array().ok_or("Fabric API 响应不是数组")?;
    let mut seen = std::collections::HashSet::new();
    let mut first_error = None;
    // 同一 MC 版本的新版 API 可能提高 Loader 下限，保留有界的旧版本尝试。
    for file in versions
        .iter()
        .filter_map(|version| {
            let for_game = version["game_versions"]
                .as_array()?
                .iter()
                .any(|value| value.as_str() == Some(mc_version));
            let for_fabric = version["loaders"]
                .as_array()?
                .iter()
                .any(|value| value.as_str() == Some("fabric"));
            if version["project_id"].as_str() != Some(FABRIC_API_PROJECT_ID)
                || !for_game
                || !for_fabric
            {
                return None;
            }
            let files = version["files"].as_array()?;
            let mut runtime_files = files.iter().filter(|file| {
                is_fabric_api_runtime_file(file)
                    && file["url"]
                        .as_str()
                        .is_some_and(|url| !url.trim().is_empty())
            });
            runtime_files
                .clone()
                .find(|file| file["primary"].as_bool() == Some(true))
                .or_else(|| runtime_files.next())
        })
        .filter(|file| file["url"].as_str().is_some_and(|url| seen.insert(url)))
        .take(12)
    {
        match install(file) {
            Ok(filename) => return Ok(filename),
            Err(error) if crate::instance::is_cancelled(cancel_name) => return Err(error),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Err(first_error.unwrap_or_else(|| format!("未找到适配 {mc_version} 的 Fabric API JAR")))
}

fn fabric_directory_token(path: &std::path::Path) -> Result<String, String> {
    instance_directory_token(path)?
        .ok_or_else(|| format!("Fabric API 安装目录已不存在: {}", path.display()))
}

struct FabricApiStaging {
    directory: std::path::PathBuf,
    directory_token: String,
    file: std::path::PathBuf,
}

impl FabricApiStaging {
    fn create(inst_dir: &std::path::Path) -> Result<Self, String> {
        let directory = inst_dir.join(format!(
            ".oaoi-fabric-api-{}-{:032x}",
            std::process::id(),
            rand::random::<u128>()
        ));
        // 只清理本次原子创建的目录及下载器已知的文件，不递归删除实例内容。
        ensure_managed_path_safe(&directory)?;
        std::fs::create_dir(&directory)
            .map_err(|error| format!("创建 Fabric API 临时目录失败: {}", error))?;
        Ok(Self {
            directory_token: fabric_directory_token(&directory)?,
            file: directory.join("fabric-api.jar"),
            directory,
        })
    }

    fn cleanup(&self) -> Result<(), String> {
        if instance_directory_token(&self.directory)?.is_none() {
            return Ok(());
        }
        let directory = hold_directory_with_token(&self.directory, &self.directory_token)?;
        let mut errors = Vec::new();
        for path in crate::downloader::fs::managed_paths(&self.file) {
            if let Err(error) = ensure_managed_path_safe(&path) {
                errors.push(error);
                continue;
            }
            if let Err(error) = std::fs::remove_file(&path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    errors.push(format!("{}: {}", path.display(), error));
                }
            }
        }
        drop(directory);
        ensure_managed_path_safe(&self.directory)?;
        if let Err(error) = std::fs::remove_dir(&self.directory) {
            if error.kind() != std::io::ErrorKind::NotFound {
                errors.push(format!("{}: {}", self.directory.display(), error));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "清理 Fabric API 临时文件失败: {}",
                errors.join("; ")
            ))
        }
    }
}

impl Drop for FabricApiStaging {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!("[install] {}", error);
        }
    }
}

fn install_fabric_api_file(
    url: &str,
    file: &serde_json::Value,
    inst_dir: &std::path::Path,
    mc_version: &str,
    loader_version: &str,
    use_mirror: bool,
    cancel_name: &str,
    minecraft_jar: Option<&std::path::Path>,
) -> Result<String, String> {
    let check_cancelled = || {
        if crate::instance::is_cancelled(cancel_name) {
            Err("用户取消 Fabric API 安装".to_string())
        } else {
            Ok(())
        }
    };
    check_cancelled()?;
    if !is_fabric_api_runtime_file(file) {
        return Err("Fabric API 文件不是可安装的 JAR".to_string());
    }
    let filename = safe_path_name(
        file["filename"].as_str().ok_or("Fabric API 文件名为空")?,
        "文件名",
    )?;
    let _instance = hold_directory_with_token(inst_dir, &fabric_directory_token(inst_dir)?)?;
    let mods_dir = inst_dir.join("mods");
    let destination = mods_dir.join(&filename);
    ensure_managed_path_safe(&destination)?;
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => return Err(format!("{} 已存在，保留原文件", filename)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("无法检查 Fabric API 目标文件: {}", error)),
    }

    let staging = FabricApiStaging::create(inst_dir)?;
    let result = (|| {
        let _staging = hold_directory_with_token(&staging.directory, &staging.directory_token)?;
        let sha1 = file["hashes"]["sha1"]
            .as_str()
            .filter(|hash| super::is_sha1_digest(hash));
        let sha512 = file["hashes"]["sha512"]
            .as_str()
            .filter(|hash| hash.len() == 128 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
        if sha1.is_none() && sha512.is_none() {
            return Err("Modrinth 官方 Fabric API 文件缺少可校验的摘要".to_string());
        }
        let mut candidates = vec![DownloadCandidate::new(url)];
        if let Some(path) = url.strip_prefix("https://cdn.modrinth.com/") {
            candidates.push(DownloadCandidate::new(format!(
                "https://mod.mcimirror.top/{path}"
            )));
            if use_mirror {
                candidates.swap(0, 1);
            }
        }
        let mut request = DownloadRequest::new("fabric-api", candidates, &staging.file)
            .with_max_size(crate::modpack::MAX_MODPACK_ENTRY_SIZE);
        if let Some(size) = file["size"].as_u64() {
            request = request.with_expected_size(size);
        }
        if let Some(sha1) = sha1 {
            request = request.with_expected_sha1(sha1);
        }
        if let Some(sha512) = sha512 {
            request = request.with_expected_sha512(sha512);
        }
        let manager = super::loader_download_manager(
            super::loader_download_options(1, 4),
            Some(cancel_name),
        )?;
        let _registration = crate::instance::register_download_manager(cancel_name, &manager);
        manager
            .download_one(request, |_| {})
            .map_err(|error| super::map_loader_download_error(error, Some(cancel_name)))?;
        check_cancelled()?;
        crate::mod_analyzer::validate_fabric_api_runtime(
            &staging.file,
            mc_version,
            loader_version,
            minecraft_jar,
        )?;
        check_cancelled()?;
        prepare_parent(&destination)?;
        // 固定目标目录，并用暂存文件的身份限定取消时的回滚。
        let _mods = hold_directory_with_token(&mods_dir, &fabric_directory_token(&mods_dir)?)?;
        ensure_managed_path_safe(&destination)?;
        let staged = required_regular_file_identity(&staging.file)?;
        check_cancelled()?;
        publish_fabric_api_without_overwrite(&staging.file, &destination)
            .map_err(|error| format!("发布 Fabric API 失败（不会覆盖已有文件）: {}", error))?;
        if let Err(error) = check_cancelled() {
            remove_owned_regular_file(&destination, &staged)
                .map_err(|cleanup| format!("{}；回滚 Fabric API 失败: {}", error, cleanup))?;
            return Err(error);
        }
        Ok(filename)
    })();
    if let Err(cleanup_error) = staging.cleanup() {
        match result {
            Ok(filename) => {
                eprintln!("[install] {}", cleanup_error);
                return Ok(filename);
            }
            Err(error) => return Err(format!("{}；{}", error, cleanup_error)),
        }
    }
    result
}

#[cfg(windows)]
fn publish_fabric_api_without_overwrite(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    crate::windows_paths::move_path_to_vacant_name(source, destination)
}

#[cfg(not(windows))]
fn publish_fabric_api_without_overwrite(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    std::fs::hard_link(source, destination)
}

fn is_fabric_api_runtime_file(file: &serde_json::Value) -> bool {
    let filename = file["filename"].as_str().unwrap_or("").to_lowercase();
    filename.ends_with(".jar")
        && !filename.contains("-sources")
        && !filename.contains("-dev")
        && !filename.contains("-javadoc")
}

pub(crate) fn validate_loader_profile(
    profile: &serde_json::Value,
    mc_version: &str,
    loader_version: &str,
) -> Result<(), String> {
    if !profile.is_object() {
        return Err("Fabric 配置格式错误".to_string());
    }
    if profile["inheritsFrom"].as_str() != Some(mc_version) {
        return Err(format!("Fabric 配置与 Minecraft {mc_version} 不匹配"));
    }
    if profile["mainClass"]
        .as_str()
        .map_or(true, |value| value.trim().is_empty())
    {
        return Err("Fabric 配置缺少 mainClass".to_string());
    }
    let libraries = profile["libraries"]
        .as_array()
        .ok_or("Fabric 配置缺少 libraries")?;
    let mut found_loader = false;
    for lib in libraries {
        let coordinate = lib["name"].as_str().ok_or("Fabric 依赖库缺少 name")?;
        let parts: Vec<&str> = coordinate.split(':').collect();
        if !matches!(parts.len(), 3 | 4)
            || parts
                .iter()
                .any(|part| part.trim().is_empty() || part.contains(['/', '\\']))
        {
            return Err(format!("Fabric 依赖库坐标无效: {coordinate}"));
        }
        let relative_path = maven_name_to_path(coordinate);
        safe_maven_path(&relative_path)
            .map_err(|error| format!("Fabric 依赖库路径无效 {coordinate}: {error}"))?;
        if let Some(url) = lib.get("url") {
            let valid_url = url
                .as_str()
                .and_then(|url| reqwest::Url::parse(url).ok())
                .is_some_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host_str().is_some()
                        && url.query().is_none()
                        && url.fragment().is_none()
                });
            if !valid_url {
                return Err(format!("Fabric 依赖库地址无效: {coordinate}"));
            }
        }
        match (parts[0], parts[1]) {
            ("net.fabricmc", "fabric-loader") => {
                if parts[2] != loader_version || parts.len() != 3 {
                    return Err(format!("Fabric 配置与 Loader {loader_version} 不匹配"));
                }
                found_loader = true;
            }
            // Fabric Meta 在无需映射的 Minecraft 版本上不会添加 intermediary。
            ("net.fabricmc", "intermediary") if parts[2] != mc_version || parts.len() != 3 => {
                return Err(format!("Fabric 映射库与 Minecraft {mc_version} 不匹配"));
            }
            _ => {}
        }
    }
    if !found_loader {
        return Err(format!("Fabric 配置缺少 Loader {loader_version} 依赖库"));
    }
    Ok(())
}

pub(crate) fn fetch_fabric_profile(
    mc_version: &str,
    loader_version: &str,
    cancel_name: &str,
) -> Result<serde_json::Value, String> {
    // Profile 含主类、JVM 参数和依赖声明，由 Fabric 官方 HTTPS 提供。
    let url = format!(
        "{FABRIC_META_OFFICIAL_API}/versions/loader/{}/{}/profile/json",
        urlencoding::encode(mc_version),
        urlencoding::encode(loader_version)
    );
    let bytes = super::fetch_install_bytes_with_redirect(
        &url,
        Some(cancel_name),
        std::time::Duration::from_secs(30),
        4 * 1024 * 1024,
        true,
    )?;
    let profile = serde_json::from_slice(&bytes)
        .map_err(|error| format!("解析 Fabric 官方配置失败: {error}"))?;
    validate_loader_profile(&profile, mc_version, loader_version)?;
    Ok(profile)
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn 中文长路径发布_fabric_api_仍拒绝覆盖已有文件() {
        let directory = crate::windows_paths::test_support::LongPathDirectory::new("fabric-api");
        let source = directory.path.join("临时下载.jar");
        let existing = directory.path.join("用户已有.jar");
        let target = directory.path.join("新的模组.jar");
        std::fs::write(&source, b"downloaded").unwrap();
        std::fs::write(&existing, b"existing").unwrap();

        let error = super::publish_fabric_api_without_overwrite(&source, &existing).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&existing).unwrap(), b"existing");
        assert_eq!(std::fs::read(&source).unwrap(), b"downloaded");

        super::publish_fabric_api_without_overwrite(&source, &target).unwrap();
        assert_eq!(std::fs::read(target).unwrap(), b"downloaded");
        assert!(!source.exists());
        assert_eq!(std::fs::read_dir(&directory.path).unwrap().count(), 2);
    }

    use super::*;

    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct ApiInstallFixture {
        root: std::path::PathBuf,
        cancel_name: String,
    }

    impl ApiInstallFixture {
        fn new() -> Self {
            let name = format!("oaoi-fabric-api-test-{:032x}", rand::random::<u128>());
            let root = std::env::temp_dir().join(&name);
            std::fs::create_dir(&root).unwrap();
            crate::instance::try_register_cancel(&name).unwrap();
            Self {
                root,
                cancel_name: name,
            }
        }

        fn install(&self, file: &serde_json::Value, loader: &str) -> Result<String, String> {
            install_fabric_api_file(
                file["url"].as_str().unwrap(),
                file,
                &self.root,
                "1.20.1",
                loader,
                false,
                &self.cancel_name,
                None,
            )
        }

        fn assert_no_staging(&self) {
            for entry in std::fs::read_dir(&self.root).unwrap() {
                assert_eq!(entry.unwrap().file_name(), "mods");
            }
        }

        fn assert_no_published_api(&self) {
            self.assert_no_staging();
            let mods = self.root.join("mods");
            if mods.exists() {
                assert_eq!(std::fs::read_dir(mods).unwrap().count(), 0);
            }
        }
    }

    impl Drop for ApiInstallFixture {
        fn drop(&mut self) {
            crate::instance::unregister_cancel(&self.cancel_name);
            let root = self.root.canonicalize().unwrap();
            let temp = std::env::temp_dir().canonicalize().unwrap();
            assert_eq!(root.parent(), Some(temp.as_path()));
            assert!(root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi-fabric-api-test-"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    struct ApiServer {
        file: serde_json::Value,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl ApiServer {
        fn start(body: Vec<u8>, status: u16, cancel_on_download: Option<String>) -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let file = serde_json::json!({
                "filename": "fabric-api-test.jar",
                "url": format!("http://{}/fabric-api.jar", server.server_addr()),
                "size": body.len(),
                "hashes": {"sha1": sha1_smol::Sha1::from(&body).digest().to_string()},
                "primary": true
            });
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = stop.clone();
            let thread = std::thread::spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    let request = server
                        .recv_timeout(std::time::Duration::from_millis(50))
                        .unwrap();
                    let Some(request) = request else {
                        continue;
                    };
                    if request.method() == &tiny_http::Method::Get {
                        if let Some(name) = &cancel_on_download {
                            crate::instance::cancel_install_task(name).unwrap();
                        }
                    }
                    let _ = request.respond(
                        tiny_http::Response::from_data(body.clone())
                            .with_status_code(tiny_http::StatusCode(status)),
                    );
                }
            });
            Self {
                file,
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for ApiServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.thread.take().unwrap().join().unwrap();
        }
    }

    fn fabric_api_jar(mc: &str, loader: &str) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer
            .start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(
                serde_json::json!({
                    "schemaVersion": 1,
                    "id": "fabric-api",
                    "version": "0.92.12+1.20.1",
                    "depends": {"minecraft": mc, "fabricloader": loader}
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn fabric_配置须匹配所选游戏和加载器并包含可用的库() {
        let mut profile = serde_json::json!({
            "inheritsFrom": "1.20.1",
            "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
            "libraries": [
                {"name": "net.fabricmc:intermediary:1.20.1"},
                {"name": "net.fabricmc:fabric-loader:0.16.9"}
            ]
        });
        assert!(validate_loader_profile(&profile, "1.20.1", "0.16.9").is_ok());
        assert!(validate_loader_profile(&profile, "1.20.2", "0.16.9").is_err());
        assert!(validate_loader_profile(&profile, "1.20.1", "0.16.8").is_err());

        profile["libraries"][0]["name"] = serde_json::json!("net.fabricmc:intermediary:1.20.2");
        assert!(validate_loader_profile(&profile, "1.20.1", "0.16.9").is_err());
        profile["libraries"][0]["name"] = serde_json::json!("example:bad/path:1.0");
        assert!(validate_loader_profile(&profile, "1.20.1", "0.16.9").is_err());

        profile["inheritsFrom"] = serde_json::json!("26.3");
        profile["libraries"] = serde_json::json!([{"name": "net.fabricmc:fabric-loader:0.16.9"}]);
        assert!(validate_loader_profile(&profile, "26.3", "0.16.9").is_ok());
        profile["libraries"] = serde_json::json!([]);
        assert!(validate_loader_profile(&profile, "26.3", "0.16.9").is_err());
    }

    #[test]
    fn 官方_fabric_api_候选不兼容时尝试列表内的其他版本() {
        let fixture = ApiInstallFixture::new();
        let incompatible = ApiServer::start(fabric_api_jar("1.20.1", ">=0.16.10"), 200, None);
        let compatible_body = fabric_api_jar("1.20.1", ">=0.14");
        let compatible = ApiServer::start(compatible_body.clone(), 200, None);
        let versions = serde_json::json!([&incompatible.file, &compatible.file].map(|file| {
            serde_json::json!({
                "project_id": FABRIC_API_PROJECT_ID,
                "game_versions": ["1.20.1"],
                "loaders": ["fabric"],
                "files": [file]
            })
        }));
        let result = try_fabric_api_files(&versions, "1.20.1", &fixture.cancel_name, |file| {
            fixture.install(file, "0.14.21")
        })
        .unwrap();
        assert_eq!(result, "fabric-api-test.jar");
        assert_eq!(
            std::fs::read(fixture.root.join("mods/fabric-api-test.jar")).unwrap(),
            compatible_body
        );
        fixture.assert_no_staging();
    }

    #[test]
    fn 自动api下载校验兼容后才发布且清理全部暂存() {
        let fixture = ApiInstallFixture::new();
        let body = fabric_api_jar("1.20.1", ">=0.16.10");
        let server = ApiServer::start(body.clone(), 200, None);
        assert_eq!(
            fixture.install(&server.file, "0.16.14").unwrap(),
            "fabric-api-test.jar"
        );
        assert_eq!(
            std::fs::read(fixture.root.join("mods/fabric-api-test.jar")).unwrap(),
            body
        );
        fixture.assert_no_staging();
    }

    #[test]
    fn 自动api在过大声明大小时不落盘() {
        let fixture = ApiInstallFixture::new();
        let body = fabric_api_jar("1.20.1", ">=0.14");
        let server = ApiServer::start(body, 200, None);
        let mut file = server.file.clone();
        file["size"] = serde_json::json!(crate::modpack::MAX_MODPACK_ENTRY_SIZE + 1);
        let error = fixture.install(&file, "0.16.14").unwrap_err();
        assert!(error.contains("大小超过限制"), "{error}");
        fixture.assert_no_published_api();
    }

    #[test]
    fn 自动api拒绝不兼容loader和mc以及不可解析的jar且不落mods() {
        for (body, expected) in [
            (fabric_api_jar("1.20.1", ">=0.16.10"), "fabricloader"),
            (fabric_api_jar("1.21", ">=0.14"), "minecraft"),
            (b"invalid jar".to_vec(), "Fabric"),
        ] {
            let fixture = ApiInstallFixture::new();
            let server = ApiServer::start(body, 200, None);
            let error = fixture.install(&server.file, "0.14.21").unwrap_err();
            assert!(error.contains(expected), "{}", error);
            fixture.assert_no_published_api();
        }
    }

    #[test]
    fn 自动api下载失败或下载中取消均清理暂存且不发布() {
        for cancelled in [false, true] {
            let fixture = ApiInstallFixture::new();
            let server = ApiServer::start(
                fabric_api_jar("1.20.1", ">=0.14"),
                if cancelled { 200 } else { 404 },
                cancelled.then(|| fixture.cancel_name.clone()),
            );
            let error = fixture.install(&server.file, "0.14.21").unwrap_err();
            if cancelled {
                assert!(crate::instance::is_cancelled(&fixture.cancel_name));
                assert!(error.contains("取消"), "{}", error);
            } else {
                assert!(error.contains("404"), "{}", error);
            }
            fixture.assert_no_published_api();
        }
    }

    #[test]
    fn 自动api保留原有同名文件且发布时不覆盖并发目标() {
        let fixture = ApiInstallFixture::new();
        let mods = fixture.root.join("mods");
        std::fs::create_dir(&mods).unwrap();
        let destination = mods.join("fabric-api-test.jar");
        std::fs::write(&destination, b"original file").unwrap();
        let file = serde_json::json!({
            "filename": "fabric-api-test.jar",
            "url": "http://127.0.0.1:1/not-requested"
        });
        let error = fixture.install(&file, "0.14.21").unwrap_err();
        assert!(error.contains("保留原文件"));
        assert_eq!(std::fs::read(&destination).unwrap(), b"original file");
        fixture.assert_no_staging();

        let staging = FabricApiStaging::create(&fixture.root).unwrap();
        std::fs::write(&staging.file, fabric_api_jar("1.20.1", ">=0.14")).unwrap();
        assert!(publish_fabric_api_without_overwrite(&staging.file, &destination).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"original file");
        assert!(staging.file.exists());
        drop(staging);
        fixture.assert_no_staging();
    }

    #[test]
    fn 自动api拒绝无摘要文件和双摘要不一致的文件() {
        let fixture = ApiInstallFixture::new();
        let body = fabric_api_jar("1.20.1", ">=0.14");
        let server = ApiServer::start(body, 200, None);
        let mut file = server.file.clone();
        file["hashes"] = serde_json::Value::Null;
        assert!(fixture
            .install(&file, "0.14.21")
            .unwrap_err()
            .contains("摘要"));

        let mut file = server.file.clone();
        file["hashes"]["sha512"] = serde_json::Value::String("0".repeat(128));
        assert!(fixture
            .install(&file, "0.14.21")
            .unwrap_err()
            .contains("sha512"));
        fixture.assert_no_published_api();
    }
}
