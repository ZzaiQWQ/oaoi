//! 直接读取 Windows Unicode 注册表，避免 reg.exe 的本地代码页损坏 Java 路径。

use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const JAVA_ROOTS: [&str; 3] = [
    r"SOFTWARE\JavaSoft\Java Runtime Environment",
    r"SOFTWARE\JavaSoft\JDK",
    r"SOFTWARE\JavaSoft\Java Development Kit",
];
const REGISTRY_VIEWS: [u32; 2] = [0x0100, 0x0200];
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_TREE_KEYS: usize = 4096;
const MAX_TREE_DEPTH: usize = 32;

trait RegistryReader {
    type Key;

    fn root(&self, path: &str, view: u32) -> Option<Self::Key>;
    fn java_home(&self, key: &Self::Key) -> Option<PathBuf>;
    fn child_name(&self, key: &Self::Key, index: u32) -> Option<Vec<u16>>;
    fn child(&self, key: &Self::Key, name: &[u16]) -> Option<Self::Key>;
}

pub(super) fn java_homes(cancelled: &dyn Fn() -> bool) -> Result<Vec<PathBuf>, String> {
    java_homes_with(&NativeRegistry, cancelled)
}

fn java_homes_with(
    registry: &impl RegistryReader,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<PathBuf>, String> {
    let mut homes = Vec::new();
    // 分别枚举 32 位和 64 位注册表视图。
    for view in REGISTRY_VIEWS {
        for root in JAVA_ROOTS {
            super::check_java_search_cancelled(cancelled)?;
            let Some(key) = registry.root(root, view) else {
                continue;
            };
            let started = Instant::now();
            let mut visited = 0;
            let mut pending = vec![(key, 0)];
            while let Some((key, depth)) = pending.pop() {
                super::check_java_search_cancelled(cancelled)?;
                if visited >= MAX_TREE_KEYS || started.elapsed() >= Duration::from_secs(5) {
                    break;
                }
                visited += 1;
                if let Some(home) = registry.java_home(&key) {
                    homes.push(home);
                }
                super::check_java_search_cancelled(cancelled)?;
                if depth >= MAX_TREE_DEPTH {
                    continue;
                }
                let mut children = Vec::new();
                let remaining = MAX_TREE_KEYS.saturating_sub(visited + pending.len());
                for index in 0..remaining as u32 {
                    super::check_java_search_cancelled(cancelled)?;
                    if started.elapsed() >= Duration::from_secs(5) {
                        break;
                    }
                    let Some(name) = registry.child_name(&key, index) else {
                        break;
                    };
                    if let Some(child) = registry.child(&key, &name) {
                        children.push((child, depth + 1));
                    }
                }
                // 反向压栈以保持注册表枚举顺序。
                pending.extend(children.into_iter().rev());
            }
        }
    }
    super::check_java_search_cancelled(cancelled)?;
    Ok(homes)
}

struct NativeRegistry;

struct RegistryKey {
    handle: *mut c_void,
    view: u32,
}

impl RegistryKey {
    fn open(parent: *mut c_void, name: &[u16], view: u32) -> Option<Self> {
        if name.contains(&0) {
            return None;
        }
        let name = name.iter().copied().chain(Some(0)).collect::<Vec<_>>();
        let mut handle = std::ptr::null_mut();
        let status = unsafe {
            RegOpenKeyExW(
                parent,
                name.as_ptr(),
                0,
                0x0001 | 0x0008 | view,
                &mut handle,
            )
        };
        if status == 0 {
            Some(Self { handle, view })
        } else {
            None
        }
    }
}

impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.handle) };
    }
}

impl RegistryReader for NativeRegistry {
    type Key = RegistryKey;

    fn root(&self, path: &str, view: u32) -> Option<RegistryKey> {
        // HKEY_LOCAL_MACHINE 的预定义句柄在 64 位 Windows 上需要符号扩展。
        let machine = 0x8000_0002u32 as i32 as isize as *mut c_void;
        RegistryKey::open(machine, &path.encode_utf16().collect::<Vec<_>>(), view)
    }

    fn java_home(&self, key: &RegistryKey) -> Option<PathBuf> {
        let name = "JavaHome\0".encode_utf16().collect::<Vec<_>>();
        for _ in 0..3 {
            let mut kind = 0;
            let mut length = 0;
            let status = unsafe {
                RegQueryValueExW(
                    key.handle,
                    name.as_ptr(),
                    std::ptr::null_mut(),
                    &mut kind,
                    std::ptr::null_mut(),
                    &mut length,
                )
            };
            if status != 0
                || !matches!(kind, REG_SZ | REG_EXPAND_SZ)
                || length == 0
                || length as usize > MAX_VALUE_BYTES
            {
                return None;
            }
            let mut data = vec![0; length as usize];
            let status = unsafe {
                RegQueryValueExW(
                    key.handle,
                    name.as_ptr(),
                    std::ptr::null_mut(),
                    &mut kind,
                    data.as_mut_ptr(),
                    &mut length,
                )
            };
            if status == 234 {
                // 查询长度后安装器可能更新值，有限重试而不使用被截断的路径。
                continue;
            }
            if status != 0 || length as usize > data.len() {
                return None;
            }
            data.truncate(length as usize);
            return decode_java_home(kind, &data, expand_environment);
        }
        None
    }

