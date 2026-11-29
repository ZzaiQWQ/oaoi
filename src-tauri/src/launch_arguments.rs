use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const WINDOWS_COMMAND_LIMIT: usize = 32_767;
const CLASSPATH_BOOTSTRAP_MAIN: &str = "org.oaoi.launch.ClasspathBootstrap";
const CLASSPATH_BOOTSTRAP_ENTRY: &str = "org/oaoi/launch/ClasspathBootstrap.class";
const CLASSPATH_BOOTSTRAP_BYTES: &[u8] =
    include_bytes!("../launch-bootstrap/ClasspathBootstrap.class");

pub(crate) struct PreparedLaunchArguments {
    pub(crate) args: Vec<String>,
    // 游戏退出前，类加载器可能仍需访问类路径清单 JAR。
    _files: Option<TemporaryLaunchFiles>,
}

struct TemporaryLaunchFiles {
    directory: PathBuf,
    files: Vec<PathBuf>,
}

impl TemporaryLaunchFiles {
    fn create(parent: &Path) -> Result<Self, String> {
        crate::downloader::fs::ensure_managed_path_safe(parent)?;
        for _ in 0..16 {
            let directory = parent.join(format!(
                ".oaoi-launch-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            match std::fs::create_dir(&directory) {
                Ok(()) => {
                    crate::downloader::fs::ensure_managed_path_safe(&directory)?;
                    return Ok(Self {
                        directory,
                        files: Vec::new(),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("创建启动参数临时目录失败: {}", error)),
            }
        }
        Err("无法创建独立的启动参数临时目录".to_string())
    }

    fn create_file(&mut self, name: &str) -> Result<(File, String), String> {
        let path = self.directory.join(name);
        crate::downloader::fs::ensure_managed_path_safe(&path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| format!("创建启动参数临时文件失败: {}", error))?;
        self.files.push(path);
        // 使用相对 ASCII 名称，避免 @文件路径本身受 Windows ANSI 编码限制。
        let relative = format!(
            "{}/{}",
            self.directory.file_name().unwrap().to_string_lossy(),
            name
        );
        Ok((file, relative))
    }
}

impl Drop for TemporaryLaunchFiles {
    fn drop(&mut self) {
        // 只删除本次创建的文件；目录被替换成链接时不沿链接清理。
        if crate::downloader::fs::ensure_managed_path_safe(&self.directory).is_err() {
            return;
        }
        for file in &self.files {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir(&self.directory);
    }
}

fn is_launch_argument_file(name: &str) -> bool {
    matches!(
        name,
        "classpath.jar" | "classpath.txt" | "legacy-classpath.txt"
    ) || name
        .strip_prefix("classpath-")
        .and_then(|name| name.strip_suffix(".args"))
        .is_some_and(|index| index.parse::<usize>().is_ok())
}

pub(super) fn clean_stale_launch_files(instance: &Path) {
    use crate::downloader::fs::ensure_managed_path_safe;
    if ensure_managed_path_safe(instance).is_err() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(instance) else {
        return;
    };
    // 调用方持有运行登记及实例锁，只处理启动器生成的目录和已知文件。
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, nonce)) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".oaoi-launch-"))
            .and_then(|name| name.split_once('-'))
        else {
            continue;
        };
        if pid.parse::<u32>().ok().is_none_or(|pid| pid == 0)
            || nonce.len() != 16
            || !nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            continue;
        }
        let dir = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || ensure_managed_path_safe(&dir).is_err()
        {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        let files = files
            .map(|file| {
                let file = file.ok()?;
                let path = file.path();
                (file
                    .file_name()
                    .to_str()
                    .is_some_and(is_launch_argument_file)
                    && file.file_type().is_ok_and(|kind| kind.is_file())
                    && ensure_managed_path_safe(&path).is_ok())
                .then_some(path)
            })
            .collect::<Option<Vec<_>>>();
        if let Some(files) = files {
            for path in files {
                let _ = std::fs::remove_file(path);
            }
            let _ = std::fs::remove_dir(dir);
        }
    }
}

fn quoted_windows_argument_len(argument: &str) -> usize {
    let quoted = argument.is_empty() || argument.contains([' ', '\t']);
    let mut length = usize::from(quoted) * 2;
    let mut backslashes = 0;
    for unit in argument.encode_utf16() {
        match unit {
            0x5c => backslashes += 1,
            0x22 => {
                length += backslashes * 2 + 2;
                backslashes = 0;
            }
            _ => {
                length += backslashes + 1;
                backslashes = 0;
            }
        }
    }
    length + backslashes * if quoted { 2 } else { 1 }
}

