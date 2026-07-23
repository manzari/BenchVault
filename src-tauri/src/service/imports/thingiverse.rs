//! Thingiverse importer for `thing:NNN` URLs. The flow is:
//!   1. Fetch the public HTML page and parse the embedded JSON-LD `Product` block for
//!      title/author/license/cover-image.
//!   2. If a Thingiverse API token is configured (settings key `thingiverse.api_token`),
//!      call `api.thingiverse.com` to list and download the thing's files.
//!   3. Without a token, the object is still created with metadata + cover image; the
//!      caller is told no files were downloaded so the UI can prompt for a token.

use std::path::PathBuf;

use serde::Deserialize;
use sqlx::SqlitePool;

use crate::domain::{CreateObjectInput, FolderId};
use crate::library::Library;
use crate::service::{self, ServiceError, ServiceResult};

use super::http::{download_to, http_client, http_err};
use super::{ImportSource, UrlImportReport};

pub fn parse_thing_id(url: &str) -> Option<u64> {
    // Accept thing:NNN, /thing:NNN/..., /things/NNN. Be conservative — only Some when confident.
    let lower = url.trim();
    if let Some(re_match) = regex::Regex::new(r"thing:(\d+)").ok().and_then(|re| {
        re.captures(lower).and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
    }) {
        return re_match.parse().ok();
    }
    if let Some(re_match) = regex::Regex::new(r"/things/(\d+)").ok().and_then(|re| {
        re.captures(lower).and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
    }) {
        return re_match.parse().ok();
    }
    None
}

pub async fn import(
    pool: &SqlitePool,
    library: &Library,
    thing_id: u64,
    folder_id: Option<FolderId>,
) -> ServiceResult<UrlImportReport> {
    let client = http_client()?;
    let meta = fetch_metadata(&client, thing_id).await?;
    let token = super::get_thingiverse_token(pool).await?;

    // Stage downloads in a temp dir; tempdir is dropped (and removed) at the end of this fn.
    let staging = tempfile::Builder::new()
        .prefix("gcf-thingiverse-")
        .tempdir()
        .map_err(ServiceError::Io)?;

    // Cover image first so the object has a thumbnail even if file downloads fail.
    let cover_local = if let Some(cover_url) = meta.cover_image_url.as_deref() {
        let mut got = download_to(&client, cover_url, staging.path(), "cover.jpg").await;
        // resize.thingiverse.com 404s on some assets even though the underlying
        // CDN file is fine — retry with the origin URL it was wrapping.
        if got.is_err() {
            if let Some(origin) = unwrap_resize_proxy(cover_url) {
                got = download_to(&client, &origin, staging.path(), "cover.jpg").await;
            }
        }
        match got {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("[thingiverse] cover download failed: {e}");
                None
            }
        }
    } else {
        None
    };

    // Fetch file list if we have a token. Without one, we still create the object with
    // metadata + cover, and tell the caller a token is required for file downloads.
    let mut model_paths: Vec<PathBuf> = Vec::new();
    let mut skipped: u32 = 0;
    let mut warning: Option<String> = None;
    let auth_required;

    match token.as_deref() {
        Some(tok) => {
            auth_required = false;
            match fetch_files(&client, tok, thing_id).await {
                Ok(files) => {
                    for file in files {
                        let dl = file.download_url.as_deref().unwrap_or(&file.public_url);
                        if dl.is_empty() {
                            continue;
                        }
                        if !is_supported_model_file(&file.name) {
                            skipped += 1;
                            continue;
                        }
                        match download_to(&client, dl, staging.path(), &file.name).await {
                            Ok(p) => model_paths.push(p),
                            Err(e) => {
                                eprintln!("[thingiverse] file '{}' download failed: {e}", file.name);
                                skipped += 1;
                            }
                        }
                    }
                }
                Err(e) => {
                    warning = Some(format!("Could not list Thingiverse files: {e}"));
                }
            }
        }
        None => {
            auth_required = true;
            warning = Some(
                "No Thingiverse API token configured — imported metadata + cover only. \
                 Add a token in Settings to download files."
                    .to_string(),
            );
        }
    }

    let stl_paths: Vec<String> = model_paths
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    let cover_image_path = cover_local.as_ref().map(|p| p.to_string_lossy().to_string());

    let object = service::objects::create_with_files(
        pool,
        library,
        CreateObjectInput {
            name: meta.title.clone(),
            folder_id,
            notes: None,
            source_url: Some(meta.source_url.clone()),
            author: meta.author.clone(),
            license: meta.license.clone(),
            stl_paths,
            cover_image_path,
        },
    )
    .await?;

    Ok(UrlImportReport {
        model_files_imported: model_paths.len() as u32,
        cover_imported: cover_local.is_some(),
        files_skipped: skipped,
        auth_required,
        warning,
        source: ImportSource::Thingiverse,
        object,
    })
}

#[derive(Debug, Clone)]
struct ThingMeta {
    #[allow(dead_code)]
    thing_id: u64,
    title: String,
    author: Option<String>,
    license: Option<String>,
    cover_image_url: Option<String>,
    source_url: String,
}

