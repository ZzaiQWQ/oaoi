/// 词库条目格式为简写、中文名、英文名，以竖线分隔。
#[derive(Clone)]
pub struct ModCnEntry {
    pub abbr: String,
    pub cn_name: String,
    pub en_name: String,
}

static MODCN_CACHE: std::sync::OnceLock<Vec<ModCnEntry>> = std::sync::OnceLock::new();

const MODCN_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/modcn_data.gz"));

fn clean_modcn_field(value: &str) -> String {
    value
        .replace('\u{1f50d}', "")
        .replace('\u{fe0f}', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

pub fn load_modcn() -> &'static Vec<ModCnEntry> {
    MODCN_CACHE.get_or_init(|| {
        use flate2::read::GzDecoder;
        use std::io::Read;
        let mut decoder = GzDecoder::new(MODCN_GZ);
        let mut content = String::new();
        if decoder.read_to_string(&mut content).is_err() {
            eprintln!("[modcn] gzip 解压失败");
            return Vec::new();
        }
        let mut entries = Vec::new();
        for line in content.trim_start_matches('\u{feff}').lines() {
            let parts: Vec<&str> = line.splitn(3, '|').collect();
            if parts.len() >= 2 {
                entries.push(ModCnEntry {
                    abbr: clean_modcn_field(parts.first().unwrap_or(&"")),
                    cn_name: clean_modcn_field(parts.get(1).unwrap_or(&"")),
                    en_name: clean_modcn_field(parts.get(2).unwrap_or(&"")),
                });
            }
        }
        eprintln!("[modcn] 加载 {} 条模组数据 (gzip embedded)", entries.len());
        entries
    })
}

pub fn contains_chinese(s: &str) -> bool {
    s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

fn char_overlap_score(query: &str, target: &str) -> i32 {
    if query.is_empty() || target.is_empty() {
        return 0;
    }
    // 重复字只参与一次匹配，避免“哈哈哈改”因重复的“哈”被高估。
    let query_chars: std::collections::HashSet<char> = query.chars().collect();
    let matched = query_chars.iter().filter(|c| target.contains(**c)).count();
    (matched as f64 / query_chars.len() as f64 * 100.0) as i32
}

pub fn search_modcn_fuzzy(query: &str, entries: &[ModCnEntry]) -> Vec<(String, String, i32)> {
    let query_lower = query.to_lowercase();
    let mut matches: Vec<(String, String, i32)> = Vec::new();
    let mut positions = std::collections::HashMap::<String, usize>::new();

    for entry in entries {
        let cn_lower = entry.cn_name.to_lowercase();
        let abbr_lower = entry.abbr.to_lowercase();

        if cn_lower.is_empty() && abbr_lower.is_empty() {
            continue;
        }

        let score =
            if !abbr_lower.is_empty() && abbr_lower == query_lower { 200 }
            else if !cn_lower.is_empty() && cn_lower == query_lower { 200 }
            else if !cn_lower.is_empty() && (cn_lower.contains(&query_lower) || query_lower.contains(&cn_lower)) {
                if cn_lower.starts_with(&query_lower) { 180 } else { 160 }
            }
            else if !cn_lower.is_empty() {
                let overlap = char_overlap_score(&query_lower, &cn_lower);
                // 查询越短，匹配阈值越高。
                let unique_query_len = query_lower
                    .chars()
                    .collect::<std::collections::HashSet<_>>()
                    .len();
                let min_overlap = match unique_query_len {
                    0..=2 => 80,
                    3 => 60,
                    _ => 40,
                };
                if overlap >= min_overlap { 100 + overlap } else { 0 }
            }
            else { 0 };

        let en = if entry.en_name.is_empty() {
            entry.cn_name.clone()
        } else {
            entry.en_name.clone()
        };
        if score > 0 && !en.is_empty() {
            let key = en.to_lowercase();
            if let Some(&index) = positions.get(&key) {
                // 同一英文名可能有多个译名，保留最高分；同分和排序位置沿用首次匹配。
                if score > matches[index].2 {
                    matches[index] = (en, entry.cn_name.clone(), score);
                }
            } else {
                positions.insert(key, matches.len());
                matches.push((en, entry.cn_name.clone(), score));
            }
        }
    }

    matches.sort_by(|a, b| b.2.cmp(&a.2));
    matches.truncate(20);
    eprintln!(
        "[fuzzy] '{}' -> {} 个匹配: {:?}",
        query,
        matches.len(),
        matches
            .iter()
            .take(5)
            .map(|(en, cn, s)| format!("{}({}) s:{}", en, cn, s))
            .collect::<Vec<_>>()
    );
    matches
}

#[cfg(test)]
mod tests {
    use super::{char_overlap_score, load_modcn, search_modcn_fuzzy, ModCnEntry};

    #[test]
    fn 中文重复查询字符只计算一次() {
        assert_eq!(char_overlap_score("哈哈哈改", "哈哈"), 50);
        assert_eq!(char_overlap_score("改改改", "修改"), 100);
    }

    #[test]
    fn 重复字符不会抬高模糊匹配分数() {
        let entries = vec![ModCnEntry {
            abbr: String::new(),
            cn_name: "哈测".to_string(),
            en_name: "Laugh".to_string(),
        }];
        assert!(search_modcn_fuzzy("哈哈改", &entries).is_empty());
    }

    fn entry(abbr: &str, cn_name: &str, en_name: &str) -> ModCnEntry {
        ModCnEntry {
            abbr: abbr.to_string(),
            cn_name: cn_name.to_string(),
            en_name: en_name.to_string(),
        }
    }

    #[test]
    fn 同英文别名保留最高分且忽略大小写重复() {
        let entries = vec![
            entry("", "全能工具", "OmniTools"),
            entry("", "万用工具", "OMNITOOLS"),
            entry("万用工具", "同分译名", "omnitools"),
            entry("", "世界万用工具", "OmniTools"),
        ];
        assert_eq!(
            search_modcn_fuzzy("万用工具", &entries),
            vec![("OMNITOOLS".to_string(), "万用工具".to_string(), 200)]
        );
    }

    #[test]
    fn 提升别名分数后同分候选仍按首次匹配顺序排列() {
        let entries = vec![
            entry("", "全能工具", "First"),
            entry("", "万用工具", "Second"),
            entry("", "万用工具", "First"),
            entry("", "万用工具", "Third"),
        ];
        let matches = search_modcn_fuzzy("万用工具", &entries);
        assert_eq!(
            matches
                .iter()
                .map(|item| item.0.as_str())
                .collect::<Vec<_>>(),
            ["First", "Second", "Third"]
        );
    }

    #[test]
    fn 后出现的精确别名在二十项截断前提升且不占重复名额() {
        let mut entries = vec![entry("", "全能工具", "OmniTools")];
        for index in 0..20 {
            entries.push(entry(
                "",
                &format!("万用工具附件{index}"),
                &format!("Addon{index}"),
            ));
        }
        entries.push(entry("", "万用工具", "OmniTools"));
        let matches = search_modcn_fuzzy("万用工具", &entries);
        assert_eq!(matches.len(), 20);
        assert_eq!(
            matches[0],
            ("OmniTools".to_string(), "万用工具".to_string(), 200)
        );
        assert_eq!(matches[19].0, "Addon18");
        assert_eq!(
            matches.iter().filter(|item| item.0 == "OmniTools").count(),
            1
        );
    }

    #[test]
    fn 真实词库的万用工具进入前十二个英文搜索词() {
        let entries = load_modcn();
        assert!(entries
            .iter()
            .any(|entry| { entry.cn_name == "万用工具" && entry.en_name == "OmniTools" }));
        let matches = search_modcn_fuzzy("万用工具", entries);
        // 在线搜索只采用前十二个翻译词，精确译名必须在该截断之前恢复。
        assert!(matches
            .iter()
            .take(12)
            .any(|item| { item.0 == "OmniTools" && item.1 == "万用工具" && item.2 == 200 }));
    }
}