fn windows_command_len(executable: &str, args: &[String]) -> usize {
    // Rust 的 Windows Command 总是给可执行文件加引号，限制还包括末尾 NUL。
    executable.encode_utf16().count()
        + 3
        + args
            .iter()
            .map(|argument| 1 + quoted_windows_argument_len(argument))
            .sum::<usize>()
}

pub(crate) fn prepare_launch_arguments(
    executable: &str,
    args: &[String],
    classpath_index: usize,
    derived_classpath_indices: &[usize],
    working_directory: &Path,
) -> Result<PreparedLaunchArguments, String> {
    prepare_with_classpath_arguments(
        executable,
        args,
        classpath_index,
        derived_classpath_indices,
        working_directory,
        || crate::java_detect::probe_java_major(Path::new(executable)),
    )
}

#[cfg(test)]
fn prepare_with_java_major(
    executable: &str,
    args: &[String],
    classpath_index: usize,
    working_directory: &Path,
    java_major: impl FnOnce() -> Option<u32>,
) -> Result<PreparedLaunchArguments, String> {
    prepare_with_classpath_arguments(
        executable,
        args,
        classpath_index,
        &[],
        working_directory,
        java_major,
    )
}

fn prepare_with_classpath_arguments(
    executable: &str,
    args: &[String],
    classpath_index: usize,
    derived_classpath_indices: &[usize],
    working_directory: &Path,
    java_major: impl FnOnce() -> Option<u32>,
) -> Result<PreparedLaunchArguments, String> {
    if windows_command_len(executable, args) <= WINDOWS_COMMAND_LIMIT {
        return Ok(PreparedLaunchArguments {
            args: args.to_vec(),
            _files: None,
        });
    }
    let classpath = args
        .get(classpath_index)
        .filter(|_| classpath_index > 0 && args[classpath_index - 1] == "-cp")
        .ok_or("启动类路径参数缺失，无法缩短 Windows 启动命令")?;
    let can_use_argfile = java_major().is_some_and(|major| major >= 9)
        && !args[..classpath_index]
            .iter()
            .any(|arg| arg == "--disable-@files" || arg.starts_with('@'));
    let mut groups = Vec::new();
    for &index in derived_classpath_indices {
        if index >= classpath_index - 1 {
            return Err("启动类路径派生参数不匹配".to_string());
        }
        groups.push((index, index + 1));
    }
    groups.sort_unstable();
    groups.dedup();
    groups.push((classpath_index - 1, classpath_index + 1));
    // 落盘内容仅包含生成的类路径，凭据和自定义参数留在命令行。
    let encoded_groups = can_use_argfile
        .then(|| {
            groups
                .iter()
                .map(|&(start, end)| {
                    args[start..end]
                        .iter()
                        .map(|argument| encode_windows_ansi(argument))
                        .collect::<Option<Vec<_>>>()
                })
                .collect::<Option<Vec<_>>>()
        })
        .flatten();
    let mut files = TemporaryLaunchFiles::create(working_directory)?;
    let mut shortened = args.to_vec();
    if let Some(encoded_groups) = encoded_groups {
        // 原位替换各组，保留重复 JVM 属性的覆盖顺序和用户参数的位置。
        for (index, (&(start, end), arguments)) in
            groups.iter().zip(encoded_groups).enumerate().rev()
        {
            let (mut file, relative) = files.create_file(&format!("classpath-{index}.args"))?;
            let content: Vec<u8> = arguments
                .iter()
                .flat_map(|argument| quote_argfile_bytes(argument))
                .collect();
            file.write_all(&content)
                .map_err(|error| format!("写入启动参数文件失败: {}", error))?;
            shortened.splice(start..end, [format!("@{relative}")]);
        }
    } else {
        let main_class_index = classpath_index + 1;
        let needs_bootstrap = args.get(main_class_index).is_some_and(|main| {
            is_knot_main_class(main) || main == "net.minecraft.launchwrapper.Launch"
        });
        let manifest = classpath_manifest(classpath)?;
        let (file, relative) = files.create_file("classpath.jar")?;
        let mut archive = zip::ZipWriter::new(file);
        archive
            .start_file(
                "META-INF/MANIFEST.MF",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .map_err(|error| format!("创建启动类路径清单失败: {}", error))?;
        archive
            .write_all(&manifest)
            .map_err(|error| format!("写入启动类路径清单失败: {}", error))?;
        if needs_bootstrap {
            archive
                .start_file(
                    CLASSPATH_BOOTSTRAP_ENTRY,
                    zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Stored),
                )
                .map_err(|error| format!("创建类路径引导失败: {}", error))?;
            archive
                .write_all(CLASSPATH_BOOTSTRAP_BYTES)
                .map_err(|error| format!("写入类路径引导失败: {}", error))?;
        }
        archive
            .finish()
            .map_err(|error| format!("完成启动类路径清单失败: {}", error))?;
        shortened[classpath_index] = relative;
        if needs_bootstrap {
            // Knot 和旧 Forge 会自行枚举类路径，引导保留原始 JAR 列表。
            let (mut file, relative) = files.create_file("classpath.txt")?;
            file.write_all(classpath.as_bytes())
                .map_err(|error| format!("写入完整启动类路径失败: {}", error))?;
            shortened.splice(
                main_class_index..main_class_index + 1,
                [
                    CLASSPATH_BOOTSTRAP_MAIN.to_string(),
                    relative,
                    args[main_class_index].clone(),
                ],
            );
        } else if args.get(main_class_index).map(String::as_str)
            == Some("cpw.mods.bootstraplauncher.BootstrapLauncher")
        {
            let jvm_args = &args[..classpath_index - 1];
            let explicit_file = jvm_args.iter().any(|argument| {
                argument == "-DlegacyClassPath.file"
                    || argument.starts_with("-DlegacyClassPath.file=")
            });
            let last_direct = jvm_args.iter().rposition(|argument| {
                argument == "-DlegacyClassPath" || argument.starts_with("-DlegacyClassPath=")
            });
            if jvm_args.iter().any(|argument| argument.starts_with('@')) {
                if !explicit_file && last_direct.is_none() {
                    return Err("自定义 JVM 参数文件可能改变 Forge 类路径，无法安全缩短，请缩短游戏目录或调整自定义参数文件".to_string());
                }
            } else {
                let legacy_paths = if explicit_file {
                    None
                } else if let Some(index) = last_direct {
                    derived_classpath_indices
                        .contains(&index)
                        .then(|| args[index].strip_prefix("-DlegacyClassPath="))
                        .flatten()
                } else {
                    Some(classpath.as_str())
                };
                if let Some(paths) = legacy_paths {
                    // BootstrapLauncher 优先读 UTF-8 列表。只把实际生效的启动器类路径落盘。
                    let (mut file, relative) = files.create_file("legacy-classpath.txt")?;
                    file.write_all(paths.split(';').collect::<Vec<_>>().join("\n").as_bytes())
                        .map_err(|error| format!("写入 Forge 启动类路径失败: {}", error))?;
                    let property = format!("-DlegacyClassPath.file={relative}");
                    if let Some(index) = last_direct {
                        shortened[index] = property;
                    } else {
                        shortened.insert(main_class_index, property);
                    }
                }
                // 只移除被显式属性覆盖的派生值，保留用户参数。
                for (index, argument) in jvm_args.iter().enumerate().rev() {
                    if argument.starts_with("-DlegacyClassPath=")
                        && derived_classpath_indices.contains(&index)
                        && !(legacy_paths.is_some() && last_direct == Some(index))
                    {
                        shortened.remove(index);
                    }
                }
            }
        }
    }
    if windows_command_len(executable, &shortened) > WINDOWS_COMMAND_LIMIT {
        return Err(
            "缩短依赖库类路径后，启动参数仍超过 Windows 长度限制，请缩短自定义 JVM 参数或游戏目录"
                .to_string(),
        );
    }
    Ok(PreparedLaunchArguments {
        args: shortened,
        _files: Some(files),
    })
}

