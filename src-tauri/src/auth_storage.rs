use base64::{engine::general_purpose::STANDARD, Engine as _};

const ACCOUNT_STORAGE_PREFIX: &str = "oaoi-dpapi-v1:";

#[tauri::command]
pub(crate) async fn protect_ms_accounts(
    startup: tauri::State<'_, crate::UpdateStartupConfirmation>,
    accounts_json: String,
) -> Result<String, String> {
    if startup.update_pending() {
        return Err("启动器正在确认更新，请稍后再保存账号。".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || protect_accounts(&accounts_json))
        .await
        .map_err(|_| "保护正版账号的任务未完成，请重试。".to_string())?
}

#[tauri::command]
pub(crate) async fn unprotect_ms_accounts(protected_accounts: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || unprotect_accounts(&protected_accounts))
        .await
        .map_err(|_| "读取受保护的正版账号失败，请重试。".to_string())?
}

fn validate_account_json(json: &str) -> Result<(), String> {
    // 兼容旧版账号的字段、顺序和选中索引，仅验证顶层数组。
    if serde_json::from_str::<Vec<serde::de::IgnoredAny>>(json).is_err() {
        return Err("正版账号列表格式无效，无法保存或读取。".to_string());
    }
    Ok(())
}

fn protect_accounts(json: &str) -> Result<String, String> {
    validate_account_json(json)?;
    let encrypted = platform::protect(json.as_bytes())?;
    Ok(format!(
        "{ACCOUNT_STORAGE_PREFIX}{}",
        STANDARD.encode(encrypted)
    ))
}

fn unprotect_accounts(protected: &str) -> Result<String, String> {
    let encoded = protected
        .strip_prefix(ACCOUNT_STORAGE_PREFIX)
        .ok_or("受保护的正版账号版本无法识别。")?;
    let encrypted = STANDARD
        .decode(encoded)
        .map_err(|_| "受保护的正版账号格式无效，原记录已保留。".to_string())?;
    let json = String::from_utf8(platform::unprotect(&encrypted)?)
        .map_err(|_| "受保护的正版账号不是有效的 UTF-8，原记录已保留。".to_string())?;
    validate_account_json(&json)?;
    Ok(json)
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        size: u32,
        data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            input: *const DataBlob,
            description: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *const c_void,
            flags: u32,
            output: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            input: *const DataBlob,
            description: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *const c_void,
            flags: u32,
            output: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    struct OwnedBlob(DataBlob);

    impl Drop for OwnedBlob {
        fn drop(&mut self) {
            if !self.0.data.is_null() {
                // DPAPI 缓冲区由 LocalFree 释放。
                unsafe { LocalFree(self.0.data.cast()) };
            }
        }
    }

    pub(super) fn protect(bytes: &[u8]) -> Result<Vec<u8>, String> {
        transform(bytes, true)
    }

    pub(super) fn unprotect(bytes: &[u8]) -> Result<Vec<u8>, String> {
        transform(bytes, false)
    }

    fn transform(bytes: &[u8], protecting: bool) -> Result<Vec<u8>, String> {
        let input = DataBlob {
            size: u32::try_from(bytes.len()).map_err(|_| "正版账号列表超出系统保护范围。")?,
            data: bytes.as_ptr().cast_mut(),
        };
        let mut output = OwnedBlob(DataBlob {
            size: 0,
            data: null_mut(),
        });
        let success = unsafe {
            // 凭据由当前 Windows 用户保护，操作不弹出系统提示。
            if protecting {
                CryptProtectData(
                    &input,
                    null(),
                    null(),
                    null_mut(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output.0,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    null_mut(),
                    null(),
                    null_mut(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output.0,
                )
            }
        };
        if success == 0 || output.0.data.is_null() || output.0.size == 0 {
            let operation = if protecting {
                "保护正版账号"
            } else {
                "解封正版账号"
            };
            return Err(format!(
                "Windows 无法{operation}，请确认当前 Windows 用户后重试。"
            ));
        }
        Ok(unsafe { std::slice::from_raw_parts(output.0.data, output.0.size as usize) }.to_vec())
    }
}

#[cfg(not(windows))]
mod platform {
    pub(super) fn protect(_: &[u8]) -> Result<Vec<u8>, String> {
        Err("此系统无法使用 Windows 账号凭据保护。".to_string())
    }

    pub(super) fn unprotect(_: &[u8]) -> Result<Vec<u8>, String> {
        Err("此系统无法使用 Windows 账号凭据保护。".to_string())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn 账号保护保留旧数据结构并拒绝损坏密文() {
        let accounts = r#"[{"name":"验证用账号","access_token":"access-fixture","refresh_token":"refresh-fixture"},null]"#;
        let protected = protect_accounts(accounts).unwrap();
        assert!(protected.starts_with(ACCOUNT_STORAGE_PREFIX));
        assert!(!protected.contains("refresh-fixture"));
        assert_eq!(unprotect_accounts(&protected).unwrap(), accounts);

        let mut bytes = STANDARD
            .decode(&protected[ACCOUNT_STORAGE_PREFIX.len()..])
            .unwrap();
        let last = bytes.last_mut().unwrap();
        *last ^= 1;
        let damaged = format!("{ACCOUNT_STORAGE_PREFIX}{}", STANDARD.encode(bytes));
        assert!(unprotect_accounts(&damaged).is_err());
        assert!(unprotect_accounts(accounts).is_err());
        assert!(protect_accounts("{}").is_err());
    }
}
