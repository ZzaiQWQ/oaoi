use super::{
    build_data_map, get_jar_main_class, maven_name_to_path, processor_output_valid,
    resolve_data_arg, run_java_process_cancelable, safe_maven_path, verify_processor_outputs,
    wait_for_installed_client,
};
use crate::downloader::manager::lock_destinations;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// 整条处理器链使用独立副本，取消 Java 时不会留下被截断的共享库。
pub(super) fn run_client_processors(
    profile: &serde_json::Value,
    all_libraries: &[serde_json::Value],
    libraries: &Path,
    client_jar: &Path,
    installer: &Path,
    extracted: &Path,
    instance: &Path,
    mc_version: &str,
    resolve_java: impl FnOnce(&mut Vec<(String, PathBuf)>) -> Result<String, String>,
    cancel_name: &str,
    loader: &str,
    generated_libraries: &mut Vec<(String, PathBuf)>,
    client_status: &std::sync::mpsc::Receiver<Result<(), String>>,
    progress: impl Fn(usize, usize, bool),
) -> Result<(), String> {
    let processors = client_processors(profile);
    if processors.is_empty() {
        return Ok(());
    }
    crate::instance::validate_java_classpath_path(libraries, "依赖库目录")?;
    crate::instance::validate_java_classpath_path(client_jar, "版本 JAR 路径")?;
    crate::instance::validate_java_classpath_path(extracted, "安装器临时目录")?;
    wait_for_installed_client(client_jar, cancel_name, client_status)?;
    let original_data = build_data_map(
        profile, libraries, client_jar, installer, extracted, mc_version,
    );
    let cancel = crate::instance::install_cancel_flag(cancel_name).unwrap_or_default();
    if can_reuse_processors(
        &processors,
        &original_data,
        libraries,
        instance,
        loader,
        &cancel,
    ) && generated_libraries.iter().all(|(name, path)| {
        generated_library_ok(
            path,
            name,
            all_libraries,
            &processors,
            &original_data,
            libraries,
            instance,
            &cancel,
        )
        .unwrap_or(false)
    }) {
        check_cancel(cancel_name)?;
        progress(processors.len(), processors.len(), true);
        return Ok(());
    }

    check_cancel(cancel_name)?;
    // 没有客户端处理器或输出可复用时，安装无需查找、运行或下载 Java。
    let java = resolve_java(generated_libraries)?;
    check_cancel(cancel_name)?;
    let stage = ProcessorStage::new(extracted)?;
    let stage_libraries = stage.root.join("libraries");
    std::fs::create_dir_all(&stage_libraries).map_err(|e| e.to_string())?;
    let needed = referenced_libraries(profile, all_libraries, libraries, &original_data)?;
    let mut originals = BTreeMap::new();
    for relative in needed {
        check_cancel(cancel_name)?;
        let source = safe_library_file(libraries, &relative)?;
        if crate::downloader::fs::check_replacement_state(&source)? && !source.exists() {
            return Err(format!("依赖库存在未确认的下载备份: {}", source.display()));
        }
        if source.exists() {
            let target = stage_libraries.join(&relative);
            // 输入使用稳定读句柄复制；只有发布生成的库时才锁定写入目标。
            copy_file(&source, &target, || check_cancel(cancel_name))?;
            let digest = file_sha1_cancelable(&target, || check_cancel(cancel_name))?;
            originals.insert(relative, digest);
        }
    }
    let stage_client = stage
        .root
        .join("versions")
        .join(instance.file_name().ok_or("实例目录缺少名称")?)
        .join(client_jar.file_name().ok_or("版本 jar 缺少名称")?);
    copy_file(client_jar, &stage_client, || check_cancel(cancel_name))?;
    let data = build_data_map(
        profile,
        &stage_libraries,
        &stage_client,
        installer,
        extracted,
        mc_version,
    );

    for (index, processor) in processors.iter().enumerate() {
        check_cancel(cancel_name)?;
        progress(index, processors.len(), false);
        let jar_name = processor["jar"]
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("{} processor 缺少 jar", loader))?;
        let jar_path = stage_libraries.join(safe_maven_path(&maven_name_to_path(jar_name))?);
        crate::instance::validate_java_classpath_path(&jar_path, "处理器 JAR 路径")?;
        let main_class = get_jar_main_class(&jar_path)
            .ok_or_else(|| format!("{} processor 缺少 Main-Class: {}", loader, jar_name))?;
        let mut classpath = vec![jar_path];
        if let Some(entries) = processor["classpath"].as_array() {
            for entry in entries.iter().filter_map(|entry| entry.as_str()) {
                let path = stage_libraries.join(safe_maven_path(&maven_name_to_path(entry))?);
                crate::instance::validate_java_classpath_path(&path, "处理器依赖库路径")?;
                if !path.is_file() {
                    return Err(format!(
                        "{} processor 依赖不存在: {}",
                        loader,
                        path.display()
                    ));
                }
                classpath.push(path);
            }
        }
        let args: Vec<_> = processor["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|arg| arg.as_str())
            .map(|arg| resolve_data_arg(arg, &data, &stage_libraries))
            .collect();
        validate_output_locations(processor, &data, &stage_libraries, &stage.root, extracted)?;
        let classpath =
            std::env::join_paths(classpath).map_err(|e| format!("处理器 classpath 无效: {}", e))?;
        eprintln!(
            "[{}] processor: {} main={} args={:?}",
            loader, jar_name, main_class, args
        );
        run_java_process_cancelable(
            &java,
            &classpath.to_string_lossy(),
            &main_class,
            &args,
            &stage.root,
            cancel_name,
        )
        .map_err(|error| format!("{loader} processor {jar_name} 执行失败: {error}"))?;
        verify_processor_outputs(
            processor,
            &data,
            &stage_libraries,
            &stage.root,
            loader,
            &cancel,
        )?;
    }
    for (name, original) in generated_libraries {
        let relative = original
            .strip_prefix(libraries)
            .map_err(|e| e.to_string())?;
        if !generated_library_ok(
            &stage_libraries.join(relative),
            name,
            all_libraries,
            &processors,
            &data,
            &stage_libraries,
            &stage.root,
            &cancel,
        )? {
            return Err(format!(
                "{} processor 未生成库或库校验失败: {}",
                loader, name
            ));
        }
    }
    // 后续处理器也可能修改前面的输出，提交前重新校验整条链。
    for processor in &processors {
        verify_processor_outputs(
            processor,
            &data,
            &stage_libraries,
            &stage.root,
            loader,
            &cancel,
        )?;
    }
    publish_libraries(&stage_libraries, libraries, &originals, || {
        check_cancel(cancel_name)
    })?;
    Ok(())
}

