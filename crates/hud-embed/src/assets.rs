use rust_embed::RustEmbed;
use std::borrow::Cow;

#[derive(RustEmbed)]
#[folder = "../../ui/"]
struct UiAssets;

pub struct Asset {
    pub bytes: Cow<'static, [u8]>,
    pub mime: &'static str,
}

/// 规范化请求路径并读取内嵌的 Magpie HUD 前端资产。
/// 拒绝包含 `..` 或反斜杠的路径穿越请求；空路径和 `/` 默认映射到 `index.html`。
pub fn get(raw_path: &str) -> Option<Asset> {
    let trimmed = raw_path
        .split('?')
        .next()
        .unwrap_or("")
        .trim_start_matches('/');
    let rel = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };
    if rel.contains('\\')
        || rel
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    let file = UiAssets::get(rel)?;
    let mime = mime_for_path(rel);
    Some(Asset {
        bytes: file.data,
        mime,
    })
}

fn mime_for_path(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".html") || lower.ends_with(".htm") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if lower.ends_with(".js") || lower.ends_with(".mjs") {
        "application/javascript; charset=utf-8"
    } else if lower.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".woff2") {
        "font/woff2"
    } else if lower.ends_with(".ico") {
        "image/x-icon"
    } else {
        mime_guess::from_path(path)
            .first_raw()
            .unwrap_or("application/octet-stream")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_index_and_rejects_traversal() {
        let root = get("/").expect("index.html should exist");
        assert_eq!(root.mime, "text/html; charset=utf-8");
        assert!(!root.bytes.is_empty());

        let js = get("/data-client.js?v=1.0.54").expect("data-client.js should exist");
        assert_eq!(js.mime, "application/javascript; charset=utf-8");

        assert!(get("/../Cargo.toml").is_none());
        assert!(get("/icons/../../Cargo.toml").is_none());
        assert!(get("/icons\\magpie.svg").is_none());
    }
}
