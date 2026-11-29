use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CurseForgeFileSource {
    pub(crate) project_id: u32,
    pub(crate) file_id: u32,
    pub(crate) sha1: String,
    pub(crate) file_name: String,
    pub(crate) class_id: Option<u64>,
    pub(crate) downloads: Vec<String>,
}

impl CurseForgeFileSource {
    pub(crate) fn from_platform_file(
        file: &serde_json::Value,
        project_id: u32,
        file_id: u32,
        class_id: Option<u64>,
    ) -> Option<Self> {
        if project_id == 0
            || file_id == 0
            || file["modId"].as_u64() != Some(u64::from(project_id))
            || file["id"].as_u64() != Some(u64::from(file_id))
        {
            return None;
        }
        let file_name = file["fileName"].as_str()?;
        crate::instance::safe_path_name(file_name, "CurseForge 文件名").ok()?;
        let mut source = Self {
            project_id,
            file_id,
            sha1: sha1_from_curseforge_hashes(&file["hashes"])?,
            file_name: file_name.to_string(),
            class_id,
            downloads: Vec::new(),
        };
        if let Some(url) = file["downloadUrl"].as_str() {
            source.add_platform_download(url);
        }
        Some(source)
    }

    pub(crate) fn add_platform_download(&mut self, url: &str) {
        let url = url.trim();
        if !url.is_empty() && !self.downloads.iter().any(|existing| existing == url) {
            self.downloads.push(url.to_string());
        }
    }
}

pub(crate) fn curseforge_content_class_id(directory: &str) -> Option<u64> {
    match directory.to_ascii_lowercase().as_str() {
        "mods" => Some(6),
        "resourcepacks" => Some(12),
        "shaderpacks" => Some(6552),
        _ => None,
    }
}

pub(crate) fn curseforge_source_relative_path(instance_dir: &Path, file: &Path) -> Option<String> {
    let relative = file.strip_prefix(instance_dir).ok()?;
    let file_name = relative.file_name()?.to_str()?;
    let directory = relative.parent()?.to_str()?;
    curseforge_content_class_id(directory)?;
    let safe_name = crate::instance::safe_path_name(file_name, "CurseForge 文件名").ok()?;
    Some(format!("{directory}/{safe_name}"))
}

pub(crate) fn safe_index_name(value: &str) -> String {
    // 缓存键与实例真实名称一致，不能合并首尾含全角空白的不同实例。
    value
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect()
}

pub(crate) fn curseforge_fingerprint_file_ids(item: &serde_json::Value) -> Option<(u32, u32)> {
    let file = &item["file"];
    let project_id = file["modId"]
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())?;
    let file_id = file["id"].as_u64().and_then(|id| u32::try_from(id).ok())?;
    // 返回的指纹匹配和文件对象必须指向同一个项目。
    if project_id == 0
        || file_id == 0
        || item["id"]
            .as_u64()
            .is_some_and(|id| id != u64::from(project_id))
    {
        return None;
    }
    Some((project_id, file_id))
}

pub fn sha1_from_curseforge_hashes(value: &serde_json::Value) -> Option<String> {
    value.as_array().and_then(|hashes| {
        hashes.iter().find_map(|item| {
            let algo = item["algo"].as_u64().or_else(|| item["algorithm"].as_u64());
            if algo == Some(1) {
                item["value"]
                    .as_str()
                    .map(str::trim)
                    .filter(|value| {
                        value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                    .map(str::to_ascii_lowercase)
            } else {
                None
            }
        })
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn 实例缓存名称保留首尾全角空白() {
        for name in ["实例", "\u{3000}实例", "实例\u{3000}"] {
            assert_eq!(super::safe_index_name(name), name);
        }
    }
}
