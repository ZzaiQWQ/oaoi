pub(crate) fn ordered_mod_download_urls(
    urls: impl IntoIterator<Item = String>, use_mirror: bool, has_digest: bool,
) -> Vec<String> {
    if !has_digest {
        // 无平台摘要时，仅接受平台的 HTTPS CDN。
        let mut originals = Vec::new();
        append_unique_urls(&mut originals, urls.into_iter().filter(|value| {
            reqwest::Url::parse(value.trim()).is_ok_and(|url| {
                crate::downloader::request::is_platform_cdn_url(&url)
            })
        }));
        return originals;
    }
    let (mirrors, officials): (Vec<_>, Vec<_>) = with_mod_mirrors(urls).into_iter().partition(|url|
        reqwest::Url::parse(url).is_ok_and(|url| url.host_str() == Some("mod.mcimirror.top")));
    if use_mirror {
        mirrors.into_iter().chain(officials).collect()
    } else {
        officials.into_iter().chain(mirrors).collect()
    }
}

pub fn with_mod_mirrors<I>(urls: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let mut official_seen = std::collections::HashSet::new();
    let mut mirror_seen = std::collections::HashSet::new();
    let mut officials = Vec::new();
    let mut mirrors = Vec::new();

    for url in urls {
        let url = url.trim().to_string();
        if url.is_empty() {
            continue;
        }
        push_unique(&mut officials, &mut official_seen, url.clone());
        if let Some(mirror) = mirror_mod_file_url(&url) {
            push_unique(&mut mirrors, &mut mirror_seen, mirror);
        }
    }

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for url in officials {
        push_unique(&mut out, &mut seen, url);
    }
    for url in mirrors {
        push_unique(&mut out, &mut seen, url);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn 摘要缺失时忽略直返镜像与第三方地址() {
        let official = "https://edge.forgecdn.net/files/100/12/mod.jar";
        let mirror = "https://mod.mcimirror.top/files/100/12/mod.jar";
        let urls = vec![mirror.to_string(), "https://download.example/mod.jar".into(), official.to_string()];
        for prefer_mirror in [true, false] {
            assert_eq!(super::ordered_mod_download_urls(urls.clone(), prefer_mirror, false), [official]);
        }
        assert_eq!(super::ordered_mod_download_urls(urls, true, true)[0], mirror);
    }
}

pub fn append_unique_urls<I>(out: &mut Vec<String>, urls: I)
where
    I: IntoIterator<Item = String>,
{
    let mut seen: std::collections::HashSet<String> = out.iter().cloned().collect();
    for url in urls {
        push_unique(out, &mut seen, url.trim().to_string());
    }
}

fn push_unique(out: &mut Vec<String>, seen: &mut std::collections::HashSet<String>, url: String) {
    if !url.is_empty() && seen.insert(url.clone()) {
        out.push(url);
    }
}

fn mirror_mod_file_url(url: &str) -> Option<String> {
    const RULES: [(&str, &str); 8] = [
        ("https://cdn.modrinth.com/", "https://mod.mcimirror.top/"),
        ("http://cdn.modrinth.com/", "https://mod.mcimirror.top/"),
        ("https://edge.forgecdn.net/", "https://mod.mcimirror.top/"),
        ("http://edge.forgecdn.net/", "https://mod.mcimirror.top/"),
        (
            "https://mediafilez.forgecdn.net/",
            "https://mod.mcimirror.top/",
        ),
        (
            "http://mediafilez.forgecdn.net/",
            "https://mod.mcimirror.top/",
        ),
        ("https://media.forgecdn.net/", "https://mod.mcimirror.top/"),
        ("http://media.forgecdn.net/", "https://mod.mcimirror.top/"),
    ];

    for (from, to) in RULES {
        if let Some(rest) = url.strip_prefix(from) {
            return Some(format!("{}{}", to, rest));
        }
    }

    None
}
