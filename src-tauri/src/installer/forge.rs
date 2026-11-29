use super::{
    copy_local_library_if_valid, default_library_maven_base, download_loader_installer,
    existing_file_ok, installer_generated_client_library, make_emitter, maven_name_to_path,
    merge_libraries, native_library_for_java_arch, parallel_install_libraries, safe_maven_path,
    LoaderDownloadTask,
};
use crate::instance::{libraries_dir, version_jar_path};
use tauri::Emitter;

fn checked_legacy_jar(
    path: &std::path::Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
    cancel_name: &str,
) -> Result<Option<(String, u64)>, String> {
    use std::io::Read;

    crate::downloader::fs::ensure_managed_path_safe(path)?;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "读取 Forge 内置库失败 {}: {}",
                path.display(),
                error
            ))
        }
    };
    if !file
        .metadata()
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
    {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(super::MAX_INSTALLER_ENTRY_SIZE + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("读取 Forge 内置库失败: {}", error))?;
    let size = bytes.len() as u64;
    if size > super::MAX_INSTALLER_ENTRY_SIZE || expected_size.is_some_and(|value| value != size) {
        return Ok(None);
    }
    let sha1 = sha1_smol::Sha1::from(bytes.as_slice()).digest().to_string();
    if expected_sha1
        .filter(|value| !value.trim().is_empty())
        .is_some_and(|value| !value.eq_ignore_ascii_case(&sha1))
    {
        return Ok(None);
    }
    let Ok(mut archive) = zip::ZipArchive::new(std::io::Cursor::new(&bytes)) else {
        return Ok(None);
    };
    if archive.is_empty() || archive.len() > super::MAX_INSTALLER_ARCHIVE_ENTRIES {
        return Ok(None);
    }
    let mut total = 0u64;
    let mut has_file = false;
    for index in 0..archive.len() {
        if crate::instance::is_cancelled(cancel_name) {
            return Err("用户取消安装".to_string());
        }
        let Ok(mut entry) = archive.by_index(index) else {
            return Ok(None);
        };
        if entry.is_dir() {
            continue;
        }
        has_file = true;
        let remaining = super::MAX_INSTALLER_TOTAL_SIZE.saturating_sub(total);
        let limit = remaining.min(super::MAX_INSTALLER_ENTRY_SIZE);
        if entry.size() > limit {
            return Ok(None);
        }
        // 读到条目末尾才能验证 CRC，只有中央目录完整的截断 JAR 不能复用。
        let Ok(copied) = std::io::copy(&mut (&mut entry).take(limit + 1), &mut std::io::sink())
        else {
            return Ok(None);
        };
        if copied > limit {
            return Ok(None);
        }
        total += copied;
    }
    Ok(has_file.then_some((sha1, size)))
}

fn copy_bundled_forge_library(
    profile: Option<&serde_json::Value>,
    temp_dir: &std::path::Path,
    lib_name: &str,
    relative_path: &std::path::Path,
    dest: &std::path::Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
    cancel_name: &str,
) -> Result<bool, String> {
    let local_maven = temp_dir.join("maven").join(relative_path);
    crate::downloader::fs::ensure_managed_path_safe(&local_maven)?;
    if local_maven.exists()
        && copy_local_library_if_valid(
            &local_maven,
            dest,
            expected_sha1,
            expected_size,
            cancel_name,
        )?
    {
        return Ok(true);
    }

    let Some(install) = profile.and_then(|value| value.get("install")) else {
        return Ok(false);
    };
    if install.get("path").and_then(|value| value.as_str()) != Some(lib_name) {
        return Ok(false);
    }
    let Some(file_path) = install.get("filePath").and_then(|value| value.as_str()) else {
        return Ok(false);
    };
    if safe_maven_path(&maven_name_to_path(lib_name))? != relative_path {
        return Err("Forge 内置主库的 Maven 路径与版本配置不一致".to_string());
    }
    // 旧安装器把主库放在根目录，必须按坐标精确匹配，不能把它当成其他依赖的副本。
    let source = crate::instance::safe_join(temp_dir, file_path)?;
    if !source
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("jar"))
    {
        return Err("Forge 内置主库必须是 JAR 文件".to_string());
    }
    if expected_sha1.is_some_and(super::is_sha1_digest)
        && checked_legacy_jar(dest, expected_sha1, expected_size, cancel_name)?.is_some()
    {
        return Ok(true);
    }
    let Some((sha1, size)) =
        checked_legacy_jar(&source, expected_sha1, expected_size, cancel_name)?
    else {
        return Ok(false);
    };
    // 老 profile 常缺少校验信息，只有与已验证归档内副本相同的缓存才能复用。
    copy_local_library_if_valid(&source, dest, Some(&sha1), Some(size), cancel_name)
}

