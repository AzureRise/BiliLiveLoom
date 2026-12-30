//! Shared parsing and queue identity for Bilibili download requests.

use crate::models::{DownloadSpec, TaskSpec, validate_spec};
use url::Url;

pub const MAX_DOWNLOAD_BATCH: usize = 100;

pub fn parse_download_url(input: &str) -> Result<Url, String> {
    let input = input.trim();
    if input.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("下载链接不能包含空白或控制字符".into());
    }
    let url = Url::parse(input).map_err(|_| "请输入有效的 HTTP 或 HTTPS 下载链接".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("下载链接需使用 HTTP 或 HTTPS".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("下载链接不能包含账号或密码".into());
    }
    if !url.host_str().is_some_and(|host| {
        matches!(host, "bilibili.com" | "b23.tv") || host.ends_with(".bilibili.com")
    }) {
        return Err("当前仅支持 B 站视频、直播回放及 b23.tv 短链接".into());
    }
    if url.path() == "/" && url.query().is_none() {
        return Err("请复制具体的视频或直播回放链接".into());
    }
    Ok(url)
}

#[cfg(test)]
#[derive(Debug)]
struct DownloadBatchItem {
    pub line: usize,
    pub spec: DownloadSpec,
}

/// A row can override the form's default selection with a tab and a P range.
/// An explicit range on a row overrides the form's "all pages" switch.
pub fn download_batch_rows(template: &DownloadSpec) -> Vec<(usize, Result<DownloadSpec, String>)> {
    let mut items = Vec::new();
    for (index, text) in template.url.lines().enumerate() {
        let text = text.trim();
        if text.is_empty() { continue; }
        let line = index + 1;
        if items.len() == MAX_DOWNLOAD_BATCH {
            items.push((line, Err(format!("一次最多可添加 {MAX_DOWNLOAD_BATCH} 条下载链接"))));
            break;
        }
        let row = (|| {
            let (url, pages) = text.find(char::is_whitespace)
                .map_or((text, None), |end| (&text[..end], Some(text[end..].trim())));
            let mut spec = template.clone();
            spec.url = url.to_owned();
            if let Some(pages) = pages {
                if spec.audio_only || spec.cover_only {
                    return Err("仅视频和字幕支持指定分 P 范围".into());
                }
                spec.pages = pages.chars().filter(|ch| !ch.is_whitespace()).collect();
                spec.all_pages = false;
            }
            validate_spec(&TaskSpec::Download(spec.clone()))?;
            Ok(spec)
        })();
        items.push((line, row));
    }
    items
}

#[cfg(test)]
fn parse_download_batch(template: &DownloadSpec) -> Result<Vec<DownloadBatchItem>, String> {
    download_batch_rows(template).into_iter().map(|(line, row)| {
        row.map(|spec| DownloadBatchItem { line, spec })
            .map_err(|error| format!("第 {line} 行 {error}"))
    }).collect()
}

fn normalized_url(input: &str) -> String {
    let Ok(mut url) = parse_download_url(input) else { return input.trim().to_owned() };
    // Only known tracking metadata is ignored. Page, episode, and replay
    // identifiers remain meaningful even when the surrounding URL matches.
    let pairs: Vec<_> = url.query_pairs()
        .filter(|(key, _)| !matches!(key.as_ref(), "spm_id_from" | "vd_source" | "share_source"
            | "share_medium" | "share_plat" | "share_session_id" | "share_tag" | "timestamp"))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    if !pairs.is_empty() {
        url.query_pairs_mut().extend_pairs(&pairs);
    }
    url.set_fragment(None);
    if url.path().starts_with("/video/") && matches!(url.host_str(), Some("bilibili.com" | "m.bilibili.com" | "www.bilibili.com")) {
        let _ = url.set_host(Some("www.bilibili.com"));
        let _ = url.set_scheme("https");
        let path = url.path().trim_end_matches('/').to_owned();
        url.set_path(&path);
    }
    url.into()
}

pub fn same_download_request(left: &DownloadSpec, right: &DownloadSpec) -> bool {
    fn identity(spec: &DownloadSpec) -> DownloadSpec {
        let mut spec = spec.clone();
        spec.url = normalized_url(&spec.url);
        let folder = std::path::Path::new(spec.output_dir.trim());
        let folder = std::fs::canonicalize(folder)
            .or_else(|_| std::path::absolute(folder))
            .unwrap_or_else(|_| folder.to_path_buf());
        spec.output_dir = folder.to_string_lossy().into_owned();
        if cfg!(windows) {
            spec.output_dir = spec.output_dir.replace('/', "\\").to_lowercase();
        }
        spec.pages.retain(|c| !c.is_whitespace());
        spec
    }
    identity(left) == identity(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(input: &str) -> DownloadSpec {
        DownloadSpec {
            url: input.into(),
            output_dir: "out".into(),
            account: String::new(),
            account_id: "anonymous".into(),
            quality: "best".into(),
            all_pages: false,
            audio_only: false,
            cover_only: false,
            subtitle_only: false,
            subtitle_lang: String::new(),
            pages: "2-4".into(),
        }
    }

    #[test]
    fn batch_accepts_shared_pages_and_per_row_overrides() {
        let items = parse_download_batch(&template(
            "https://www.bilibili.com/video/BV1GJ411x7h7\n\nhttps://b23.tv/short\t1-3, 5",
        )).unwrap();
        assert_eq!((items[0].line, items[0].spec.pages.as_str()), (1, "2-4"));
        assert_eq!((items[1].line, items[1].spec.pages.as_str()), (3, "1-3,5"));
        assert!(parse_download_batch(&template("https://b23.tv/short\t3-1")).unwrap_err().contains("第 1 行"));
    }

    #[test]
    fn queue_identity_ignores_tracking_but_preserves_parts_and_host_boundaries() {
        let normal = template("https://www.bilibili.com/video/BV1GJ411x7h7/?p=2");
        let shared = template("http://m.bilibili.com/video/BV1GJ411x7h7?vd_source=test&p=2");
        assert!(same_download_request(&normal, &shared));
        assert!(!same_download_request(&normal, &template("https://www.bilibili.com/video/BV1GJ411x7h7?p=3")));
        assert!(!same_download_request(&normal, &DownloadSpec { pages: "5".into(), ..normal.clone() }));
        assert!(parse_download_url("https://bilibili.com.example.org/video/example").is_err());
        assert!(parse_download_url("https://b23.tv:secret@example.org/").is_err());
    }
}