async fn fetch_metadata(client: &reqwest::Client, thing_id: u64) -> ServiceResult<ThingMeta> {
    let url = format!("https://www.thingiverse.com/thing:{thing_id}");
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(http_err)?
        .error_for_status()
        .map_err(http_err)?;
    let html = resp.text().await.map_err(http_err)?;

    let json_ld = extract_product_json_ld(&html);

    let title = json_ld
        .as_ref()
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .or_else(|| extract_meta_property(&html, "og:title"))
        .unwrap_or_else(|| format!("thing:{thing_id}"));

    let author = json_ld.as_ref().and_then(|v| {
        v.get("brand")
            .and_then(|b| b.get("name"))
            .and_then(|n| n.as_str())
            .map(str::to_string)
    });

    let license = json_ld.as_ref().and_then(|v| {
        v.pointer("/mainEntityOfPage/license")
            .and_then(|l| l.as_str())
            .map(str::to_string)
    });

    let cover_image_url = json_ld
        .as_ref()
        .and_then(|v| v.get("thumbnailUrl").and_then(|t| t.as_str()).map(str::to_string))
        .or_else(|| extract_meta_property(&html, "og:image"))
        .map(|s| decode_html_entities(&s));

    Ok(ThingMeta {
        thing_id,
        title: decode_html_entities(&title),
        author: author.map(|s| decode_html_entities(&s)),
        license,
        cover_image_url,
        source_url: url,
    })
}

#[derive(Debug, Deserialize)]
struct ThingiverseFile {
    name: String,
    /// CDN URL the public web frontend embeds.
    #[serde(default)]
    public_url: String,
    /// Authenticated download URL — only present when the API call is authorized.
    #[serde(default)]
    download_url: Option<String>,
}

async fn fetch_files(
    client: &reqwest::Client,
    token: &str,
    thing_id: u64,
) -> Result<Vec<ThingiverseFile>, String> {
    let url = format!("https://api.thingiverse.com/things/{thing_id}/files");
    let resp = client
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("API {status}: {}", body.chars().take(200).collect::<String>()));
    }
    resp.json().await.map_err(|e| e.to_string())
}

/// `https://resize.thingiverse.com/?url=https://cdn…/x.png&w=628…` → the `url=` value.
/// Returns None for anything that isn't a resize-proxy URL.
fn unwrap_resize_proxy(url: &str) -> Option<String> {
    if !url.contains("resize.thingiverse.com") {
        return None;
    }
    let after = url.split("url=").nth(1)?;
    let inner = after.split("&w=").next().unwrap_or(after);
    let inner = inner.split("&h=").next().unwrap_or(inner);
    if inner.starts_with("http") {
        Some(inner.to_string())
    } else {
        None
    }
}

fn is_supported_model_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".stl") || lower.ends_with(".3mf") || lower.ends_with(".obj")
}

/// Walk every `<script type="application/ld+json">` block and return the first JSON object
/// whose `@type` is `Product`. Thingiverse pages have two such blocks; only one is the thing.
fn extract_product_json_ld(html: &str) -> Option<serde_json::Value> {
    let re = regex::Regex::new(
        r#"(?is)<script[^>]*type=['"]application/ld\+json['"][^>]*>(.*?)</script>"#,
    )
    .ok()?;
    for cap in re.captures_iter(html) {
        let body = cap.get(1)?.as_str().trim();
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
            if v.get("@type").and_then(|t| t.as_str()) == Some("Product") {
                return Some(v);
            }
        }
    }
    None
}

fn extract_meta_property(html: &str, property: &str) -> Option<String> {
    let pat1 = regex::Regex::new(&format!(
        r#"(?i)<meta[^>]*property=['"]{}['"][^>]*content=['"]([^'"]+)['"]"#,
        regex::escape(property)
    ))
    .ok()?;
    if let Some(c) = pat1.captures(html) {
        return c.get(1).map(|m| m.as_str().to_string());
    }
    let pat2 = regex::Regex::new(&format!(
        r#"(?i)<meta[^>]*content=['"]([^'"]+)['"][^>]*property=['"]{}['"]"#,
        regex::escape(property)
    ))
    .ok()?;
    pat2.captures(html).and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
}

fn decode_html_entities(s: &str) -> String {
    // Decode &amp; LAST: doing it first turns "&amp;lt;" into "&lt;" and then "<".
    s.replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_thing_id_from_canonical_url() {
        assert_eq!(parse_thing_id("https://www.thingiverse.com/thing:763622"), Some(763622));
        assert_eq!(
            parse_thing_id("https://www.thingiverse.com/thing:763622/files"),
            Some(763622)
        );
        assert_eq!(parse_thing_id("https://example.com/things/123"), Some(123));
        assert_eq!(parse_thing_id("not a url"), None);
    }

    #[test]
    fn extracts_product_block() {
        let html = r#"
            <script type="application/ld+json">{"@context":"x","@type":"WebSite"}</script>
            <script type="application/ld+json">
                {"@context":"https://schema.org/","@type":"Product","name":"hello",
                 "brand":{"name":"alice"},"mainEntityOfPage":{"license":"CC0"},
                 "thumbnailUrl":"https://img/x.jpg"}
            </script>
        "#;
        let v = extract_product_json_ld(html).unwrap();
        assert_eq!(v.get("name").and_then(|n| n.as_str()), Some("hello"));
    }

    #[test]
    fn unwraps_resize_proxy_urls() {
        assert_eq!(
            unwrap_resize_proxy(
                "https://resize.thingiverse.com/?url=https://cdn.thingiverse.com/assets/a/b/knob.png&w=628&h=472&fit=contain"
            )
            .as_deref(),
            Some("https://cdn.thingiverse.com/assets/a/b/knob.png")
        );
        assert_eq!(unwrap_resize_proxy("https://cdn.thingiverse.com/x.png"), None);
    }

    #[test]
    fn detects_model_files() {
        assert!(is_supported_model_file("part.stl"));
        assert!(is_supported_model_file("PART.STL"));
        assert!(is_supported_model_file("model.3mf"));
        assert!(is_supported_model_file("thing.obj"));
        assert!(!is_supported_model_file("readme.txt"));
        assert!(!is_supported_model_file("photo.jpg"));
    }
}