fn is_knot_main_class(main: &str) -> bool {
    matches!(
        main,
        "net.fabricmc.loader.impl.launch.knot.KnotClient"
            | "net.fabricmc.loader.impl.launch.knot.KnotServer"
            | "net.fabricmc.loader.launch.knot.KnotClient"
            | "net.fabricmc.loader.launch.knot.KnotServer"
            | "org.quiltmc.loader.impl.launch.knot.KnotClient"
            | "org.quiltmc.loader.impl.launch.knot.KnotServer"
    )
}

fn quote_argfile_bytes(argument: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(argument.len() + 3);
    output.push(b'"');
    // 先转换编码再转义，兼容多字节代码页中恰好等于反斜杠的尾字节。
    for &byte in argument {
        match byte {
            b'\\' | b'"' => output.extend_from_slice(&[b'\\', byte]),
            b'\n' => output.extend_from_slice(b"\\n"),
            b'\r' => output.extend_from_slice(b"\\r"),
            b'\t' => output.extend_from_slice(b"\\t"),
            0x0c => output.extend_from_slice(b"\\f"),
            _ => output.push(byte),
        }
    }
    output.extend_from_slice(b"\"\n");
    output
}

fn encode_windows_ansi(value: &str) -> Option<Vec<u8>> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetACP() -> u32;
        fn WideCharToMultiByte(
            code_page: u32,
            flags: u32,
            input: *const u16,
            input_len: i32,
            output: *mut u8,
            output_len: i32,
            default_character: *const u8,
            used_default_character: *mut i32,
        ) -> i32;
    }
    let code_page = unsafe { GetACP() };
    if code_page == 65_001 {
        return Some(value.as_bytes().to_vec());
    }
    let wide: Vec<u16> = value.encode_utf16().collect();
    let length = i32::try_from(wide.len()).ok()?;
    let mut substituted = 0;
    let required = unsafe {
        WideCharToMultiByte(
            code_page,
            0x400,
            wide.as_ptr(),
            length,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            &mut substituted,
        )
    };
    if required <= 0 || substituted != 0 {
        return None;
    }
    let mut bytes = vec![0; required as usize];
    let written = unsafe {
        WideCharToMultiByte(
            code_page,
            0x400,
            wide.as_ptr(),
            length,
            bytes.as_mut_ptr(),
            required,
            std::ptr::null(),
            &mut substituted,
        )
    };
    (written == required && substituted == 0).then_some(bytes)
}

