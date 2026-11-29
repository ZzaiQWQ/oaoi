use std::ffi::c_void;
use std::fs::{self, File};
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use crate::downloader::fs::open_stable_read;

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct WinTrustFileInfo {
    size: u32,
    path: *const u16,
    file: RawHandle,
    known_subject: *const Guid,
}

#[repr(C)]
struct WinTrustData {
    size: u32,
    policy_data: *mut c_void,
    sip_data: *mut c_void,
    ui_choice: u32,
    revocation_checks: u32,
    union_choice: u32,
    file_info: *mut WinTrustFileInfo,
    state_action: u32,
    state_data: RawHandle,
    url_reference: *const u16,
    provider_flags: u32,
    ui_context: u32,
    signature_settings: *mut c_void,
}

// 只读取 SDK 结构 CRYPT_PROVIDER_CERT 的前两个字段。
#[repr(C)]
struct ProviderCertificate {
    size: u32,
    context: *const c_void,
}

#[link(name = "wintrust")]
extern "system" {
    fn WinVerifyTrust(window: RawHandle, action: *mut Guid, data: *mut WinTrustData) -> i32;
    fn WTHelperProvDataFromStateData(state: RawHandle) -> *mut c_void;
    fn WTHelperGetProvSignerFromChain(
        provider: *mut c_void,
        signer: u32,
        counter_signer: i32,
        counter_signer_index: u32,
    ) -> *mut c_void;
    fn WTHelperGetProvCertFromChain(signer: *mut c_void, certificate: u32)
        -> *const ProviderCertificate;
}

#[link(name = "crypt32")]
extern "system" {
    fn CertGetNameStringW(
        certificate: *const c_void,
        name_type: u32,
        flags: u32,
        attribute_oid: *const c_void,
        name: *mut u16,
        len: u32,
    ) -> u32;
}

const WTD_UI_NONE: u32 = 2;
const WTD_CHOICE_FILE: u32 = 1;
const WTD_STATEACTION_VERIFY: u32 = 1;
const WTD_STATEACTION_CLOSE: u32 = 2;
const WTD_CACHE_ONLY_URL_RETRIEVAL: u32 = 0x1000;
const WTD_DISABLE_MD2_MD4: u32 = 0x2000;
const CERT_NAME_ATTR_TYPE: u32 = 3;
const ORGANIZATION_OID: &[u8] = b"2.5.4.10\0";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Publisher {
    Azul,
    Oracle,
    Adoptium,
    Microsoft,
    Amazon,
    BellSoft,
    Ibm,
    Sap,
    RedHat,
}

impl Publisher {
    fn from_organization(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "azul systems, inc." | "azul systems inc." => Self::Azul,
            "oracle america, inc." | "oracle corporation" | "sun microsystems, inc." => Self::Oracle,
            "eclipse foundation, inc." | "eclipse foundation aisbl" | "eclipse foundation" => {
                Self::Adoptium
            }
            "microsoft corporation" => Self::Microsoft,
            "amazon.com services llc" | "amazon.com services, inc." => Self::Amazon,
            "bellsoft inc." | "bellsoft inc" => Self::BellSoft,
            "international business machines corporation" | "ibm corporation" => Self::Ibm,
            "sap se" => Self::Sap,
            "red hat, inc." => Self::RedHat,
            _ => return None,
        })
    }
}

fn signed_publisher(wide: &[u16], file: &File) -> Option<Publisher> {
    let mut action = Guid {
        data1: 0x00aa_c56b,
        data2: 0xcd44,
        data3: 0x11d0,
        data4: [0x8c, 0xc2, 0, 0xc0, 0x4f, 0xc2, 0x95, 0xee],
    };
    let mut file_info = WinTrustFileInfo {
        size: size_of::<WinTrustFileInfo>() as u32,
        path: wide.as_ptr(),
        file: file.as_raw_handle(),
        known_subject: null(),
    };
    let mut data = WinTrustData {
        size: size_of::<WinTrustData>() as u32,
        policy_data: null_mut(),
        sip_data: null_mut(),
        ui_choice: WTD_UI_NONE,
        revocation_checks: 0,
        union_choice: WTD_CHOICE_FILE,
        file_info: &mut file_info,
        state_action: WTD_STATEACTION_VERIFY,
        state_data: null_mut(),
        url_reference: null(),
        provider_flags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_DISABLE_MD2_MD4,
        ui_context: 0,
        signature_settings: null_mut(),
    };
    // 文件句柄与校验状态在整个证书读取期间有效。离线使用系统信任链和证书缓存。
    let result = unsafe {
        if WinVerifyTrust(null_mut(), &mut action, &mut data) == 0 {
            verified_organization(data.state_data)
        } else {
            None
        }
    };
    data.state_action = WTD_STATEACTION_CLOSE;
    unsafe { WinVerifyTrust(null_mut(), &mut action, &mut data) };
    result
}

