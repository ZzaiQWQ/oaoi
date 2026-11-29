//! 临时文件保存实际字节，断点记录保存各分片游标。

use crate::downloader::segment::{FileRuntimeState, Segment};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

const MAX_RESUME_BYTES: u64 = 1024 * 1024;
const MAX_RESUME_SEGMENTS: usize = 4096;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResumeState {
    version: u32,
    total: u64,
    expected_sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_sha512: Option<String>,
    source_url: String,
    final_url: String,
    etag: Option<String>,
    last_modified: Option<String>,
    segments: Vec<ResumeSegment>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResumeSegment {
    start: u64,
    cursor: u64,
    end: u64,
}

#[derive(Clone, Debug)]
pub struct ResumeIdentity {
    pub source_url: String,
    pub final_url: String,
    pub total: u64,
    pub expected_sha1: Option<String>,
    pub expected_sha512: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

pub fn save_resume_state(
    resume_path: &Path,
    state: &Arc<FileRuntimeState>,
    identity: &ResumeIdentity,
) -> Result<(), String> {
    let segments = state
        .segments
        .lock()
        .map_err(|_| "resume state lock poisoned".to_string())?;
    if segments.len() > MAX_RESUME_SEGMENTS {
        return Err("断点记录的分片数量超出限制".to_string());
    }
    let resume_segments = segments
        .iter()
        .map(|segment| ResumeSegment {
            start: segment.start,
            cursor: segment.cursor.load(Ordering::Relaxed),
            end: segment.end.load(Ordering::Relaxed),
        })
        .collect();
    let state = ResumeState {
        version: 3,
        total: state.total,
        expected_sha1: identity.expected_sha1.clone(),
        expected_sha512: identity.expected_sha512.clone(),
        source_url: identity.source_url.clone(),
        final_url: identity.final_url.clone(),
        etag: identity.etag.clone(),
        last_modified: identity.last_modified.clone(),
        segments: resume_segments,
    };
    let bytes =
        serde_json::to_vec(&state).map_err(|e| format!("serialize resume failed: {}", e))?;
    if bytes.len() as u64 > MAX_RESUME_BYTES {
        return Err("断点记录大小超出限制".to_string());
    }
    crate::downloader::fs::ensure_managed_path_safe(resume_path)?;
    let tmp = resume_path.with_extension("oaoi.dl.tmp");
    crate::downloader::fs::ensure_managed_path_safe(&tmp)?;
    let mut file = fs::File::create(&tmp).map_err(|e| format!("write resume failed: {}", e))?;
    file.write_all(&bytes)
        .map_err(|e| format!("write resume failed: {}", e))?;
    file.sync_all()
        .map_err(|e| format!("sync resume failed: {}", e))?;
    drop(file);
    replace_resume_file(&tmp, resume_path)
}

pub(super) enum CandidateResume {
    Matches(Vec<Arc<Segment>>),
    DifferentRepresentation,
    TemporarilyUnavailable,
    Unusable,
}

pub(super) fn candidate_resume_state(
    resume_path: &Path,
    part_path: &Path,
    identity: &ResumeIdentity,
) -> CandidateResume {
    read_candidate_resume_state(resume_path, part_path, identity)
        .unwrap_or(CandidateResume::Unusable)
}

fn read_candidate_resume_state(
    resume_path: &Path,
    part_path: &Path,
    identity: &ResumeIdentity,
) -> Option<CandidateResume> {
    crate::downloader::fs::ensure_managed_path_safe(part_path).ok()?;
    crate::downloader::fs::ensure_managed_path_safe(resume_path).ok()?;
    let resume = match fs::File::open(resume_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(CandidateResume::TemporarilyUnavailable),
    };
    let Ok(metadata) = resume.metadata() else {
        return Some(CandidateResume::TemporarilyUnavailable);
    };
    if !metadata.is_file() || metadata.len() > MAX_RESUME_BYTES {
        return None;
    }
    // 断点文件在读取期间也可能增长，按实际读取的字节数再次核对上限。
    let mut data = Vec::new();
    if resume.take(MAX_RESUME_BYTES + 1).read_to_end(&mut data).is_err() {
        return Some(CandidateResume::TemporarilyUnavailable);
    }
    if data.len() as u64 > MAX_RESUME_BYTES {
        return None;
    }
    let part = match fs::metadata(part_path) {
        Ok(part) => part,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(CandidateResume::TemporarilyUnavailable),
    };
    let state: ResumeState = serde_json::from_slice(&data).ok()?;
    if !part.is_file() || part.len() != state.total || !matches!(state.version, 2 | 3) {
        return None;
    }

    let matches = resume_identity_matches(&state, identity);
    let same_expected_digest = state.expected_sha1 == identity.expected_sha1
        && state.expected_sha512 == identity.expected_sha512;
    let old_strong_validator = state.etag.as_deref().is_some_and(super::probe::is_strong_etag)
        || (state.version == 3 && state.etag.is_none() && state.last_modified.is_some());
    let segments = restore_segments(state.segments, state.total)?;
    if matches {
        return Some(CandidateResume::Matches(segments));
    }
    // 无摘要时旧地址仍可能恢复。只保护有有效校验标识、确实保存过字节的断点。
    (identity.expected_sha1.is_none()
        && identity.expected_sha512.is_none()
        && same_expected_digest
        && old_strong_validator
        && segments.iter().any(|segment| segment.downloaded() > 0))
        .then_some(CandidateResume::DifferentRepresentation)
}

#[cfg(test)]
pub fn load_resume_state(
    resume_path: &Path,
    part_path: &Path,
    identity: &ResumeIdentity,
) -> Option<Vec<Arc<Segment>>> {
    match candidate_resume_state(resume_path, part_path, identity) {
        CandidateResume::Matches(segments) => Some(segments),
        _ => None,
    }
}

fn resume_identity_matches(state: &ResumeState, identity: &ResumeIdentity) -> bool {
    if state.total != identity.total
        || state.expected_sha1 != identity.expected_sha1
        || state.expected_sha512 != identity.expected_sha512
    {
        return false;
    }

    if identity.expected_sha1.is_some() || identity.expected_sha512.is_some() {
        return true;
    }

    // 强标识只在同一个下载地址的同一表示上有意义。
    if state.source_url != identity.source_url || state.final_url != identity.final_url {
        return false;
    }
    if let Some(etag) = identity
        .etag
        .as_deref()
        .filter(|etag| super::probe::is_strong_etag(etag))
    {
        return state.etag.as_deref() == Some(etag);
    }
    // 旧记录曾接受未验证的 Last-Modified，不能用它证明旧分片的身份。
    state.version == 3
        && state.etag.is_none()
        && identity.etag.is_none()
        && identity.last_modified.is_some()
        && state.last_modified == identity.last_modified
}

fn restore_segments(mut saved: Vec<ResumeSegment>, total: u64) -> Option<Vec<Arc<Segment>>> {
    if saved.len() > MAX_RESUME_SEGMENTS {
        return None;
    }
    saved.sort_by_key(|segment| segment.start);

    let mut expected_start = 0_u64;
    let mut out = Vec::new();
    for (id, segment) in saved.into_iter().enumerate() {
        if segment.start != expected_start || segment.start > segment.end || segment.end >= total {
            return None;
        }

        let next_start = segment.end.checked_add(1)?;
        if segment.cursor < segment.start || segment.cursor > next_start {
            return None;
        }

        out.push(Arc::new(Segment::new(
            id,
            segment.start,
            segment.cursor,
            segment.end,
        )));
        expected_start = next_start;
    }

    if expected_start == total {
        Some(out)
    } else {
        None
    }
}

fn replace_resume_file(tmp: &Path, resume_path: &Path) -> Result<(), String> {
    crate::downloader::fs::ensure_managed_path_safe(resume_path)?;
    // 临时状态已落盘，原子替换可让恢复任务始终读到一份完整的断点记录。
    crate::downloader::fs::replace_file_atomically(tmp, resume_path).map_err(|error| {
        let _ = fs::remove_file(tmp);
        format!("replace resume failed: {error}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::segment::{fresh_segments, FileRuntimeState};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn save_resume_state_replaces_existing_file() {
        let dir = std::env::temp_dir().join(format!(
            "oaoi-resume-replace-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|time| time.as_millis())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let resume = dir.join("file.bin.oaoi.dl");
        let identity = ResumeIdentity {
            source_url: "https://example.com/file.bin".to_string(),
            final_url: "https://example.com/file.bin".to_string(),
            total: 10,
            expected_sha1: None,
            expected_sha512: None,
            etag: None,
            last_modified: None,
        };

        let first = Arc::new(FileRuntimeState::new(
            "first".to_string(),
            10,
            fresh_segments(10),
        ));
        save_resume_state(&resume, &first, &identity).unwrap();

        let second_segments = fresh_segments(10);
        second_segments[0].cursor.store(5, Ordering::Relaxed);
        let second = Arc::new(FileRuntimeState::new(
            "second".to_string(),
            10,
            second_segments,
        ));
        save_resume_state(&resume, &second, &identity).unwrap();

        let data = fs::read(&resume).unwrap();
        let state: ResumeState = serde_json::from_slice(&data).unwrap();
        assert_eq!(state.segments[0].cursor, 5);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn load_resume_state_rejects_gapped_or_overlapped_segments() {
        let dir = std::env::temp_dir().join(format!(
            "oaoi-resume-shape-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|time| time.as_millis())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let resume = dir.join("file.bin.oaoi.dl");
        let part = dir.join("file.bin.oaoi.part");
        fs::File::create(&part).unwrap().set_len(10).unwrap();
        let identity = ResumeIdentity {
            source_url: "https://example.com/file.bin".to_string(),
            final_url: "https://example.com/file.bin".to_string(),
            total: 10,
            expected_sha1: None,
            expected_sha512: None,
            etag: None,
            last_modified: None,
        };

        write_resume_segments(
            &resume,
            vec![
                ResumeSegment {
                    start: 0,
                    cursor: 5,
                    end: 4,
                },
                ResumeSegment {
                    start: 6,
                    cursor: 6,
                    end: 9,
                },
            ],
        );
        assert!(load_resume_state(&resume, &part, &identity).is_none());

        write_resume_segments(
            &resume,
            vec![
                ResumeSegment {
                    start: 0,
                    cursor: 6,
                    end: 5,
                },
                ResumeSegment {
                    start: 5,
                    cursor: 5,
                    end: 9,
                },
            ],
        );
        assert!(load_resume_state(&resume, &part, &identity).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn load_resume_state_rejects_missing_remote_validators_without_sha1() {
        let dir = unique_test_dir("missing-validators");
        fs::create_dir_all(&dir).unwrap();
        let resume = dir.join("file.bin.oaoi.dl");
        let part = dir.join("file.bin.oaoi.part");
        fs::File::create(&part).unwrap().set_len(10).unwrap();
        let identity = ResumeIdentity {
            source_url: "https://example.com/file.bin".to_string(),
            final_url: "https://example.com/file.bin".to_string(),
            total: 10,
            expected_sha1: None,
            expected_sha512: None,
            etag: None,
            last_modified: None,
        };

        write_resume_segments(&resume, valid_resume_segments());

        assert!(load_resume_state(&resume, &part, &identity).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn load_resume_state_accepts_matching_etag_without_sha1() {
        let dir = unique_test_dir("matching-etag");
        fs::create_dir_all(&dir).unwrap();
        let resume = dir.join("file.bin.oaoi.dl");
        let part = dir.join("file.bin.oaoi.part");
        fs::File::create(&part).unwrap().set_len(10).unwrap();
        let identity = ResumeIdentity {
            source_url: "https://example.com/file.bin".to_string(),
            final_url: "https://example.com/file.bin".to_string(),
            total: 10,
            expected_sha1: None,
            expected_sha512: None,
            etag: Some("\"file-v1\"".to_string()),
            last_modified: None,
        };
        let state = ResumeState {
            version: 2,
            total: 10,
            expected_sha1: None,
            expected_sha512: None,
            source_url: identity.source_url.clone(),
            final_url: identity.final_url.clone(),
            etag: identity.etag.clone(),
            last_modified: None,
            segments: valid_resume_segments(),
        };
        fs::write(&resume, serde_json::to_vec(&state).unwrap()).unwrap();

        assert!(load_resume_state(&resume, &part, &identity).is_some());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn load_resume_state_rejects_weak_etag_without_last_modified() {
        let dir = unique_test_dir("weak-etag");
        fs::create_dir_all(&dir).unwrap();
        let resume = dir.join("file.bin.oaoi.dl");
        let part = dir.join("file.bin.oaoi.part");
        fs::File::create(&part).unwrap().set_len(10).unwrap();
        let identity = ResumeIdentity {
            source_url: "https://example.com/file.bin".to_string(),
            final_url: "https://example.com/file.bin".to_string(),
            total: 10,
            expected_sha1: None,
            expected_sha512: None,
            etag: Some("W/\"file-v1\"".to_string()),
            last_modified: None,
        };
        let state = ResumeState {
            version: 2,
            total: 10,
            expected_sha1: None,
            expected_sha512: None,
            source_url: identity.source_url.clone(),
            final_url: identity.final_url.clone(),
            etag: identity.etag.clone(),
            last_modified: None,
            segments: valid_resume_segments(),
        };
        fs::write(&resume, serde_json::to_vec(&state).unwrap()).unwrap();

        assert!(load_resume_state(&resume, &part, &identity).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn 断点记录拒绝超限字节和过多分片() {
        let dir = unique_test_dir("limits");
        fs::create_dir(&dir).unwrap();
        let resume = dir.join("file.bin.oaoi.dl");
        let part = dir.join("file.bin.oaoi.part");
        let mut identity = ResumeIdentity {
            source_url: "https://example.invalid/file.bin".to_string(),
            final_url: "https://example.invalid/file.bin".to_string(),
            total: 10,
            expected_sha1: None,
            expected_sha512: None,
            etag: Some("\"v1\"".to_string()),
            last_modified: None,
        };
        let mut state = ResumeState {
            version: 3,
            total: identity.total,
            expected_sha1: None,
            expected_sha512: None,
            source_url: identity.source_url.clone(),
            final_url: identity.final_url.clone(),
            etag: identity.etag.clone(),
            last_modified: None,
            segments: valid_resume_segments(),
        };
        fs::File::create(&part).unwrap().set_len(state.total).unwrap();
        let mut bytes = serde_json::to_vec(&state).unwrap();
        bytes.resize(MAX_RESUME_BYTES as usize + 1, b' ');
        fs::write(&resume, &bytes).unwrap();
        assert!(matches!(candidate_resume_state(&resume, &part, &identity), CandidateResume::Unusable));

        state.total = MAX_RESUME_SEGMENTS as u64 + 1;
        state.segments = (0..state.total).map(|offset| ResumeSegment {
            start: offset,
            cursor: offset,
            end: offset,
        }).collect();
        identity.total = state.total;
        fs::File::create(&part).unwrap().set_len(state.total).unwrap();
        fs::write(&resume, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(matches!(candidate_resume_state(&resume, &part, &identity), CandidateResume::Unusable));
        let resolved = dir.canonicalize().unwrap();
        assert_eq!(resolved.parent(), Some(std::env::temp_dir().canonicalize().unwrap().as_path()));
        fs::remove_dir_all(resolved).unwrap();
    }

    fn valid_resume_segments() -> Vec<ResumeSegment> {
        vec![ResumeSegment {
            start: 0,
            cursor: 5,
            end: 9,
        }]
    }

    fn unique_test_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "oaoi-resume-{label}-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ))
    }

    fn write_resume_segments(resume: &Path, segments: Vec<ResumeSegment>) {
        let state = ResumeState {
            version: 2,
            total: 10,
            expected_sha1: None,
            expected_sha512: None,
            source_url: "https://example.com/file.bin".to_string(),
            final_url: "https://example.com/file.bin".to_string(),
            etag: None,
            last_modified: None,
            segments,
        };
        fs::write(resume, serde_json::to_vec(&state).unwrap()).unwrap();
    }
}