fn classpath_manifest(classpath: &str) -> Result<Vec<u8>, String> {
    let urls = classpath
        .split(';')
        .map(|path| {
            let path = Path::new(path);
            let url = if path.is_dir() {
                url::Url::from_directory_path(path)
            } else {
                url::Url::from_file_path(path)
            };
            url.map(|url| url.to_string())
                .map_err(|_| format!("启动依赖库不是有效的绝对路径: {}", path.display()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut manifest = b"Manifest-Version: 1.0\r\n".to_vec();
    let header = format!("Class-Path: {}", urls.join(" "));
    let mut bytes = header.as_bytes();
    let mut first = true;
    while !bytes.is_empty() {
        if !first {
            manifest.push(b' ');
        }
        // 连同 CRLF 不超过 72 字节；URL 已是 ASCII，折行不会截断 UTF-8 字符。
        let length = bytes.len().min(if first { 70 } else { 69 });
        manifest.extend_from_slice(&bytes[..length]);
        manifest.extend_from_slice(b"\r\n");
        bytes = &bytes[length..];
        first = false;
    }
    manifest.extend_from_slice(b"\r\n");
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "oaoi-launch-arguments-test-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir(&directory).unwrap();
            Self(directory)
        }

        fn entries(&self) -> usize {
            std::fs::read_dir(&self.0).unwrap().count()
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            // 测试只递归清理自建目录，先核对其真实父目录和固定命名前缀。
            let actual = self.0.canonicalize().unwrap();
            assert_eq!(actual, self.0);
            assert_eq!(
                actual.parent().unwrap(),
                std::env::temp_dir().canonicalize().unwrap()
            );
            assert!(actual
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("oaoi-launch-arguments-test-"));
            std::fs::remove_dir_all(actual).unwrap();
        }
    }

    fn long_classpath() -> String {
        (0..180)
            .map(|index| {
                format!(
                    r"C:\{}\library {}#%.jar",
                    "long-directory-".repeat(13),
                    index
                )
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    fn launch_args(classpath: String) -> Vec<String> {
        [
            "-Xmx1024m".to_string(),
            "-Dprivate.key=keep-this-secret".to_string(),
            "-cp".to_string(),
            classpath,
            "example.Main".to_string(),
            "--accessToken".to_string(),
            "private-access-token".to_string(),
            "--username".to_string(),
            "中文 用户#".to_string(),
        ]
        .into()
    }

    fn read_manifest(path: &Path) -> String {
        let mut zip = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        let mut content = String::new();
        zip.by_name("META-INF/MANIFEST.MF")
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        content
    }

    #[test]
    fn windows长度计入引号转义代理对及末尾空字符() {
        assert_eq!(quoted_windows_argument_len(""), 2);
        assert_eq!(quoted_windows_argument_len("a b\\"), 7);
        assert_eq!(quoted_windows_argument_len("a\\\"b"), 6);
        assert_eq!(quoted_windows_argument_len("😀"), 2);
        assert_eq!(windows_command_len("java", &["a".to_string()]), 9);
        assert_eq!(
            windows_command_len("java", &["a".repeat(32_759)]),
            WINDOWS_COMMAND_LIMIT
        );
    }

    #[test]
    fn 清理旧启动参数保留夹带未知文件的目录() {
        let fixture = TestDirectory::new();
        let abandoned = fixture.0.join(".oaoi-launch-42-0123456789abcdef");
        let user_directory = fixture.0.join(".oaoi-launch-42-1123456789abcdef");
        for dir in [&abandoned, &user_directory] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("classpath-0.args"), b"arguments").unwrap();
        }
        std::fs::write(user_directory.join("玩家文件.txt"), b"keep").unwrap();
        clean_stale_launch_files(&fixture.0);
        assert!(!abandoned.exists());
        assert!(user_directory.join("classpath-0.args").is_file());
        assert!(user_directory.join("玩家文件.txt").is_file());
    }

    #[test]
    fn 短命令保持原参数且不探测java或创建文件() {
        let args = launch_args(r"C:\库\game.jar".to_string());
        let prepared =
            prepare_with_java_major("java", &args, 3, Path::new("missing-directory"), || {
                panic!("短命令不应探测 Java")
            })
            .unwrap();
        assert_eq!(prepared.args, args);
        assert!(prepared._files.is_none());
        let boundary = vec!["a".repeat(32_759)];
        let prepared = prepare_with_java_major(
            "java",
            &boundary,
            usize::MAX,
            Path::new("missing-directory"),
            || panic!(),
        )
        .unwrap();
        assert_eq!(prepared.args, boundary);
    }

    #[test]
    fn java9以上超长类路径写参数文件且凭据留在命令行() {
        let fixture = TestDirectory::new();
        let args = launch_args(long_classpath());
        assert!(windows_command_len("java", &args) > WINDOWS_COMMAND_LIMIT);
        let prepared = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(17)).unwrap();
        assert_eq!(&prepared.args[..2], &args[..2]);
        assert_eq!(&prepared.args[3..], &args[4..]);
        assert!(prepared.args[2].starts_with('@'));
        assert!(prepared.args[2].is_ascii());
        assert!(windows_command_len("java", &prepared.args) < WINDOWS_COMMAND_LIMIT);
        let path = fixture.0.join(&prepared.args[2][1..]);
        let bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("\"-cp\"\n"));
        assert!(!text.contains("private-access-token"));
        assert!(!text.contains("keep-this-secret"));
        assert!(path.exists());
        drop(prepared);
        assert!(!path.exists());
        assert_eq!(fixture.entries(), 0);
    }

    #[test]
    fn java8清单保留顺序及中文空格井号百分号路径() {
        let fixture = TestDirectory::new();
        let special = r"C:\中文 目录\含#%字符.jar";
        let args = launch_args(format!("{};{}", special, long_classpath()));
        let prepared = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(8)).unwrap();
        assert_eq!(prepared.args.len(), args.len());
        assert_eq!(&prepared.args[..3], &args[..3]);
        assert_eq!(&prepared.args[4..], &args[4..]);
        let path = fixture.0.join(&prepared.args[3]);
        let manifest = read_manifest(&path);
        assert!(manifest.is_ascii());
        assert!(manifest.split("\r\n").all(|line| line.len() <= 70));
        assert!(manifest.ends_with("\r\n\r\n"));
        let unfolded = manifest.replace("\r\n ", "");
        let urls = unfolded
            .lines()
            .find_map(|line| line.strip_prefix("Class-Path: "))
            .unwrap()
            .split(' ')
            .collect::<Vec<_>>();
        assert_eq!(urls.len(), 181);
        assert_eq!(
            url::Url::parse(urls[0]).unwrap().to_file_path().unwrap(),
            Path::new(special)
        );
        assert!(urls[0].contains("%23%25"));
        assert!(urls[1].contains("library%200%23%25.jar"));
        assert!(!manifest.contains("private-access-token"));
        drop(prepared);
        assert_eq!(fixture.entries(), 0);
    }

    #[test]
    fn 清单回退为自行枚举的加载器保留类路径及游戏参数() {
        let fixture = TestDirectory::new();
        for main in [
            "net.fabricmc.loader.impl.launch.knot.KnotClient",
            "net.fabricmc.loader.launch.knot.KnotClient",
            "org.quiltmc.loader.impl.launch.knot.KnotClient",
            "net.minecraft.launchwrapper.Launch",
        ] {
            for (major, first) in [(8, "-Xmx1024m"), (25, "--disable-@files")] {
                let classpath = format!("C:\\中文😀 #目录\\game.jar;{}", long_classpath());
                let mut args = launch_args(classpath.clone());
                args[0] = first.to_string();
                args[4] = main.to_string();
                let prepared =
                    prepare_with_java_major("java", &args, 3, &fixture.0, || Some(major)).unwrap();
                assert_eq!(&prepared.args[..3], &args[..3]);
                assert_eq!(prepared.args[4], CLASSPATH_BOOTSTRAP_MAIN);
                assert_eq!(prepared.args[6], main);
                assert_eq!(&prepared.args[7..], &args[5..]);
                assert!(prepared.args[5].is_ascii());
                assert_eq!(
                    std::fs::read(fixture.0.join(&prepared.args[5])).unwrap(),
                    classpath.as_bytes()
                );
                let mut archive =
                    zip::ZipArchive::new(File::open(fixture.0.join(&prepared.args[3])).unwrap())
                        .unwrap();
                assert_eq!(archive.len(), 2);
                let mut bootstrap = Vec::new();
                archive
                    .by_name(CLASSPATH_BOOTSTRAP_ENTRY)
                    .unwrap()
                    .read_to_end(&mut bootstrap)
                    .unwrap();
                assert_eq!(bootstrap, CLASSPATH_BOOTSTRAP_BYTES);
                assert_eq!(&bootstrap[..4], b"\xca\xfe\xba\xbe");
                assert_eq!(u16::from_be_bytes([bootstrap[6], bootstrap[7]]), 51);
                drop(archive);
                let manifest = read_manifest(&fixture.0.join(&prepared.args[3]));
                for secret in ["private-access-token", "keep-this-secret"] {
                    assert!(!classpath.contains(secret));
                    assert!(!manifest.contains(secret));
                    assert!(!bootstrap
                        .windows(secret.len())
                        .any(|part| part == secret.as_bytes()));
                }
                assert!(windows_command_len("java", &prepared.args) < WINDOWS_COMMAND_LIMIT);
                drop(prepared);
                assert_eq!(fixture.entries(), 0);
            }
        }
    }

    #[test]
    fn knot短命令和可用参数文件保持原主类() {
        let fixture = TestDirectory::new();
        let mut args = launch_args(r"C:\game.jar".to_string());
        args[4] = "net.fabricmc.loader.impl.launch.knot.KnotClient".to_string();
        let short = prepare_with_java_major("java", &args, 3, &fixture.0, || panic!()).unwrap();
        assert_eq!(short.args, args);
        assert_eq!(fixture.entries(), 0);
        args[3] = long_classpath();
        let argfile = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(17)).unwrap();
        assert!(argfile.args[2].starts_with('@'));
        assert_eq!(&argfile.args[3..], &args[4..]);
        drop(argfile);
        assert_eq!(fixture.entries(), 0);
    }

    #[test]
    fn knot回退仍超限时一并删除清单和原类路径文件() {
        let fixture = TestDirectory::new();
        let mut args = launch_args(long_classpath());
        args[0] = format!("-Dlarge={}", "x".repeat(33_000));
        args[4] = "net.fabricmc.loader.impl.launch.knot.KnotClient".to_string();
        let error = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(8))
            .err()
            .unwrap();
        assert!(error.contains("仍超过 Windows 长度限制"));
        assert_eq!(fixture.entries(), 0);
    }

    #[test]
    fn java版本未知或关闭参数文件时使用兼容清单() {
        let fixture = TestDirectory::new();
        let mut args = launch_args(long_classpath());
        let unknown = prepare_with_java_major("java", &args, 3, &fixture.0, || None).unwrap();
        assert!(unknown.args[3].ends_with(".jar"));
        drop(unknown);
        args[0] = "--disable-@files".to_string();
        let disabled = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(25)).unwrap();
        assert!(disabled.args[3].ends_with(".jar"));
        drop(disabled);
        args[0] = "@custom.args".to_string();
        let custom = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(25)).unwrap();
        assert_eq!(custom.args[0], args[0]);
        assert!(custom.args[3].ends_with(".jar"));
        drop(custom);
        assert_eq!(fixture.entries(), 0);
    }

    #[test]
    fn 无法用系统编码表示的类路径回退清单而不替换字符() {
        let fixture = TestDirectory::new();
        let args = launch_args(format!("C:\\emoji😀.jar;{}", long_classpath()));
        let encoded = encode_windows_ansi(&args[3]);
        let prepared = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(25)).unwrap();
        if encoded.is_none() {
            assert!(prepared.args[3].ends_with(".jar"));
            let manifest = read_manifest(&fixture.0.join(&prepared.args[3])).replace("\r\n ", "");
            assert!(manifest.contains("emoji%F0%9F%98%80.jar"));
        } else {
            assert!(prepared.args[2].starts_with('@'));
        }
    }

    #[test]
    fn 参数文件转义保留引号井号控制字符和多字节尾反斜杠() {
        assert_eq!(
            quote_argfile_bytes(b"a #\"\\\n\r\t\x0c"),
            b"\"a #\\\"\\\\\\n\\r\\t\\f\"\n"
        );
        assert_eq!(
            quote_argfile_bytes(&[0x95, 0x5c, b'n']),
            [b'"', 0x95, b'\\', b'\\', b'n', b'"', b'\n']
        );
    }

    #[test]
    fn 剩余参数仍超限时报明确错误并清理全部临时文件() {
        let fixture = TestDirectory::new();
        let mut args = launch_args(long_classpath());
        args[0] = format!("-Dlarge={}", "x".repeat(33_000));
        for major in [8, 17] {
            let error = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(major))
                .err()
                .unwrap();
            assert!(error.contains("仍超过 Windows 长度限制"));
            assert_eq!(fixture.entries(), 0);
        }
    }

    #[test]
    fn 清单拒绝相对路径且失败后不遗留目录() {
        let fixture = TestDirectory::new();
        let args = launch_args(format!("relative.jar;{}", long_classpath()));
        let error = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(8))
            .err()
            .unwrap();
        assert!(error.contains("绝对路径"));
        assert_eq!(fixture.entries(), 0);
    }

    #[test]
    fn 清单目录地址补尾斜杠且完整转义路径() {
        let fixture = TestDirectory::new();
        let directory = fixture.0.join("中文 #目录");
        std::fs::create_dir(&directory).unwrap();
        let manifest = String::from_utf8(classpath_manifest(&directory.to_string_lossy()).unwrap())
            .unwrap()
            .replace("\r\n ", "");
        let address = manifest
            .lines()
            .find_map(|line| line.strip_prefix("Class-Path: "))
            .unwrap();
        assert!(address.ends_with('/'));
        assert!(address.contains("%23"));
        assert_eq!(
            url::Url::parse(address)
                .unwrap()
                .to_file_path()
                .unwrap()
                .canonicalize()
                .unwrap(),
            directory.canonicalize().unwrap()
        );
    }

    #[test]
    fn 元数据派生类路径原位替换且用户同名属性覆盖顺序不变() {
        let fixture = TestDirectory::new();
        let classpath = long_classpath();
        let mut args = launch_args(classpath.clone());
        args.insert(2, format!("-DlegacyClassPath={classpath}"));
        args.insert(3, "-DlegacyClassPath=user-override".to_string());
        let prepared =
            prepare_with_classpath_arguments("java", &args, 5, &[2], &fixture.0, || Some(17))
                .unwrap();
        assert_eq!(&prepared.args[..2], &args[..2]);
        assert!(prepared.args[2].starts_with('@'));
        assert_eq!(prepared.args[3], "-DlegacyClassPath=user-override");
        assert!(prepared.args[4].starts_with('@'));
        assert_eq!(&prepared.args[5..], &args[6..]);
        let property_file =
            std::fs::read_to_string(fixture.0.join(&prepared.args[2][1..])).unwrap();
        assert!(property_file.starts_with("\"-DlegacyClassPath="));
        assert!(!property_file.contains("user-override"));
        assert!(!property_file.contains("keep-this-secret"));
        assert!(windows_command_len("java", &prepared.args) < WINDOWS_COMMAND_LIMIT);
        drop(prepared);
        assert_eq!(fixture.entries(), 0);
    }

    #[test]
    fn 临时参数目录拒绝联接父级且不写入链接目标() {
        use std::os::windows::process::CommandExt;
        let fixture = TestDirectory::new();
        let outside = fixture.0.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let junction = fixture.0.join("junction");
        let junction_text = junction.to_string_lossy();
        let outside_text = outside.to_string_lossy();
        let status = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(
                junction_text
                    .strip_prefix(r"\\?\")
                    .unwrap_or(&junction_text),
            )
            .arg(outside_text.strip_prefix(r"\\?\").unwrap_or(&outside_text))
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "创建测试目录联接失败: {:?}",
            status
        );
        let args = launch_args(long_classpath());
        let error = prepare_with_java_major("java", &args, 3, &junction, || Some(17))
            .err()
            .unwrap();
        assert!(error.contains("重解析点"));
        assert_eq!(std::fs::read_dir(outside).unwrap().count(), 0);
        std::fs::remove_dir(junction).unwrap();
    }

    #[test]
    fn bootstrap清单回退另供utf8原类路径列表且不包含游戏凭据() {
        let fixture = TestDirectory::new();
        let classpath = format!("C:\\中文😀\\game.jar;{}", long_classpath());
        let mut args = launch_args(classpath.clone());
        args[4] = "cpw.mods.bootstraplauncher.BootstrapLauncher".to_string();
        let prepared = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(8)).unwrap();
        let relative = prepared.args[4]
            .strip_prefix("-DlegacyClassPath.file=")
            .unwrap();
        assert_eq!(&prepared.args[5..], &args[4..]);
        let text = std::fs::read_to_string(fixture.0.join(relative)).unwrap();
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            classpath.split(';').collect::<Vec<_>>()
        );
        assert!(!text.contains("private-access-token"));
        assert!(!text.contains("keep-this-secret"));
        drop(prepared);
        assert_eq!(fixture.entries(), 0);
    }

    #[test]
    fn bootstrap回退保留显式legacy类路径属性优先级() {
        let fixture = TestDirectory::new();
        for property in [
            "-DlegacyClassPath=user-owned",
            "-DlegacyClassPath.file=user-owned.txt",
            "-DlegacyClassPath",
            "-DlegacyClassPath.file",
        ] {
            let mut args = launch_args(long_classpath());
            args[1] = property.to_string();
            args[4] = "cpw.mods.bootstraplauncher.BootstrapLauncher".to_string();
            let prepared =
                prepare_with_java_major("java", &args, 3, &fixture.0, || Some(8)).unwrap();
            assert_eq!(prepared.args.len(), args.len());
            assert_eq!(prepared.args[1], property);
            assert_eq!(prepared.args[4], args[4]);
            drop(prepared);
            assert_eq!(fixture.entries(), 0);
        }
    }

    #[test]
    fn bootstrap回退缩短元数据类路径且尊重显式覆盖() {
        let fixture = TestDirectory::new();
        let classpath = format!("C:\\中文😀\\game.jar;{}", long_classpath());
        let mut args = launch_args(classpath.clone());
        args[4] = "cpw.mods.bootstraplauncher.BootstrapLauncher".to_string();
        args.insert(2, format!("-DlegacyClassPath={classpath};C:\\extra.jar"));
        let prepared =
            prepare_with_classpath_arguments("java", &args, 4, &[2], &fixture.0, || Some(8))
                .unwrap();
        let relative = prepared.args[2].strip_prefix("-DlegacyClassPath.file=").unwrap();
        let expected = format!("{classpath};C:\\extra.jar").replace(';', "\n");
        assert_eq!(std::fs::read_to_string(fixture.0.join(relative)).unwrap(), expected);
        drop(prepared);

        for (index, property) in [
            (1, "-DlegacyClassPath.file=custom.txt"),
            (3, "-DlegacyClassPath=custom"),
        ] {
            let mut overridden = args.clone();
            overridden.insert(index, property.to_string());
            let derived = if index <= 2 { 3 } else { 2 };
            let prepared = prepare_with_classpath_arguments(
                "java", &overridden, 5, &[derived], &fixture.0, || Some(8),
            )
            .unwrap();
            assert!(prepared.args.iter().any(|argument| argument == property));
            assert!(!prepared.args.iter().any(|argument| argument.contains(&classpath)));
        }
    }

    #[test]
    fn bootstrap自定义参数文件类路径不明确时拒绝覆盖且清理产物() {
        let fixture = TestDirectory::new();
        let mut args = launch_args(long_classpath());
        args[0] = "@custom.args".to_string();
        args[4] = "cpw.mods.bootstraplauncher.BootstrapLauncher".to_string();
        let error = prepare_with_java_major("java", &args, 3, &fixture.0, || Some(17))
            .err()
            .unwrap();
        assert!(error.contains("自定义 JVM 参数文件可能改变 Forge 类路径"));
        assert_eq!(fixture.entries(), 0);
    }
}
