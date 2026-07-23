//! MyMiniFactory importer (metadata + cover only).
//!
//! The v2 API exposes a file's `download_url` only to OAuth-connected users, never with an API
//! key, so with just a key we import title/author/license/cover and no model files. An API key
//! is required — the ToS forbids scraping the public pages, so there is no key-less fallback.

use sqlx::SqlitePool;

use crate::domain::{CreateObjectInput, FolderId};
use crate::library::Library;
use crate::service::{self, ServiceError, ServiceResult};

use super::http::{download_to, http_client, http_err};
use super::{ImportSource, UrlImportReport};

/// Extract the numeric object id from a `myminifactory.com/object/<slug>-<id>` URL.
pub fn parse_object_id(url: &str) -> Option<u64> {
    let u = reqwest::Url::parse(url.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if host.trim_start_matches("www.") != "myminifactory.com" {
        return None;
    }
    let mut after_object = false;
    for seg in u.path_segments()? {
        if after_object {
            return trailing_id(seg);
        }
        if seg == "object" {
            after_object = true;
        }
    }
    None
}

fn trailing_id(seg: &str) -> Option<u64> {
    match seg.rsplit_once('-') {
        Some((_, tail)) => tail.parse().ok().or_else(|| seg.parse().ok()),
        None => seg.parse().ok(),
    }
}

pub async fn import(
    pool: &SqlitePool,
    library: &Library,
    object_id: u64,
    web_url: &str,
    folder_id: Option<FolderId>,
) -> ServiceResult<UrlImportReport> {
    let key = super::get_myminifactory_key(pool).await?.ok_or_else(|| {
        ServiceError::Other(
            "No MyMiniFactory API key configured — add one in Settings → MyMiniFactory.".into(),
        )
    })?;

    let client = http_client()?;
    let api = format!("https://www.myminifactory.com/api/v2/objects/{object_id}?key={key}");
    let resp = client.get(&api).send().await.map_err(http_err)?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(ServiceError::Other(format!(
            "MyMiniFactory API {status}: {}",
            body.chars().take(160).collect::<String>()
        )));
    }
    let v: serde_json::Value = resp.json().await.map_err(http_err)?;

    let title = v
        .get("name")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("MyMiniFactory object")
        .to_string();
    let author = v
        .pointer("/designer/name")
        .and_then(|x| x.as_str())
        .or_else(|| v.pointer("/designer/username").and_then(|x| x.as_str()))
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let license = v
        .get("license")
        .and_then(|x| x.as_str())
        .or_else(|| v.pointer("/licenses/0/value").and_then(|x| x.as_str()))
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let cover_url = ["/images/0/standard/url", "/images/0/original/url", "/images/0/thumbnail/url"]
        .iter()
        .find_map(|p| v.pointer(p).and_then(|x| x.as_str()))
        .map(str::to_string);

    let staging = tempfile::Builder::new()
        .prefix("gcf-mmf-")
        .tempdir()
        .map_err(ServiceError::Io)?;
    let cover_local = match cover_url {
        Some(c) => download_to(&client, &c, staging.path(), "cover.jpg").await.ok(),
        None => None,
    };

    let object = service::objects::create_with_files(
        pool,
        library,
        CreateObjectInput {
            name: title,
            folder_id,
            notes: None,
            source_url: Some(web_url.to_string()),
            author,
            license,
            stl_paths: Vec::new(),
            cover_image_path: cover_local.as_ref().map(|p| p.to_string_lossy().to_string()),
        },
    )
    .await?;

    Ok(UrlImportReport {
        object,
        source: ImportSource::MyMiniFactory,
        model_files_imported: 0,
        files_skipped: 0,
        cover_imported: cover_local.is_some(),
        auth_required: true,
        warning: Some(
            "Imported metadata + cover. MyMiniFactory file downloads require signing in (OAuth), \
             which isn't wired up yet."
                .to_string(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_object_id_from_slug() {
        assert_eq!(
            parse_object_id("https://www.myminifactory.com/object/3d-print-cute-dragon-123456"),
            Some(123456)
        );
        assert_eq!(
            parse_object_id("https://myminifactory.com/object/98765"),
            Some(98765)
        );
        assert_eq!(
            parse_object_id("https://www.myminifactory.com/object/thing-v2-4242"),
            Some(4242)
        );
    }

    #[test]
    fn rejects_non_object_urls() {
        assert_eq!(parse_object_id("https://www.myminifactory.com/users/bob"), None);
        assert_eq!(parse_object_id("https://github.com/a/b"), None);
        assert_eq!(parse_object_id("https://www.myminifactory.com/object/no-id-here"), None);
    }
}