    fn child_name(&self, key: &RegistryKey, index: u32) -> Option<Vec<u16>> {
        let mut name = vec![0; 256];
        let mut length = name.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                key.handle,
                index,
                name.as_mut_ptr(),
                &mut length,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if status != 0 || length as usize >= name.len() {
            return None;
        }
        name.truncate(length as usize);
        Some(name)
    }

    fn child(&self, key: &RegistryKey, name: &[u16]) -> Option<RegistryKey> {
        RegistryKey::open(key.handle, name, key.view)
    }
}

fn decode_java_home(
    kind: u32,
    data: &[u8],
    expand: impl FnOnce(&[u16]) -> Option<Vec<u16>>,
) -> Option<PathBuf> {
    if !matches!(kind, REG_SZ | REG_EXPAND_SZ)
        || data.len() > MAX_VALUE_BYTES
        || data.len() % 2 != 0
    {
        return None;
    }
    let mut wide = data
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect::<Vec<_>>();
    while wide.last() == Some(&0) {
        wide.pop();
    }
    if wide.is_empty() || wide.contains(&0) {
        return None;
    }
    if kind == REG_EXPAND_SZ {
        wide = expand(&wide)?;
        if wide.is_empty() || wide.contains(&0) {
            return None;
        }
    }
    Some(PathBuf::from(OsString::from_wide(&wide)))
}

