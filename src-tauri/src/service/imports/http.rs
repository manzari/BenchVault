//! Shared HTTP helpers used by every URL importer: a configured reqwest client and a
//! stream-to-disk download that sanitizes the target filename.

use std::path::{Path, PathBuf};

use crate::service::{ServiceError, ServiceResult};

pub const USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) BenchVault/0.1";

pub fn http_client() -> ServiceResult<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(http_err)
}

/// `http_client` that never follows a redirect off https, for requests that may carry a token.
pub fn https_only_client() -> ServiceResult<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.url().scheme() != "https" {
            attempt.error("refusing a redirect to a non-https URL")
        } else if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    });
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(120))
        .redirect(policy)
        .build()
        .map_err(http_err)
}

pub fn http_err(e: reqwest::Error) -> ServiceError {
    ServiceError::Other(format!("http: {e}"))
}

/// Download `url` into `dir`, naming the file after `suggested_name` (sanitized, de-duplicated).
pub async fn download_to(
    client: &reqwest::Client,
    url: &str,
    dir: &Path,
    suggested_name: &str,
) -> ServiceResult<PathBuf> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(http_err)?
        .error_for_status()
        .map_err(http_err)?;
    let bytes = resp.bytes().await.map_err(http_err)?;
    let safe = crate::library::sanitize_segment(suggested_name);
    let path = unique_path(dir, &safe);
    std::fs::write(&path, &bytes)?;
    Ok(path)
}

pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    };
    for i in 1.. {
        let candidate = if ext.is_empty() {
            dir.join(format!("{stem}_{i}"))
        } else {
            dir.join(format!("{stem}_{i}.{ext}"))
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}