unsafe fn verified_organization(state: RawHandle) -> Option<Publisher> {
    let provider = WTHelperProvDataFromStateData(state);
    if provider.is_null() {
        return None;
    }
    let signer = WTHelperGetProvSignerFromChain(provider, 0, 0, 0);
    if signer.is_null() {
        return None;
    }
    let certificate = WTHelperGetProvCertFromChain(signer, 0).as_ref()?;
    if certificate.size < size_of::<ProviderCertificate>() as u32 || certificate.context.is_null() {
        return None;
    }
    let mut name = [0u16; 128];
    let len = CertGetNameStringW(
        certificate.context,
        CERT_NAME_ATTR_TYPE,
        0,
        ORGANIZATION_OID.as_ptr().cast(),
        name.as_mut_ptr(),
        name.len() as u32,
    ) as usize;
    let end = len.checked_sub(1)?;
    let name = String::from_utf16(name.get(..end)?).ok()?;
    Publisher::from_organization(&name)
}

fn original_name_matches(wide: &[u16], expected: &str) -> Option<bool> {
    let mut handle = 0;
    let size = unsafe { crate::GetFileVersionInfoSizeW(wide.as_ptr(), &mut handle) };
    if size == 0 || size > 1024 * 1024 {
        return None;
    }
    let mut data = vec![0; size as usize];
    if unsafe { crate::GetFileVersionInfoW(wide.as_ptr(), 0, size, data.as_mut_ptr().cast()) } == 0 {
        return None;
    }
    crate::version_resource_value(&data, r"\VarFileInfo\Translation", 1)?
        .chunks_exact(4)
        .find_map(|entry| {
            let lang = u16::from_le_bytes([entry[0], entry[1]]);
            let page = u16::from_le_bytes([entry[2], entry[3]]);
            let key = format!(r"\StringFileInfo\{lang:04x}{page:04x}\OriginalFilename");
            let value = crate::version_resource_value(&data, &key, 2)?;
            let name: Vec<_> = value
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .take_while(|unit| *unit != 0)
                .collect();
            Some(String::from_utf16(&name).ok()?.eq_ignore_ascii_case(expected))
        })
}

fn verified_binary(path: &Path, expected_name: Option<&str>) -> Option<Publisher> {
    let file = open_stable_read(path).ok()?;
    let wide = crate::windows_paths::extended_path_wide(path).ok()?;
    let publisher = signed_publisher(&wide, &file)?;
    // 签名相同的其他工具改名后也不能作为 Java 启动程序或核心库。
    if expected_name.is_some_and(|expected| original_name_matches(&wide, expected) != Some(true)) {
        return None;
    }
    Some(publisher)
}

fn verified_libraries(
    directory: &Path,
    publisher: Publisher,
    required_library: Option<&str>,
) -> Option<()> {
    let mut found_required = required_library.is_none();
    for entry in fs::read_dir(directory).ok()? {
        let path = entry.ok()?.path();
        if path
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("dll"))
        {
            continue;
        }
        let name = path.file_name()?.to_str()?;
        let core = ["java.dll", "jli.dll", "jvm.dll", "jimage.dll", "verify.dll", "zip.dll"]
            .iter()
            .any(|expected| name.eq_ignore_ascii_case(expected));
        let signer = verified_binary(&path, core.then_some(name))?;
        // 发行版会随附微软 C 运行库。JDK 核心库必须来自同一发行商。
        if signer != publisher && (core || signer != Publisher::Microsoft) {
            return None;
        }
        found_required |= required_library.is_some_and(|required| name.eq_ignore_ascii_case(required));
    }
    found_required.then_some(())
}

fn local_without_redirects(path: &Path) -> bool {
    super::resolve_local_java_scan_path(path).as_deref() == Some(path)
}

pub(super) fn is_trusted_runtime(executable: &Path) -> bool {
    trusted_runtime(executable).is_some()
}

fn trusted_runtime(executable: &Path) -> Option<()> {
    let bin = executable.parent()?;
    if !executable.is_absolute()
        || !executable.file_name()?.eq_ignore_ascii_case("java.exe")
        || !bin.file_name()?.eq_ignore_ascii_case("bin")
        || !local_without_redirects(executable)
    {
        return None;
    }
    // 外置加载配置可能使 Java 进程使用当前目录签名检查未覆盖的库。
    if ["java.exe.local", "java.exe.manifest"]
        .iter()
        .any(|name| !matches!(fs::symlink_metadata(bin.join(name)), Err(error) if error.kind() == std::io::ErrorKind::NotFound))
    {
        return None;
    }
    let publisher = verified_binary(executable, Some("java.exe"))?;
    let legacy_bin = bin.parent()?.join("jre").join("bin");
    let runtime_bin = match fs::symlink_metadata(bin.join("java.dll")) {
        Ok(_) => bin,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
            && local_without_redirects(&legacy_bin) =>
        {
            legacy_bin.as_path()
        }
        Err(_) => return None,
    };
    verified_libraries(runtime_bin, publisher, Some("java.dll"))?;
    if runtime_bin != bin {
        verified_libraries(bin, publisher, None)?;
    }

    // 旧版运行时可能同时带 client 和 server，需要校验所有可选的 JVM。
    let mut has_jvm = false;
    for name in ["server", "client", "default", "zero", "openj9"] {
        let directory = runtime_bin.join(name);
        let metadata = match fs::symlink_metadata(&directory) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if !metadata.is_dir() || !local_without_redirects(&directory) {
            return None;
        }
        verified_libraries(&directory, publisher, Some("jvm.dll"))?;
        has_jvm = true;
    }
    has_jvm.then_some(())
}