fn expand_environment(value: &[u16]) -> Option<Vec<u16>> {
    let source = value.iter().copied().chain(Some(0)).collect::<Vec<_>>();
    for _ in 0..3 {
        let needed = unsafe { ExpandEnvironmentStringsW(source.as_ptr(), std::ptr::null_mut(), 0) };
        if needed == 0 || needed as usize > MAX_VALUE_BYTES / 2 {
            return None;
        }
        let mut expanded = vec![0; needed as usize];
        let written =
            unsafe { ExpandEnvironmentStringsW(source.as_ptr(), expanded.as_mut_ptr(), needed) };
        if written == 0 {
            return None;
        }
        if written > needed {
            continue;
        }
        expanded.truncate(written as usize - 1);
        return Some(expanded);
    }
    None
}

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(
        parent: *mut c_void,
        subkey: *const u16,
        options: u32,
        access: u32,
        result: *mut *mut c_void,
    ) -> i32;
    fn RegCloseKey(key: *mut c_void) -> i32;
    fn RegQueryValueExW(
        key: *mut c_void,
        name: *const u16,
        reserved: *mut u32,
        kind: *mut u32,
        data: *mut u8,
        length: *mut u32,
    ) -> i32;
    fn RegEnumKeyExW(
        key: *mut c_void,
        index: u32,
        name: *mut u16,
        length: *mut u32,
        reserved: *mut u32,
        class: *mut u16,
        class_length: *mut u32,
        last_write_time: *mut c_void,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn ExpandEnvironmentStringsW(source: *const u16, destination: *mut u16, size: u32) -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::rc::Rc;

    fn encoded(value: &str) -> Vec<u8> {
        value
            .encode_utf16()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    #[test]
    fn registry_java_中文和非基本平面路径完整保留() {
        let value = r"E:\我的世界\Java 运行环境🌸\jdk-21";
        let bytes = encoded(value);
        for data in [&bytes[..], &bytes[..bytes.len() - 2]] {
            assert_eq!(
                decode_java_home(REG_SZ, data, |_| panic!("普通字符串不展开环境变量")),
                Some(PathBuf::from(value))
            );
        }
    }

    #[test]
    fn registry_java_无效类型和损坏字符串不产生候选路径() {
        assert!(decode_java_home(4, &encoded("C:\\Java"), |_| None).is_none());
        assert!(decode_java_home(REG_SZ, &[1], |_| None).is_none());
        assert!(decode_java_home(REG_SZ, &encoded(""), |_| None).is_none());
        assert!(decode_java_home(REG_SZ, &encoded("C:\\Java\0other"), |_| None).is_none());
        assert!(decode_java_home(REG_SZ, &vec![1; MAX_VALUE_BYTES + 2], |_| None).is_none());
    }

    #[test]
    fn registry_java_只有可展开类型调用_unicode_环境展开() {
        let value = r"%SystemRoot%\Java 中文🌸";
        let mut expected = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        expected.push("Java 中文🌸");
        assert_eq!(
            decode_java_home(REG_EXPAND_SZ, &encoded(value), expand_environment),
            Some(expected)
        );
        assert_eq!(
            decode_java_home(REG_SZ, &encoded(value), |_| panic!("REG_SZ 不应展开")),
            Some(PathBuf::from(value))
        );
        assert!(decode_java_home(REG_EXPAND_SZ, &encoded(value), |_| None).is_none());
    }

    struct FakeKey {
        id: usize,
        active: Rc<Cell<usize>>,
    }

    impl Drop for FakeKey {
        fn drop(&mut self) {
            self.active.set(self.active.get() - 1);
        }
    }

    #[derive(Default)]
    struct FakeRegistry {
        roots: HashMap<(String, u32), usize>,
        children: HashMap<usize, Vec<usize>>,
        homes: HashMap<usize, String>,
        opened_roots: RefCell<Vec<(String, u32)>>,
        active: Rc<Cell<usize>>,
        max_active: Cell<usize>,
        cancelled: Cell<bool>,
        cancel_after_home: Cell<bool>,
        enumerations: Cell<usize>,
    }

    impl FakeRegistry {
        fn key(&self, id: usize) -> FakeKey {
            self.active.set(self.active.get() + 1);
            self.max_active
                .set(self.max_active.get().max(self.active.get()));
            FakeKey {
                id,
                active: self.active.clone(),
            }
        }
    }

    impl RegistryReader for FakeRegistry {
        type Key = FakeKey;

        fn root(&self, path: &str, view: u32) -> Option<FakeKey> {
            self.opened_roots
                .borrow_mut()
                .push((path.to_string(), view));
            self.roots
                .get(&(path.to_string(), view))
                .map(|id| self.key(*id))
        }

        fn java_home(&self, key: &FakeKey) -> Option<PathBuf> {
            if self.cancel_after_home.get() {
                self.cancelled.set(true);
            }
            self.homes
                .get(&key.id)
                .and_then(|home| decode_java_home(REG_SZ, &encoded(home), |_| None))
        }

        fn child_name(&self, key: &FakeKey, index: u32) -> Option<Vec<u16>> {
            self.enumerations.set(self.enumerations.get() + 1);
            self.children
                .get(&key.id)?
                .get(index as usize)
                .map(|id| id.to_string().encode_utf16().collect())
        }

        fn child(&self, _key: &FakeKey, name: &[u16]) -> Option<FakeKey> {
            Some(self.key(String::from_utf16(name).ok()?.parse().ok()?))
        }
    }

    #[test]
    fn registry_java_枚举两种视图和嵌套版本且保持候选顺序() {
        let mut registry = FakeRegistry::default();
        registry
            .roots
            .insert((JAVA_ROOTS[0].into(), REGISTRY_VIEWS[0]), 0);
        registry
            .roots
            .insert((JAVA_ROOTS[1].into(), REGISTRY_VIEWS[1]), 4);
        registry.children.insert(0, vec![1, 2]);
        registry.children.insert(1, vec![3]);
        for (id, name) in [
            (0, "根"),
            (1, "版本一"),
            (2, "版本二"),
            (3, "嵌套版本"),
            (4, "三十二位"),
        ] {
            registry.homes.insert(id, format!(r"E:\中文 Java\{}", name));
        }
        let homes = java_homes_with(&registry, &|| false).unwrap();
        let expected = [0, 1, 3, 2, 4].map(|id| PathBuf::from(&registry.homes[&id]));
        assert_eq!(homes, expected);
        assert_eq!(
            registry
                .opened_roots
                .borrow()
                .iter()
                .map(|(_, view)| *view)
                .collect::<Vec<_>>(),
            [REGISTRY_VIEWS[0]; 3]
                .into_iter()
                .chain([REGISTRY_VIEWS[1]; 3])
                .collect::<Vec<_>>()
        );
        assert_eq!(registry.active.get(), 0);
    }

    #[test]
    fn registry_java_取消立即停止访问并释放所有已打开键() {
        let mut registry = FakeRegistry::default();
        assert!(java_homes_with(&registry, &|| true).is_err());
        assert!(registry.opened_roots.borrow().is_empty());
        registry
            .roots
            .insert((JAVA_ROOTS[0].into(), REGISTRY_VIEWS[0]), 0);
        registry.children.insert(0, vec![1]);
        registry.cancel_after_home.set(true);
        assert!(java_homes_with(&registry, &|| registry.cancelled.get()).is_err());
        assert_eq!(registry.enumerations.get(), 0);
        assert_eq!(registry.active.get(), 0);

        registry.cancel_after_home.set(false);
        registry.cancelled.set(false);
        registry.children.insert(0, vec![1, 2, 3]);
        assert!(java_homes_with(&registry, &|| registry.enumerations.get() >= 2).is_err());
        assert_eq!(registry.active.get(), 0);
    }

    #[test]
    fn registry_java_异常宽目录树受到键数量限制() {
        let mut registry = FakeRegistry::default();
        registry
            .roots
            .insert((JAVA_ROOTS[0].into(), REGISTRY_VIEWS[0]), 0);
        registry
            .children
            .insert(0, (1..MAX_TREE_KEYS + 100).collect());
        registry
            .children
            .insert(1, (MAX_TREE_KEYS + 100..MAX_TREE_KEYS * 2).collect());
        java_homes_with(&registry, &|| false).unwrap();
        assert!(registry.max_active.get() <= MAX_TREE_KEYS);
        assert_eq!(registry.active.get(), 0);
    }
}