fn client_processors(profile: &serde_json::Value) -> Vec<&serde_json::Value> {
    profile["processors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|processor| {
            processor["sides"].as_array().map_or(true, |sides| {
                sides.iter().any(|side| side.as_str() == Some("client"))
            })
        })
        .collect()
}

fn can_reuse_processors(
    processors: &[&serde_json::Value],
    data: &std::collections::HashMap<String, String>,
    libraries: &Path,
    work: &Path,
    loader: &str,
    cancel: &AtomicBool,
) -> bool {
    // 未声明输出的处理器仍有副作用，不能把空校验结果当作缓存命中。
    processors.iter().all(|processor| {
        processor["outputs"]
            .as_object()
            .is_some_and(|outputs| !outputs.is_empty())
            && verify_processor_outputs(processor, data, libraries, work, loader, cancel).is_ok()
    })
}

fn generated_library_ok(
    path: &Path,
    name: &str,
    all_libraries: &[serde_json::Value],
    processors: &[&serde_json::Value],
    data: &std::collections::HashMap<String, String>,
    libraries: &Path,
    work: &Path,
    cancel: &AtomicBool,
) -> Result<bool, String> {
    if crate::downloader::fs::ensure_managed_path_safe(path).is_err()
        || !path
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
    {
        return Ok(false);
    }
    let mut has_library_expectation = false;
    for library in all_libraries
        .iter()
        .filter(|library| library["name"].as_str() == Some(name))
    {
        let artifact = if library["downloads"]["artifact"].is_object() {
            &library["downloads"]["artifact"]
        } else {
            library
        };
        let relative = artifact["path"]
            .as_str()
            .filter(|relative| !relative.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| maven_name_to_path(name));
        if !safe_maven_path(&relative).is_ok_and(|relative| libraries.join(relative) == path) {
            continue;
        }
        let sha1 = artifact["sha1"]
            .as_str()
            .filter(|sha1| !sha1.trim().is_empty());
        let size = artifact["size"].as_u64();
        if sha1.is_none() && size.is_none() {
            continue;
        }
        has_library_expectation = true;
        if !processor_output_valid(path, sha1, size, cancel)? {
            return Ok(false);
        }
    }
    if has_library_expectation {
        return Ok(true);
    }
    // 生成库没有下载校验声明时，必须由同一路径的处理器输出 SHA1 证明完整。
    let Ok(canonical) = path.canonicalize() else {
        return Ok(false);
    };
    for (raw_path, expected) in processors
        .iter()
        .filter_map(|processor| processor["outputs"].as_object())
        .flatten()
    {
        let Some(expected) = expected.as_str() else {
            continue;
        };
        let output = PathBuf::from(resolve_data_arg(raw_path, data, libraries));
        let output = if output.is_absolute() {
            output
        } else {
            work.join(output)
        };
        let sha1 = resolve_data_arg(expected, data, libraries);
        if output
            .canonicalize()
            .is_ok_and(|output| output == canonical)
            && sha1.len() == 40
            && sha1.chars().all(|ch| ch.is_ascii_hexdigit())
            && processor_output_valid(path, Some(&sha1), None, cancel)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn referenced_libraries(
    profile: &serde_json::Value,
    libraries: &[serde_json::Value],
    root: &Path,
    data: &std::collections::HashMap<String, String>,
) -> Result<BTreeSet<PathBuf>, String> {
    let mut paths = BTreeSet::new();
    for library in libraries {
        let path = library["downloads"]["artifact"]["path"]
            .as_str()
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .or_else(|| library["name"].as_str().map(maven_name_to_path));
        if let Some(path) = path {
            paths.insert(safe_maven_path(&path)?);
        }
    }
    fn add_references(
        value: &serde_json::Value,
        paths: &mut BTreeSet<PathBuf>,
    ) -> Result<(), String> {
        match value {
            serde_json::Value::String(value) if value.starts_with('[') && value.ends_with(']') => {
                paths.insert(safe_maven_path(&maven_name_to_path(
                    &value[1..value.len() - 1],
                ))?);
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    add_references(value, paths)?;
                }
            }
            serde_json::Value::Object(values) => {
                for (key, value) in values {
                    add_references(&serde_json::Value::String(key.clone()), paths)?;
                    add_references(value, paths)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    add_references(profile, &mut paths)?;
    for processor in client_processors(profile) {
        for coordinate in std::iter::once(&processor["jar"])
            .chain(processor["classpath"].as_array().into_iter().flatten())
            .filter_map(|value| value.as_str())
        {
            paths.insert(safe_maven_path(&maven_name_to_path(coordinate))?);
        }
        for raw_path in processor["outputs"]
            .as_object()
            .into_iter()
            .flat_map(|outputs| outputs.keys())
        {
            let path = PathBuf::from(resolve_data_arg(raw_path, data, root));
            if let Ok(relative) = path.strip_prefix(root) {
                paths.insert(safe_maven_path(&relative.to_string_lossy())?);
            }
        }
    }
    Ok(paths)
}

fn validate_output_locations(
    processor: &serde_json::Value,
    data: &std::collections::HashMap<String, String>,
    libraries: &Path,
    root: &Path,
    extracted: &Path,
) -> Result<(), String> {
    for raw in processor["outputs"]
        .as_object()
        .into_iter()
        .flat_map(|outputs| outputs.keys())
    {
        let path = PathBuf::from(resolve_data_arg(raw, data, libraries));
        let path = if path.is_absolute() {
            path
        } else {
            root.join(path)
        };
        if path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
            || (!path.starts_with(root) && !path.starts_with(extracted))
        {
            return Err(format!("处理器输出越过临时目录: {}", path.display()));
        }
    }
    Ok(())
}

struct ProcessorStage {
    root: PathBuf,
}

impl ProcessorStage {
    fn new(extracted: &Path) -> Result<Self, String> {
        let root = extracted.join(format!(".processor-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&root).map_err(|e| e.to_string())?;
        Ok(Self { root })
    }
}

impl Drop for ProcessorStage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn check_cancel(name: &str) -> Result<(), String> {
    if crate::instance::is_cancelled(name) {
        Err("用户取消安装".to_string())
    } else {
        Ok(())
    }
}

fn copy_file(
    source: &Path,
    target: &Path,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    check()?;
    crate::downloader::fs::prepare_parent(target)?;
    super::vanilla::copy_to_new_file(source, target, check).map(|_| ())
}

#[cfg(test)]
fn file_sha1(path: &Path) -> Result<String, String> {
    file_sha1_cancelable(path, || Ok(()))
}

fn file_sha1_cancelable(
    path: &Path,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<String, String> {
    check()?;
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut sha1 = sha1_smol::Sha1::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        check()?;
        let count = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        sha1.update(&buffer[..count]);
    }
    Ok(sha1.digest().to_string())
}

fn safe_library_file(root: &Path, relative: &Path) -> Result<PathBuf, String> {
    let relative = safe_maven_path(&relative.to_string_lossy())?;
    let mut current = root.to_path_buf();
    for part in std::iter::once(std::ffi::OsStr::new("")).chain(relative.iter()) {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => {
                #[cfg(windows)]
                let is_link = {
                    use std::os::windows::fs::MetadataExt;
                    metadata.file_attributes() & 0x400 != 0
                };
                #[cfg(not(windows))]
                let is_link = metadata.file_type().is_symlink();
                if is_link {
                    return Err(format!("处理器库路径不能经过链接: {}", current.display()));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(current)
}

fn list_library_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    fn visit(root: &Path, directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
        for entry in std::fs::read_dir(directory).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            #[cfg(windows)]
            if crate::downloader::manager::is_lock_name(&entry.file_name()) {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_path_buf();
            let path = safe_library_file(root, &relative)?;
            if path.is_dir() {
                visit(root, &path, files)?;
            } else if path.is_file() {
                files.push(relative);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    visit(root, root, &mut files)?;
    files.sort();
    Ok(files)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum PublicationPhase {
    Preparing,
    Publishing,
    Settled,
}

#[derive(Serialize, Deserialize)]
struct Publication {
    id: String,
    phase: PublicationPhase,
    entries: Vec<PublicationEntry>,
}

#[derive(Serialize, Deserialize)]
struct PublicationEntry {
    relative: PathBuf,
    original_hash: Option<String>,
    replacement_hash: String,
}

struct PublicationPaths {
    target: PathBuf,
    replacement: PathBuf,
    backup: PathBuf,
}

const MAX_PUBLICATION_JOURNAL: u64 = 2 * 1024 * 1024;

fn publication_journal(libraries: &Path) -> PathBuf {
    libraries.join(".oaoi-processor-publish.json")
}

#[cfg(windows)]
fn publication_lock_path(libraries: &Path) -> PathBuf {
    libraries
        .parent()
        .unwrap_or(libraries)
        .join("launcher-data")
        .join("processor-publication.lock")
}

fn write_publication(journal: &Path, publication: &Publication) -> Result<(), String> {
    use crate::downloader::fs::ensure_managed_path_safe;
    let temporary = journal.with_extension("tmp");
    ensure_managed_path_safe(journal)?;
    ensure_managed_path_safe(&temporary)?;
    let bytes = serde_json::to_vec(publication).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_PUBLICATION_JOURNAL {
        return Err("处理器发布日志超过大小限制".to_string());
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("创建处理器发布日志失败: {error}"))?;
    let result = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = result
        .map_err(|error| format!("保存处理器发布日志失败: {error}"))
        .and_then(|()| atomic_publish(&temporary, journal));
    if result.is_err() {
        let _ = remove_publication_file(&temporary);
    }
    result
}

fn remove_publication_file(path: &Path) -> Result<(), String> {
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "无法清理处理器发布文件 {}: {error}",
            path.display()
        )),
    }
}

fn publication_paths(
    libraries: &Path,
    journal: &Path,
    publication: &Publication,
) -> Result<Vec<PublicationPaths>, String> {
    use crate::downloader::fs::ensure_managed_path_safe;
    if publication.id.len() != 32 || !publication.id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("处理器发布日志的事务编号无效".to_string());
    }
    let key = crate::instance::normalized_path_task_key;
    let mut occupied = BTreeSet::from([key(journal), key(&journal.with_extension("tmp"))]);
    publication
        .entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            if !super::is_sha1_digest(&entry.replacement_hash)
                || entry.original_hash.as_ref().is_some_and(|hash| {
                    !super::is_sha1_digest(hash) || hash == &entry.replacement_hash
                })
            {
                return Err("处理器发布日志的文件摘要无效".to_string());
            }
            let target = safe_library_file(libraries, &entry.relative)?;
            // 保持同卷替换，同时避免在最长 Maven 文件名上再拼接事务后缀。
            let sidecar = format!(".oaoi-processor-{}-{index}", publication.id);
            let replacement = target.with_file_name(format!("{sidecar}.new.tmp"));
            let backup = target.with_file_name(format!("{sidecar}.old.tmp"));
            for path in [&target, &replacement, &backup] {
                ensure_managed_path_safe(path)?;
                if !occupied.insert(key(path)) {
                    return Err(format!("处理器发布路径重复: {}", path.display()));
                }
            }
            Ok(PublicationPaths {
                target,
                replacement,
                backup,
            })
        })
        .collect()
}

fn publication_file_hash(
    path: &Path,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<Option<String>, String> {
    check()?;
    crate::downloader::fs::ensure_managed_path_safe(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => file_sha1_cancelable(path, check).map(Some),
        Ok(_) => Err(format!("处理器发布文件不是普通文件: {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "无法检查处理器发布文件 {}: {error}",
            path.display()
        )),
    }
}

fn settle_publication(
    journal: &Path,
    mut publication: Publication,
    paths: &[PublicationPaths],
) -> Result<Option<String>, String> {
    if publication.phase == PublicationPhase::Publishing {
        for (entry, paths) in publication.entries.iter().zip(paths).rev() {
            // 原子发布会消耗替换文件。仍有暂存的条目未发布，保留后来写入的共享库。
            crate::downloader::fs::ensure_managed_path_safe(&paths.replacement)?;
            match std::fs::symlink_metadata(&paths.replacement) {
                Ok(metadata) if metadata.is_file() => continue,
                Ok(_) => {
                    return Err(format!(
                        "处理器暂存文件无效: {}",
                        paths.replacement.display()
                    ))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
            // 取消触发的回滚要检查已发布文件和备份，直到旧状态恢复。
            let current = publication_file_hash(&paths.target, || Ok(()))?;
            if current == entry.original_hash {
                continue;
            }
            if current.as_ref() != Some(&entry.replacement_hash) {
                return Err(format!(
                    "共享库已被其他程序修改，已保留恢复文件: {}",
                    paths.target.display()
                ));
            }
            if let Some(expected) = &entry.original_hash {
                if publication_file_hash(&paths.backup, || Ok(()))?.as_ref() != Some(expected) {
                    return Err(format!(
                        "处理器备份缺失或摘要不符: {}",
                        paths.backup.display()
                    ));
                }
                atomic_publish(&paths.backup, &paths.target)?;
            } else {
                remove_publication_file(&paths.target)?;
            }
        }
        // 恢复完成后先持久化状态。清理阶段被中断时，缺少暂存不会再被误判为已发布。
        publication.phase = PublicationPhase::Settled;
        write_publication(journal, &publication)?;
    }
    let cleanup = (|| {
        remove_publication_file(&journal.with_extension("tmp"))?;
        for paths in paths {
            remove_publication_file(&paths.replacement)?;
            remove_publication_file(&paths.backup)?;
        }
        remove_publication_file(journal)
    })();
    // 只有已落盘的结算状态才允许带着清理错误继续，日志留给下次重试。
    if publication.phase == PublicationPhase::Settled {
        Ok(cleanup.err())
    } else {
        cleanup.map(|()| None)
    }
}

fn read_publication(journal: &Path) -> Result<Option<Publication>, String> {
    crate::downloader::fs::ensure_managed_path_safe(journal)?;
    let file = match std::fs::File::open(journal) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取处理器发布日志失败: {error}")),
    };
    let mut bytes = Vec::new();
    file.take(MAX_PUBLICATION_JOURNAL + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("读取处理器发布日志失败: {error}"))?;
    if bytes.len() as u64 > MAX_PUBLICATION_JOURNAL {
        return Err("处理器发布日志超过大小限制".to_string());
    }
    serde_json::from_slice(&bytes).map(Some)
        .map_err(|error| format!("处理器发布日志无法读取，已保留恢复文件: {error}"))
}

fn recover_publication_locked(
    libraries: &Path,
    journal: &Path,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<Option<String>, String> {
    check()?;
    let Some(publication) = read_publication(journal)? else {
        return Ok(remove_publication_file(&journal.with_extension("tmp")).err());
    };
    recover_loaded_publication(libraries, journal, publication, check)
}

fn recover_loaded_publication(
    libraries: &Path,
    journal: &Path,
    publication: Publication,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<Option<String>, String> {
    let paths = publication_paths(libraries, journal, &publication)?;
    if publication.phase == PublicationPhase::Settled {
        // 结算后只删事务专用暂存文件，无需等待正式库的下载锁。
        return settle_publication(journal, publication, &paths);
    }
    let _targets = lock_destinations(
        paths.iter().map(|paths| paths.target.as_path()),
        &mut check,
    )?;
    check()?;
    // 正式开始结算后继续处理全部条目，避免取消留下半套库。
    remove_publication_file(&journal.with_extension("tmp"))?;
    settle_publication(journal, publication, &paths)
}

pub(super) fn recover_publication(
    libraries: &Path,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let journal = publication_journal(libraries);
    #[cfg(windows)]
    let _process_lock = crate::transaction_lock::lock_process_file(
        &publication_lock_path(libraries),
        &mut check,
    )?;
    // Windows 的专用发布锁位于 launcher-data，只读库缓存无需创建日志目录锁。
    #[cfg(not(windows))]
    let _guard = lock_destinations([journal.as_path()], &mut check)?;
    if let Some(cleanup) = recover_publication_locked(libraries, &journal, &mut check)? {
        eprintln!("[processor] {cleanup}");
    }
    Ok(())
}

pub(super) fn recover_publication_for_launch(
    libraries: &Path,
    launch_paths: &[PathBuf],
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    check()?;
    if launch_paths.is_empty() {
        return Ok(());
    }
    let journal = publication_journal(libraries);
    let key = crate::instance::normalized_path_task_key;
    let launch_keys: BTreeSet<_> = launch_paths.iter().map(|path| key(path)).collect();
    let pending_for_launch = |check: &mut dyn FnMut() -> Result<(), String>| {
        let Some(publication) = read_publication(&journal)? else {
            return Ok(None);
        };
        if publication.phase == PublicationPhase::Settled {
            return Ok(None);
        }
        for entry in &publication.entries {
            check()?;
            // 无法验证事务目标时不能确认无关，保留原日志并报错。
            let relative = safe_maven_path(&entry.relative.to_string_lossy())?;
            if launch_keys.contains(&key(&libraries.join(relative))) {
                return Ok::<_, String>(Some(publication));
            }
        }
        Ok(None)
    };
    // 只有可能碰到本次启动库的事务才需要等待跨进程发布锁。
    if pending_for_launch(&mut check)?.is_none() {
        return Ok(());
    }
    #[cfg(windows)]
    let _process_lock = crate::transaction_lock::lock_process_file(
        &publication_lock_path(libraries), &mut check,
    )?;
    #[cfg(not(windows))]
    let _guard = lock_destinations([journal.as_path()], &mut check)?;
    // 等锁时事务可能已提交、回滚或被下一次安装替换。
    if let Some(publication) = pending_for_launch(&mut check)? {
        if let Some(cleanup) = recover_loaded_publication(libraries, &journal, publication, &mut check)? {
            eprintln!("[processor] {cleanup}");
        }
    }
    Ok(())
}

fn publish_libraries(
    staged: &Path,
    libraries: &Path,
    originals: &BTreeMap<PathBuf, String>,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let journal = publication_journal(libraries);
    // 恢复和发布先取得同一跨进程锁，再申请具体的下载目标锁。
    #[cfg(windows)]
    let _process_lock =
        crate::transaction_lock::lock_process_file(&publication_lock_path(libraries), &mut check)?;
    #[cfg(not(windows))]
    let _journal_lock = lock_destinations([journal.as_path()], &mut check)?;
    if let Some(cleanup) = recover_publication_locked(libraries, &journal, &mut check)? {
        return Err(format!(
            "上次处理器事务仍有暂存待清理，请稍后重试安装: {cleanup}"
        ));
    }
    let mut publication = Publication {
        id: format!("{:032x}", rand::random::<u128>()),
        phase: PublicationPhase::Preparing,
        entries: Vec::new(),
    };
    for relative in list_library_files(staged)? {
        check()?;
        let source = staged.join(&relative);
        let staged_hash = file_sha1_cancelable(&source, &mut check)?;
        if originals.get(&relative) == Some(&staged_hash) {
            continue;
        }
        publication.entries.push(PublicationEntry {
            original_hash: originals.get(&relative).cloned(),
            replacement_hash: staged_hash,
            relative,
        });
    }
    if publication.entries.is_empty() {
        return check();
    }
    crate::downloader::fs::prepare_parent(&journal)?;
    let paths = publication_paths(libraries, &journal, &publication)?;

    // 下载器和处理器共享目标锁，直到整批库完成提交或回滚。
    let _targets = lock_destinations(paths.iter().map(|paths| paths.target.as_path()), &mut check)?;
    write_publication(&journal, &publication)?;
    let result = (|| {
        for (entry, paths) in publication.entries.iter().zip(&paths) {
            check()?;
            // 并行下载若已替换同名库，不能用处理器输入的旧快照覆盖它。
            if publication_file_hash(&paths.target, &mut check)? != entry.original_hash {
                return Err(format!(
                    "共享库在处理期间发生变化，请重试安装: {}",
                    paths.target.display()
                ));
            }
            crate::downloader::fs::prepare_parent(&paths.replacement)?;
            super::vanilla::copy_to_new_file(
                &staged.join(&entry.relative),
                &paths.replacement,
                &mut check,
            )?;
            if entry.original_hash.is_some() {
                super::vanilla::copy_to_new_file(&paths.target, &paths.backup, &mut check)?;
            }
        }
        check()?;
        publication.phase = PublicationPhase::Publishing;
        write_publication(&journal, &publication)?;
        for (entry, paths) in publication.entries.iter().zip(&paths) {
            check()?;
            if publication_file_hash(&paths.target, &mut check)? != entry.original_hash {
                return Err(format!(
                    "共享库在发布前发生变化，请重试安装: {}",
                    paths.target.display()
                ));
            }
            atomic_publish(&paths.replacement, &paths.target)?;
        }
        check()?;
        publication.phase = PublicationPhase::Settled;
        if let Err(error) = write_publication(&journal, &publication) {
            publication.phase = PublicationPhase::Publishing;
            return Err(error);
        }
        Ok(())
    })();
    match (result, settle_publication(&journal, publication, &paths)) {
        (result, Ok(None)) => result,
        (result, Ok(Some(cleanup))) => {
            eprintln!("[processor] {cleanup}");
            result
        }
        (Err(error), Err(recovery)) => Err(format!("{error}，恢复共享库失败: {recovery}")),
        (Ok(()), Err(recovery)) => Err(recovery),
    }
}

#[cfg(windows)]
fn atomic_publish(replacement: &Path, target: &Path) -> Result<(), String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, target: *const u16, flags: u32) -> i32;
    }
    let replacement = crate::windows_paths::extended_path_wide(replacement)
        .map_err(|e| format!("解析依赖库临时路径失败: {}", e))?;
    let target = crate::windows_paths::extended_path_wide(target)
        .map_err(|e| format!("解析依赖库目标路径失败: {}", e))?;
    // 替换文件始终提前复制到目标同目录，保持同卷原子替换且不出现缺库窗口。
    if unsafe { MoveFileExW(replacement.as_ptr(), target.as_ptr(), 0x1 | 0x8) } == 0 {
        Err(std::io::Error::last_os_error().to_string())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn atomic_publish(replacement: &Path, target: &Path) -> Result<(), String> {
    std::fs::rename(replacement, target).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn 中文长路径生成库可以发布替换且失败时保留原库() {
        let directory = crate::windows_paths::test_support::LongPathDirectory::new("processor");
        let replacement = directory.path.join("处理器输出.tmp");
        let target = directory.path.join("生成的依赖库.jar");
        for content in [b"original".as_slice(), b"replacement".as_slice()] {
            std::fs::write(&replacement, content).unwrap();
            super::atomic_publish(&replacement, &target).unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), content);
            assert!(!replacement.exists());
        }
        assert!(super::atomic_publish(&replacement, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"replacement");
        assert_eq!(std::fs::read_dir(&directory.path).unwrap().count(), 1);
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn 无关的共享库事务不拦启动但实际依赖的回滚错误仍须处理() {
        let fixture = TestRoot::new();
        let target = fixture.file("libraries/other.jar", b"modified");
        let launch_library = fixture.file("libraries/current.jar", b"current");
        let libraries = fixture.0.join("libraries");
        let journal = publication_journal(&libraries);
        let digest = |bytes: &[u8]| sha1_smol::Sha1::from(bytes).digest().to_string();
        write_publication(&journal, &Publication {
            id: format!("{:032x}", rand::random::<u128>()),
            phase: PublicationPhase::Publishing,
            entries: vec![PublicationEntry {
                relative: PathBuf::from("other.jar"),
                original_hash: Some(digest(b"old")),
                replacement_hash: digest(b"new"),
            }],
        }).unwrap();
        recover_publication_for_launch(&libraries, &[launch_library], || Ok(())).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"modified");
        assert!(journal.exists());
        assert!(recover_publication_for_launch(&libraries, &[target], || Ok(()))
            .unwrap_err().contains("共享库已被其他程序修改"));
        assert!(journal.exists());
    }

    struct TestRoot(PathBuf);
    impl TestRoot {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("oaoi-processor-{:032x}", rand::random::<u128>()));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn file(&self, relative: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            path
        }
    }
    impl Drop for TestRoot {
        fn drop(&mut self) {
            let root = self.0.canonicalize().unwrap();
            let temp = std::env::temp_dir().canonicalize().unwrap();
            assert_eq!(root.parent(), Some(temp.as_path()));
            std::fs::remove_dir_all(root).unwrap();
        }
    }
    fn snapshot(root: &Path) -> BTreeMap<PathBuf, String> {
        list_library_files(root)
            .unwrap()
            .into_iter()
            .map(|relative| {
                let hash = file_sha1(&root.join(&relative)).unwrap();
                (relative, hash)
            })
            .collect()
    }

    #[test]
    fn 生成库按声明校验且拒绝同长度损坏文件() {
        let root = TestRoot::new();
        let relative = "test/client/1/client-1.jar";
        let output = root.file(&format!("libraries/{}", relative), b"valid-client");
        let staged = root.file(&format!("stage/{}", relative), b"valid-client");
        let libraries = [json!({"name":"test:client:1", "downloads":{"artifact":{
            "path":relative, "sha1":file_sha1(&output).unwrap(), "size":12
        }}})];
        let data = std::collections::HashMap::new();
        // 生成产物有独立校验依据，下载缓存仍不能仅凭文件存在就通过。
        assert!(!super::super::existing_file_ok(&output, None, None));
        for (file, directory) in [
            (&output, root.0.join("libraries")),
            (&staged, root.0.join("stage")),
        ] {
            assert!(generated_library_ok(
                file,
                "test:client:1",
                &libraries,
                &[],
                &data,
                &directory,
                &root.0,
                &AtomicBool::new(false),
            )
            .unwrap());
        }
        std::fs::write(&staged, b"wrong-client").unwrap();
        assert!(!generated_library_ok(
            &staged,
            "test:client:1",
            &libraries,
            &[],
            &data,
            &root.0.join("stage"),
            &root.0,
            &AtomicBool::new(false),
        )
        .unwrap());
    }

    #[test]
    fn 生成库缺少声明时只接受同路径的有效输出哈希() {
        let root = TestRoot::new();
        let output = root.file("libraries/test/client/1/client-1.jar", b"valid-client");
        let other = root.file("libraries/test/other/1/other-1.jar", b"valid-client");
        let libraries = root.0.join("libraries");
        let profile = json!({"data":{
            "CLIENT":{"client":"[test:client:1]"},
            "CLIENT_SHA1":{"client":format!("'{}'", file_sha1(&output).unwrap())}
        }});
        let data = build_data_map(
            &profile,
            &libraries,
            &root.0.join("client.jar"),
            &root.0.join("installer.jar"),
            &root.0,
            "1.21.1",
        );
        let declared = json!({"outputs":{"{CLIENT}":"{CLIENT_SHA1}"}});
        let unrelated = json!({"outputs":{other.to_string_lossy():file_sha1(&other).unwrap()}});
        let all_libraries = [json!({"name":"test:client:1"})];
        let check = |processors: &[&serde_json::Value], declarations: &[serde_json::Value]| {
            generated_library_ok(
                &output,
                "test:client:1",
                declarations,
                processors,
                &data,
                &libraries,
                &root.0,
                &AtomicBool::new(false),
            )
            .unwrap()
        };
        assert!(check(&[&declared], &all_libraries));
        assert!(!check(&[&unrelated], &all_libraries));
        assert!(!check(&[], &all_libraries));
        let wrong_size = [json!({"name":"test:client:1", "size":3})];
        assert!(!check(&[&declared], &wrong_size));
        std::fs::write(&output, b"wrong-client").unwrap();
        assert!(!check(&[&declared], &all_libraries));
        std::fs::remove_file(&output).unwrap();
        assert!(!check(&[&declared], &all_libraries));
    }

    #[test]
    fn 校验通过的生成库允许整条处理器链复用() {
        let root = TestRoot::new();
        let libraries = root.0.join("libraries");
        let output = root.file("libraries/test/client/1/client-1.jar", b"valid-client");
        let client = root.file("versions/example/example.jar", b"minecraft-client");
        let instance = client.parent().unwrap();
        let extracted = root.0.join("extracted");
        std::fs::create_dir(&extracted).unwrap();
        let hash = file_sha1(&output).unwrap();
        let profile = json!({"processors":[{
            "jar":"test:processor:1",
            "outputs":{"[test:client:1]":hash}
        }]});
        let all_libraries = [json!({"name":"test:client:1", "downloads":{"artifact":{
            "path":"test/client/1/client-1.jar", "sha1":hash, "size":12
        }}})];
        let reused = std::cell::Cell::new(false);
        let (client_ready, client_status) = std::sync::mpsc::channel();
        client_ready.send(Ok(())).unwrap();
        run_client_processors(
            &profile,
            &all_libraries,
            &libraries,
            &client,
            &root.0.join("installer.jar"),
            &extracted,
            instance,
            "1.21.1",
            |_| panic!("复用输出时不应查找 Java"),
            "processor-generated-cache-regression",
            "Forge",
            &mut vec![("test:client:1".to_string(), output)],
            &client_status,
            |current, total, cache_hit| {
                assert_eq!((current, total), (1, 1));
                reused.set(cache_hit);
            },
        )
        .unwrap();
        assert!(reused.get());
    }

    #[test]
    fn 只有大小的处理器库逐条校验归档而普通输出仍按大小复用() {
        let root = TestRoot::new();
        let path = root.file("libraries/client.jar", b"");
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        archive.start_file("contents", zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
        archive.write_all(b"library contents").unwrap();
        drop(archive.finish().unwrap());
        let mut bytes = std::fs::read(&path).unwrap();
        let size = Some(bytes.len() as u64);
        let cancel = AtomicBool::new(false);
        assert!(processor_output_valid(&path, None, size, &cancel).unwrap());
        let offset = bytes.windows(16).position(|chunk| chunk == b"library contents").unwrap();
        bytes[offset] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        assert!(!processor_output_valid(&path, None, size, &cancel).unwrap());
        let data = root.file("libraries/output.bin", &bytes);
        assert!(processor_output_valid(&data, None, size, &cancel).unwrap());
    }

    #[test]
    fn 仅在整条客户端链均有完整有效输出时复用() {
        let root = TestRoot::new();
        let output = root.file("libraries/example/client.jar", b"valid-client");
        let processor = json!({"outputs": {output.to_string_lossy(): file_sha1(&output).unwrap()}});
        let data = std::collections::HashMap::new();
        let libraries = root.0.join("libraries");
        assert!(can_reuse_processors(
            &[&processor],
            &data,
            &libraries,
            &root.0,
            "Forge",
            &AtomicBool::new(false),
        ));
        for unknown in [json!({}), json!({"outputs": {}}), json!({"outputs": null})] {
            assert!(!can_reuse_processors(
                &[&processor, &unknown],
                &data,
                &libraries,
                &root.0,
                "Forge",
                &AtomicBool::new(false),
            ));
        }
        std::fs::write(output, b"truncated").unwrap();
        assert!(!can_reuse_processors(
            &[&processor],
            &data,
            &libraries,
            &root.0,
            "Forge",
            &AtomicBool::new(false),
        ));
        let profile = json!({"processors": [{"sides":["server"]}, {"sides":["client"]}, {}]});
        assert_eq!(client_processors(&profile).len(), 2);
    }

    #[test]
    fn 暂存引用覆盖链输入且排除无关共享库() {
        let root = TestRoot::new();
        let libraries = root.0.join("libraries");
        let profile = json!({
            "data": {"INPUT": {"client":"[test:input:1]"}},
            "processors": [{"jar":"test:processor:1", "classpath":["test:dependency:1"],
                "args":["[test:argument:1]"], "outputs":{"[test:output:1]":"'0123456789012345678901234567890123456789'"}}]
        });
        let data = build_data_map(
            &profile,
            &libraries,
            &root.0.join("client.jar"),
            &root.0.join("installer.jar"),
            &root.0,
            "1.20.1",
        );
        let paths = referenced_libraries(
            &profile,
            &[json!({"name":"test:library:1"})],
            &libraries,
            &data,
        )
        .unwrap();
        for name in [
            "input",
            "processor",
            "dependency",
            "argument",
            "output",
            "library",
        ] {
            assert!(paths.contains(&PathBuf::from(format!("test/{}/1/{}-1.jar", name, name))));
        }
        assert_eq!(paths.len(), 6);
    }

    #[test]
    fn 处理器参数与库副本隔离且取消前旧内容保持完整() {
        let root = TestRoot::new();
        let source = root.file(
            "libraries/test/input/1/input-1.jar",
            b"existing-instance-input",
        );
        let extracted = root.0.join("extracted");
        std::fs::create_dir(&extracted).unwrap();
        let stage = ProcessorStage::new(&extracted).unwrap();
        let libraries = stage.root.join("libraries");
        let relative = Path::new("test/input/1/input-1.jar");
        copy_file(&source, &libraries.join(relative), || Ok(())).unwrap();
        let originals = snapshot(&libraries);
        let profile = json!({"data":{"INPUT":{"client":"[test:input:1]"}}});
        let data = build_data_map(
            &profile,
            &libraries,
            &stage.root.join("client.jar"),
            &root.0.join("installer.jar"),
            &extracted,
            "1.20.1",
        );
        assert_eq!(Path::new(&data["ROOT"]), stage.root);
        assert_eq!(Path::new(&data["LIBRARY_DIR"]), libraries);
        assert_eq!(
            PathBuf::from(resolve_data_arg("{INPUT}", &data, &libraries)),
            libraries.join(relative)
        );
        std::fs::write(libraries.join(relative), b"half-written-processor-output").unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"existing-instance-input");
        let result = publish_libraries(&libraries, &root.0.join("libraries"), &originals, || {
            Err("用户取消安装".to_string())
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&source).unwrap(), b"existing-instance-input");
        let escaped = json!({"outputs": {source.to_string_lossy(): "bad-hash"}});
        assert!(
            validate_output_locations(&escaped, &data, &libraries, &stage.root, &extracted)
                .is_err()
        );
    }

    #[cfg(windows)]
    #[test]
    fn 处理器读取共享依赖无需源目录的下载写锁() {
        let root = TestRoot::new();
        let library = root.file("libraries/example/processor/1/processor-1.jar", b"unused");
        let client = root.file("versions/sample/client.jar", b"fixture");
        let installer = root.file("installer.jar", b"fixture");
        let instance = client.parent().unwrap().to_path_buf();
        let extracted = root.0.join("unpacked");
        std::fs::create_dir(&extracted).unwrap();
        let libraries = root.0.join("libraries");
        let guard = lock_destinations([library.as_path()], || Ok(())).unwrap();
        let (ready, client_status) = std::sync::mpsc::channel();
        ready.send(Ok(())).unwrap();
        let (sent, result) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let profile = json!({"processors": [{"jar": "example:processor:1"}]});
            // 测试 JAR 没有 Main-Class，成功复制后即停止，无需启动真实 Java。
            let outcome = run_client_processors(
                &profile, &[], &libraries, &client, &installer, &extracted, &instance,
                "1.7.10", |_| Ok("unused-java".to_string()), "readonly-processor-fixture",
                "Forge", &mut Vec::new(), &client_status, |_, _, _| {},
            );
            sent.send(outcome).ok();
        });
        let before_unlock = result.recv_timeout(std::time::Duration::from_secs(3));
        drop(guard);
        worker.join().unwrap();
        let error = before_unlock.expect("复制输入无需取得源写锁").unwrap_err();
        assert!(error.contains("缺少 Main-Class"), "{error}");
    }

    #[test]
    fn 处理器输入复制和摘要逐块响应取消() {
        let root = TestRoot::new();
        let contents = vec![42; 192 * 1024];
        let source = root.file("libraries/input.jar", &contents);
        let target = root.0.join("stage/input.jar");
        let mut checks = 0;
        let mut check = || {
            checks += 1;
            if checks > 2 {
                Err("用户取消安装".to_string())
            } else {
                Ok(())
            }
        };
        assert_eq!(
            copy_file(&source, &target, &mut check).unwrap_err(),
            "用户取消安装"
        );
        assert!(!target.exists());
        assert_eq!(std::fs::read(&source).unwrap(), contents);

        copy_file(&source, &target, || Ok(())).unwrap();
        let mut checks = 0;
        let result = file_sha1_cancelable(&target, || {
            checks += 1;
            if checks > 2 {
                Err("用户取消安装".to_string())
            } else {
                Ok(())
            }
        });
        assert_eq!(result.unwrap_err(), "用户取消安装");
        assert_eq!(std::fs::read(&target).unwrap(), contents);
    }

    #[test]
    fn 发布中取消会恢复已经替换的库并删除同目录临时文件() {
        let root = TestRoot::new();
        let original_a = root.file("libraries/a.jar", b"old-a");
        let original_b = root.file("libraries/b.jar", b"old-b");
        let libraries = root.0.join("libraries");
        let originals = snapshot(&libraries);
        root.file("stage/a.jar", b"new-a");
        root.file("stage/b.jar", b"new-b");
        let result = publish_libraries(&root.0.join("stage"), &libraries, &originals, || {
            if std::fs::read(&original_a).unwrap() == b"new-a" {
                Err("用户取消安装".to_string())
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(original_a).unwrap(), b"old-a");
        assert_eq!(std::fs::read(original_b).unwrap(), b"old-b");
        assert_eq!(snapshot(&libraries), originals);
    }

    #[test]
    fn 原子发布失败会恢复前面成功替换的库() {
        let root = TestRoot::new();
        let original_a = root.file("libraries/a.jar", b"old-a");
        root.file("libraries/b.jar", b"old-b");
        let libraries = root.0.join("libraries");
        let originals = snapshot(&libraries);
        root.file("stage/a.jar", b"new-a");
        root.file("stage/b.jar", b"new-b");
        let result = publish_libraries(&root.0.join("stage"), &libraries, &originals, || {
            if std::fs::read(&original_a).unwrap() == b"new-a" {
                for entry in std::fs::read_dir(&libraries).unwrap() {
                    let path = entry.unwrap().path();
                    if path.extension().is_some_and(|ext| ext == "tmp")
                        && std::fs::read(&path).unwrap() == b"new-b"
                    {
                        std::fs::remove_file(path).unwrap();
                    }
                }
            }
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(snapshot(&libraries), originals);
    }

    #[test]
    fn 未声明输出照常发布但不会覆盖未改动的并行下载输入() {
        let root = TestRoot::new();
        root.file("libraries/input.jar", b"input-snapshot");
        root.file("libraries/output.jar", b"old-output");
        let libraries = root.0.join("libraries");
        let originals = snapshot(&libraries);
        root.file("stage/input.jar", b"input-snapshot");
        root.file("stage/output.jar", b"new-output");
        root.file("stage/new.jar", b"new-undeclared-output");
        root.file("libraries/input.jar", b"parallel-download-result");
        publish_libraries(&root.0.join("stage"), &libraries, &originals, || Ok(())).unwrap();
        assert_eq!(
            std::fs::read(libraries.join("input.jar")).unwrap(),
            b"parallel-download-result"
        );
        assert_eq!(
            std::fs::read(libraries.join("output.jar")).unwrap(),
            b"new-output"
        );
        assert_eq!(
            std::fs::read(libraries.join("new.jar")).unwrap(),
            b"new-undeclared-output"
        );
        assert_eq!(list_library_files(&libraries).unwrap().len(), 3);
    }

    #[test]
    fn 共享输出在发布前变化会拒绝提交并回滚前序产物() {
        let root = TestRoot::new();
        let original_a = root.file("libraries/a.jar", b"old-a");
        root.file("libraries/b.jar", b"old-b");
        let libraries = root.0.join("libraries");
        let originals = snapshot(&libraries);
        root.file("stage/a.jar", b"new-a");
        root.file("stage/b.jar", b"new-b");
        let result = publish_libraries(&root.0.join("stage"), &libraries, &originals, || {
            if std::fs::read(&original_a).unwrap() == b"new-a" {
                std::fs::write(libraries.join("b.jar"), b"parallel-result").unwrap();
            }
            Ok(())
        });
        assert!(result.unwrap_err().contains("发布前发生变化"));
        assert_eq!(std::fs::read(libraries.join("a.jar")).unwrap(), b"old-a");
        assert_eq!(
            std::fs::read(libraries.join("b.jar")).unwrap(),
            b"parallel-result"
        );
        assert_eq!(list_library_files(&libraries).unwrap().len(), 2);
    }

    #[test]
    fn 准备阶段复制中取消保留正式库并清理暂存() {
        let root = TestRoot::new();
        let target = root.file("libraries/a.jar", b"old-a");
        let libraries = root.0.join("libraries");
        let originals = snapshot(&libraries);
        root.file("stage/a.jar", &vec![b'a'; 192 * 1024]);
        let mut partial_copy = false;
        let result = publish_libraries(&root.0.join("stage"), &libraries, &originals, || {
            partial_copy = std::fs::read_dir(&libraries).unwrap().any(|entry| {
                let entry = entry.unwrap();
                entry.file_name().to_string_lossy().ends_with(".new.tmp")
                    && std::fs::File::open(entry.path())
                        .unwrap()
                        .metadata()
                        .unwrap()
                        .len()
                        == 64 * 1024
            });
            if partial_copy {
                Err("用户取消安装".to_string())
            } else {
                Ok(())
            }
        });
        assert!(partial_copy);
        assert_eq!(result.unwrap_err(), "用户取消安装");
        assert_eq!(std::fs::read(target).unwrap(), b"old-a");
        assert_eq!(snapshot(&libraries), originals);
    }

    #[cfg(windows)]
    #[test]
    fn 已结算备份被占用只阻止下一次发布() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = TestRoot::new();
        let target = root.file("libraries/a.jar", b"committed-a");
        let libraries = root.0.join("libraries");
        let originals = snapshot(&libraries);
        root.file("stage/a.jar", b"new-a");
        let journal = publication_journal(&libraries);
        let publication = Publication {
            id: format!("{:032x}", rand::random::<u128>()),
            phase: PublicationPhase::Settled,
            entries: vec![PublicationEntry {
                relative: PathBuf::from("a.jar"),
                original_hash: Some(sha1_smol::Sha1::from(b"old-a").digest().to_string()),
                replacement_hash: file_sha1(&target).unwrap(),
            }],
        };
        let paths = publication_paths(&libraries, &journal, &publication).unwrap();
        std::fs::write(&paths[0].backup, b"old-a").unwrap();
        write_publication(&journal, &publication).unwrap();
        let occupied = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&paths[0].backup)
            .unwrap();

        recover_publication(&libraries, || Ok(())).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"committed-a");
        assert!(journal.exists());
        assert!(
            publish_libraries(&root.0.join("stage"), &libraries, &originals, || Ok(()))
                .unwrap_err()
                .contains("暂存待清理")
        );

        drop(occupied);
        publish_libraries(&root.0.join("stage"), &libraries, &originals, || Ok(())).unwrap();
        assert_eq!(std::fs::read(target).unwrap(), b"new-a");
        assert!(!journal.exists());
        assert!(!paths[0].backup.exists());
    }

    #[test]
    fn 重开后回滚未提交发布并保留已提交库() {
        let digest = |bytes: &[u8]| sha1_smol::Sha1::from(bytes).digest().to_string();
        for (phase, expected) in [
            (PublicationPhase::Publishing, b"old-a".as_slice()),
            (PublicationPhase::Settled, b"new-a".as_slice()),
        ] {
            let fixture = TestRoot::new();
            let target = fixture.file("libraries/a.jar", b"old-a");
            let libraries = fixture.0.join("libraries");
            let journal = publication_journal(&libraries);
            let publication = Publication {
                id: format!("{:032x}", rand::random::<u128>()),
                phase,
                entries: vec![PublicationEntry {
                    relative: PathBuf::from("a.jar"),
                    original_hash: Some(digest(b"old-a")),
                    replacement_hash: digest(b"new-a"),
                }],
            };
            let paths = publication_paths(&libraries, &journal, &publication).unwrap();
            let sidecars = &paths[0];
            std::fs::write(&sidecars.backup, b"old-a").unwrap();
            std::fs::write(&sidecars.replacement, b"new-a").unwrap();
            write_publication(&journal, &publication).unwrap();
            atomic_publish(&sidecars.replacement, &target).unwrap();

            recover_publication(&libraries, || Ok(())).unwrap();
            assert_eq!(std::fs::read(target).unwrap(), expected);
            assert!(!journal.exists());
            assert!(!sidecars.backup.exists());
            assert!(!sidecars.replacement.exists());
            recover_publication(&libraries, || Ok(())).unwrap();
        }
    }
}