pub fn install_forge_with_task_names(
    app_handle: &tauri::AppHandle,
    progress_name: &str,
    version_name: &str,
    cancel_name: &str,
    mc_version: &str,
    loader_version: &str,
    game_dir: &std::path::Path,
    inst_dir: &std::path::Path,
    _http: &reqwest::blocking::Client,
    selected_java_arch: Option<&str>,
    resolve_java: impl FnOnce() -> Result<String, String>,
    use_mirror: bool,
    ver_json: &mut serde_json::Value,
    client_status: &std::sync::mpsc::Receiver<Result<(), String>>,
) -> Result<(), String> {
    let emit = make_emitter(app_handle, progress_name, cancel_name);
    emit("forge", 0, 1, &format!("处理 Forge {}...", loader_version));

    let libs_dir = libraries_dir(game_dir);
    emit("forge", 0, 100, "等待同一依赖库目录的其他安装器...");
    let _forge_guard = super::lock_forge_installation(&libs_dir, cancel_name)?;
    super::recover_processor_publication(&libs_dir, Some(cancel_name))?;

    let forge_full_ver = format!("{}-{}", mc_version, loader_version);
    let installer_url = format!(
        "https://maven.minecraftforge.net/net/minecraftforge/forge/{0}/forge-{0}-installer.jar",
        forge_full_ver
    );
    let staging = super::LoaderInstallerStaging::create(inst_dir)?;
    let installer_path = staging.directory.join("installer.jar");

    emit("forge-installer", 0, 1, "下载并校验 Forge 安装器...");
    let temp_dir = staging.directory.join("unpacked");
    let progress_app = app_handle.clone();
    let progress_instance = progress_name.to_string();
    let progress_id = super::progress_task_id(cancel_name);
    let (parsed_forge, install_profile, installer_guard) = download_loader_installer(
        &installer_url,
        &installer_path,
        &temp_dir,
        "Forge",
        mc_version,
        loader_version,
        use_mirror,
        cancel_name,
        move |downloaded, total| {
            let total = total.unwrap_or_else(|| downloaded.max(1)).max(1);
            let _ = progress_app.emit(
                "install-progress",
                serde_json::json!({
                    "name": progress_instance,
                    "task_id": progress_id,
                    "stage": "forge-installer",
                    "current": downloaded.min(usize::MAX as u64) as usize,
                    "total": total.min(usize::MAX as u64) as usize,
                    "detail": "下载并校验 Forge 安装器..."
                }),
            );
        },
    )
    .map_err(|e| format!("准备 Forge 安装器失败: {}", e))?;
    emit("forge-installer", 1, 1, "Forge 安装器已校验并解压");

    emit("forge", 30, 100, "下载 Forge 依赖库...");
    std::fs::create_dir_all(&libs_dir).map_err(|e| format!("创建 Forge 依赖库目录失败: {}", e))?;

    let mut all_libs: Vec<serde_json::Value> = Vec::new();
    if let Some(libs) = parsed_forge["libraries"].as_array() {
        all_libs.extend(libs.clone());
    }
    if let Some(ref profile) = install_profile {
        if let Some(libs) = profile["libraries"].as_array() {
            all_libs.extend(libs.clone());
        }
    }

    let java_arch = selected_java_arch.unwrap_or(std::env::consts::ARCH);
    let prepare_libraries = |java_arch: &str| -> Result<Vec<(String, std::path::PathBuf)>, String> {
        let total_libs = all_libs.len();
        let mut download_tasks: Vec<LoaderDownloadTask> = Vec::new();
        let mut declared_libraries = Vec::new();
        let mut generated_libs: Vec<(String, std::path::PathBuf)> = Vec::new();

        for (index, lib) in all_libs.iter().enumerate() {
            if crate::instance::is_cancelled(cancel_name) {
                return Err("用户取消安装".to_string());
            }
            let lib_name = lib["name"].as_str().unwrap_or("");
            if !crate::instance::version_rules_allowed(lib.get("rules"), java_arch) {
                continue;
            }
            let native = native_library_for_java_arch(lib, java_arch);
            let native_task = native.as_ref().map(|native| {
                let artifact = native.artifact;
                let base = lib["url"].as_str().unwrap_or_else(|| default_library_maven_base(lib_name, true));
                let url = artifact
                    .and_then(|value| value["url"].as_str())
                    .filter(|url| !url.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{}/{}", base.trim_end_matches('/'), native.path));
                let sha1 = artifact.and_then(|value| value["sha1"].as_str()).map(str::to_string);
                let size = artifact.and_then(|value| value["size"].as_u64());
                (native.path.clone(), url, sha1, size)
            });

            let (rel_path, artifact_url, sha1, expected_size) =
                if let Some(artifact) = lib["downloads"]["artifact"].as_object() {
                    let path = artifact
                        .get("path")
                        .and_then(|p| p.as_str())
                        .unwrap_or("")
                        .to_string();
                    let url = artifact
                        .get("url")
                        .and_then(|u| u.as_str())
                        .unwrap_or("")
                        .to_string();
                    let sha1 = artifact
                        .get("sha1")
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_string());
                    let size = artifact.get("size").and_then(|size| size.as_u64());
                    // 同时声明普通库和原生库的条目要准备两个产物。
                    if let Some((native_path, url, sha1, size)) = native_task {
                        download_tasks.push((url, libs_dir.join(safe_maven_path(&native_path)?), sha1, size));
                    }
                    (path, url, sha1, size)
                } else if let Some(native_task) = native_task {
                    native_task
                } else if lib["natives"].is_object() {
                    continue;
                } else if !lib_name.is_empty() {
                    let path = maven_name_to_path(lib_name);
                    let url_base = lib.get("url").and_then(|u| u.as_str()).unwrap_or_else(|| {
                        default_library_maven_base(lib_name, false)
                    });
                    let url = format!("{}/{}", url_base.trim_end_matches('/'), path);
                    let sha1 = lib
                        .get("sha1")
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_string());
                    let size = lib.get("size").and_then(|size| size.as_u64());
                    (path, url, sha1, size)
                } else {
                    continue;
                };

            if rel_path.is_empty() {
                continue;
            }
            let Ok(rel_path_buf) = safe_maven_path(&rel_path) else {
                eprintln!("[forge] skip unsafe library path: {}", rel_path);
                continue;
            };
            let dest = libs_dir.join(&rel_path_buf);
            declared_libraries.push((
                index + 1, lib_name, rel_path_buf, (artifact_url, dest, sha1, expected_size),
            ));
        }

        // 缓存命中和安装器内置库同样须与两份清单的声明一致。
        let groups = super::dedupe_loader_download_tasks(
            std::mem::take(&mut download_tasks).into_iter()
                .chain(declared_libraries.iter().map(|(_, _, _, task)| task.clone()))
                .collect(),
        )?;
        let destination_key = crate::downloader::manager::destination_key;
        let checks = groups.iter().map(|(_, dest, sha1, size)| {
            (destination_key(dest), (sha1.as_deref(), *size))
        }).collect::<std::collections::HashMap<_, _>>();
        let mut prepared = std::collections::HashSet::new();
        let mut generated = std::collections::HashMap::new();
        for (scanned, lib_name, rel_path_buf, (_, dest, _, _)) in declared_libraries {
            if crate::instance::is_cancelled(cancel_name) {
                return Err("用户取消安装".to_string());
            }
            let key = destination_key(&dest);
            if prepared.contains(&key) {
                continue;
            }
            let (sha1, expected_size) = checks.get(&key).copied().ok_or_else(|| {
                format!("Forge 依赖库路径已变化: {}", dest.display())
            })?;
            if sha1.is_some() && existing_file_ok(&dest, sha1, expected_size) {
                prepared.insert(key);
                continue;
            }

            if copy_bundled_forge_library(
                install_profile.as_ref(),
                &temp_dir,
                lib_name,
                &rel_path_buf,
                &dest,
                sha1,
                expected_size,
                cancel_name,
            )? {
                prepared.insert(key);
                emit(
                    "forge",
                    30 + (scanned * 20 / total_libs.max(1)),
                    100,
                    &format!("复制本地库 {}/{}", scanned, total_libs),
                );
                continue;
            }

            if installer_generated_client_library(lib_name) {
                generated.entry(key).or_insert(lib_name);
            }
        }
        // 后续任务也用完整声明，已有正确摘要的本地库不会被无摘要任务覆盖。
        for (urls, dest, sha1, size) in groups {
            let key = destination_key(&dest);
            if prepared.contains(&key) {
                continue;
            }
            if !urls.is_empty() {
                download_tasks.extend(urls.into_iter().map(|url| (url, dest.clone(), sha1.clone(), size)));
            } else if let Some(lib_name) = generated.get(&key) {
                generated_libs.push((lib_name.to_string(), dest));
            } else {
                return Err(format!("Forge 库缺少下载地址: {}", dest.display()));
            }
        }
        if !download_tasks.is_empty() {
            let total = download_tasks.len();
            emit(
                "forge-libs",
                0,
                total,
                &format!("并行下载 {} 个 Forge 依赖库...", total),
            );
            let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let app_clone = app_handle.clone();
            let done_reporter = done.clone();
            let inst_name_copy = progress_name.to_string();
            let task_id = super::progress_task_id(cancel_name);
            let reporter = std::thread::Builder::new()
                .spawn(move || loop {
                    let finished = done_reporter.load(std::sync::atomic::Ordering::Relaxed);
                    let _ = app_clone.emit(
                        "install-progress",
                        serde_json::json!({
                            "name": inst_name_copy,
                            "task_id": task_id,
                            "stage": "forge-libs",
                            "current": finished,
                            "total": total,
                            "detail": format!("Forge 依赖库 {}/{}", finished, total)
                        }),
                    );
                    if finished >= total {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(300));
                })
                .map_err(|error| format!("创建 Forge 安装进度线程失败: {error}"))?;
            let result = parallel_install_libraries(app_handle, download_tasks, &done, 32, use_mirror, cancel_name);
            let _ = reporter.join();
            result.map_err(|e| format!("Forge 依赖库下载失败: {}", e))?;
            emit("forge-libs", total, total, "Forge 依赖库下载完成");
        }

        Ok(generated_libs)
    };
    let mut generated_libs = prepare_libraries(java_arch)?;

    // 处理器共用暂存事务，整条链通过后才发布共享库。
    if let Some(ref profile) = install_profile {
        let client_jar = version_jar_path(inst_dir, version_name);
        emit("forge", 70, 100, "校验并准备处理器...");
        super::processors::run_client_processors(
            profile,
            &all_libs,
            &libs_dir,
            &client_jar,
            &installer_path,
            &temp_dir,
            inst_dir,
            mc_version,
            |generated_libs| {
                let java_path = resolve_java()?;
                let actual_arch = crate::java_detect::java_executable_architecture(
                    std::path::Path::new(&java_path),
                ).unwrap_or(std::env::consts::ARCH);
                // 自动选择的 JVM 可与启动器架构不同，准备它实际需要的库。
                if actual_arch != java_arch {
                    *generated_libs = prepare_libraries(actual_arch)?;
                }
                Ok(java_path)
            },
            cancel_name,
            "Forge",
            &mut generated_libs,
            client_status,
            |index, total, reused| {
                emit(
                    "forge",
                    70 + (index * 25 / total.max(1)),
                    100,
                    &if reused {
                        "已复用校验通过的处理器输出".to_string()
                    } else {
                        format!("执行处理器 {}/{}...", index + 1, total)
                    },
                );
            },
        )?;
    }
    for (lib_name, dest) in &generated_libs {
        if !dest.exists() {
            return Err(format!(
                "Forge processor 未生成库: {} ({})",
                lib_name,
                dest.display()
            ));
        }
    }

    emit("forge", 95, 100, "合并 Forge 配置...");

    if let Some(main_class) = parsed_forge["mainClass"].as_str() {
        ver_json["mainClass"] = serde_json::Value::String(main_class.to_string());
    }

    if let Some(forge_libs) = parsed_forge["libraries"].as_array() {
        if let Some(existing_libs) = ver_json["libraries"].as_array_mut() {
            merge_libraries(existing_libs, forge_libs);
        }
    }

    let forge_args = &parsed_forge["arguments"];
    if !forge_args.is_null() {
        let mut base_jvm = vec![];
        let mut base_game = vec![];

        if let Some(existing) = ver_json["arguments"]["jvm"].as_array() {
            base_jvm.extend(existing.clone());
        }
        if let Some(existing) = ver_json["arguments"]["game"].as_array() {
            base_game.extend(existing.clone());
        }

        if let Some(f_jvm) = forge_args["jvm"].as_array() {
            base_jvm.extend(f_jvm.clone());
        }
        if let Some(f_game) = forge_args["game"].as_array() {
            base_game.extend(f_game.clone());
        }

        if !base_jvm.is_empty() || !base_game.is_empty() {
            ver_json["arguments"] = serde_json::json!({
                "jvm": base_jvm,
                "game": base_game
            });
        }
    } else if let Some(minecraft_args) = parsed_forge["minecraftArguments"].as_str() {
        ver_json["minecraftArguments"] = serde_json::Value::String(minecraft_args.to_string());
    }

    ver_json["loader"] = serde_json::json!({
        "type": "forge",
        "version": loader_version
    });

    emit("forge", 100, 100, "Forge 安装完成");
    drop(installer_guard);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::copy_bundled_forge_library;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    const COORD: &str = "net.minecraftforge:forge:1.7.10-10.13.4.1614-1.7.10";
    const UNIVERSAL: &str = "forge-1.7.10-10.13.4.1614-1.7.10-universal.jar";

    struct Fixture {
        root: PathBuf,
        unpacked: PathBuf,
        relative: PathBuf,
        dest: PathBuf,
        profile: serde_json::Value,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "oaoi-forge-bundled-{}-{:032x}",
                std::process::id(),
                rand::random::<u128>()
            ));
            let unpacked = root.join("unpacked");
            std::fs::create_dir_all(&unpacked).unwrap();
            let relative = super::safe_maven_path(&super::maven_name_to_path(COORD)).unwrap();
            let dest = root.join("libraries").join(&relative);
            let profile = serde_json::json!({
                "install": {"path": COORD, "filePath": UNIVERSAL},
                "versionInfo": {"libraries": [{"name": COORD}]}
            });
            Self {
                root,
                unpacked,
                relative,
                dest,
                profile,
            }
        }

        fn extract(&self, source_path: &str, content: &[u8]) {
            let installer = self.root.join("installer.jar");
            let file = std::fs::File::create(&installer).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("install_profile.json", options).unwrap();
            zip.write_all(&serde_json::to_vec(&self.profile).unwrap())
                .unwrap();
            zip.start_file(source_path, options).unwrap();
            zip.write_all(content).unwrap();
            zip.finish().unwrap();
            super::super::extract_installer_archive(
                &mut crate::downloader::fs::open_stable_read(&installer).unwrap(),
                &self.unpacked,
                "Forge",
                "bundled-test",
            )
            .unwrap();
        }

        fn copy(&self, sha1: Option<&str>, size: Option<u64>) -> Result<bool, String> {
            let profile = std::fs::read(self.unpacked.join("install_profile.json"))
                .ok()
                .map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).unwrap())
                .unwrap_or_else(|| self.profile.clone());
            copy_bundled_forge_library(
                Some(&profile),
                &self.unpacked,
                COORD,
                &self.relative,
                &self.dest,
                sha1,
                size,
                "bundled-test",
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let resolved = self.root.canonicalize().unwrap();
            let temp = std::env::temp_dir().canonicalize().unwrap();
            assert_eq!(resolved.parent(), Some(temp.as_path()));
            assert!(resolved
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi-forge-bundled-"));
            std::fs::remove_dir_all(resolved).unwrap();
        }
    }

    fn jar_bytes(payload: &[u8]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("META-INF/MANIFEST.MF", options).unwrap();
        zip.write_all(b"Manifest-Version: 1.0\n\n").unwrap();
        zip.start_file("example/Forge.class", options).unwrap();
        zip.write_all(payload).unwrap();
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn 旧布局无哈希主库按_profile_复制到正确_maven_路径() {
        let fixture = Fixture::new();
        let content = jar_bytes(b"legacy-forge-fixture");
        fixture.extract(UNIVERSAL, &content);
        assert!(fixture.copy(None, None).unwrap());
        assert_eq!(std::fs::read(&fixture.dest).unwrap(), content);
    }

    #[test]
    fn 新布局仍从_maven_目录复制且不绕过哈希校验() {
        let mut fixture = Fixture::new();
        fixture.profile = serde_json::json!({"libraries": [{"name": COORD}]});
        let content = jar_bytes(b"modern-forge-fixture");
        fixture.extract(
            &format!(
                "maven/{}",
                fixture.relative.to_string_lossy().replace('\\', "/")
            ),
            &content,
        );
        let sha1 = sha1_smol::Sha1::from(&content).digest().to_string();
        assert!(!fixture
            .copy(Some(&"0".repeat(40)), Some(content.len() as u64))
            .unwrap());
        assert!(!fixture.dest.exists());
        assert!(fixture
            .copy(Some(&sha1), Some(content.len() as u64))
            .unwrap());
        assert_eq!(std::fs::read(&fixture.dest).unwrap(), content);
    }

    #[test]
    fn 旧布局只匹配主库坐标并拒绝越界文件路径() {
        let mut fixture = Fixture::new();
        std::fs::write(fixture.unpacked.join(UNIVERSAL), jar_bytes(b"fixture")).unwrap();
        fixture.profile["install"]["path"] = "other:library:1.0".into();
        assert!(!fixture.copy(None, None).unwrap());
        fixture.profile["install"]["path"] = COORD.into();
        for unsafe_path in [
            "../outside.jar",
            "/outside.jar",
            "C:\\outside.jar",
            "file.jar:stream",
        ] {
            fixture.profile["install"]["filePath"] = unsafe_path.into();
            assert!(fixture.copy(None, None).is_err(), "{}", unsafe_path);
        }
        assert!(!fixture.dest.exists());
    }

    #[test]
    fn 旧布局损坏归档和错误校验信息不会覆盖原文件() {
        let fixture = Fixture::new();
        let content = jar_bytes(b"crc-checked-fixture");
        let mut corrupt = content.clone();
        let position = corrupt
            .windows(b"crc-checked-fixture".len())
            .position(|window| window == b"crc-checked-fixture")
            .unwrap();
        corrupt[position] ^= 1;
        std::fs::create_dir_all(fixture.dest.parent().unwrap()).unwrap();
        std::fs::write(&fixture.dest, b"old-incomplete-file").unwrap();
        let source = fixture.unpacked.join(UNIVERSAL);
        for bad in [b"not-a-jar".to_vec(), corrupt] {
            std::fs::write(&source, bad).unwrap();
            assert!(!fixture.copy(None, None).unwrap());
            assert_eq!(
                std::fs::read(&fixture.dest).unwrap(),
                b"old-incomplete-file"
            );
        }
        std::fs::write(&source, &content).unwrap();
        assert!(!fixture.copy(Some(&"0".repeat(40)), None).unwrap());
        assert!(!fixture.copy(None, Some(content.len() as u64 + 1)).unwrap());
        assert_eq!(
            std::fs::read(&fixture.dest).unwrap(),
            b"old-incomplete-file"
        );
        assert!(fixture.copy(None, None).unwrap());
        assert_eq!(std::fs::read(&fixture.dest).unwrap(), content);
    }

    #[test]
    fn 旧布局有可信摘要时复用缓存且无摘要时核对归档内副本() {
        let fixture = Fixture::new();
        let installed = jar_bytes(b"already-installed");
        let bundled = jar_bytes(b"another-library");
        let sha1 = sha1_smol::Sha1::from(&installed).digest().to_string();
        std::fs::create_dir_all(fixture.dest.parent().unwrap()).unwrap();
        std::fs::write(&fixture.dest, &installed).unwrap();
        std::fs::write(fixture.unpacked.join(UNIVERSAL), &bundled).unwrap();

        assert!(fixture
            .copy(Some(&sha1), Some(installed.len() as u64))
            .unwrap());
        assert_eq!(std::fs::read(&fixture.dest).unwrap(), installed);
        assert!(fixture.copy(None, None).unwrap());
        assert_eq!(std::fs::read(&fixture.dest).unwrap(), bundled);
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        use std::os::windows::process::CommandExt;
        let output = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[cfg(windows)]
    fn 旧布局拒绝重解析点作为内置库源或目标目录() {
        let mut fixture = Fixture::new();
        let external = fixture.root.join("external");
        std::fs::create_dir_all(&external).unwrap();
        let content = jar_bytes(b"outside-fixture");
        std::fs::write(external.join(UNIVERSAL), &content).unwrap();
        let source_link = fixture.unpacked.join("redirect");
        junction(&source_link, &external);
        fixture.profile["install"]["filePath"] = format!("redirect/{}", UNIVERSAL).into();
        assert!(fixture.copy(None, None).is_err());
        std::fs::remove_dir(&source_link).unwrap();

        fixture.profile["install"]["filePath"] = UNIVERSAL.into();
        std::fs::write(fixture.unpacked.join(UNIVERSAL), &content).unwrap();
        let dest_link = fixture.root.join("libraries");
        junction(&dest_link, &external);
        assert!(fixture.copy(None, None).is_err());
        assert!(!external.join(&fixture.relative).exists());
        assert_eq!(std::fs::read(external.join(UNIVERSAL)).unwrap(), content);
        std::fs::remove_dir(dest_link).unwrap();
    }
}
