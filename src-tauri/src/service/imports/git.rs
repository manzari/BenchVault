//! Git-host importer. Recognizes GitHub / GitLab / Gitea(Codeberg) web URLs and downloads
//! the repository — or just a `/tree/<ref>/<subpath>` subfolder — as a zip archive, then
//! feeds the extracted files through the shared folder-ingest path. Any other URL that looks
//! like a git repo (ends in `.git`) falls back to `git clone --depth 1` via the system git.
//!
//! Public repos need no credentials; an optional per-host token (settings key
//! `git.token.<host>`) unlocks private repos and higher rate limits.

use std::path::{Component, Path, PathBuf};

use sqlx::SqlitePool;

use crate::domain::FolderId;
use crate::library::Library;
use crate::service::folder_import::{self, DirObjectMeta};
use crate::service::{ServiceError, ServiceResult};

use super::http::{http_err, https_only_client};
use super::{ImportSource, UrlImportReport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHost {
    GitHub,
    GitLab,
    Gitea,
    /// Unknown host reachable only by cloning a `.git` URL.
    Generic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitTarget {
    pub host: GitHost,
    /// `scheme://host` for the repo, e.g. `https://github.com`.
    pub base: String,
    /// Owner/namespace. For GitLab this may be a nested group path (`group/subgroup`).
    pub owner: String,
    pub repo: String,
    /// Branch, tag, or commit. `None` means "the default branch".
    pub reference: Option<String>,
    /// Path within the repo to import instead of the whole tree.
    pub subpath: Option<String>,
    /// URL suitable for `git clone`.
    pub clone_url: String,
    /// URL to record as the object's source.
    pub web_url: String,
}

impl GitTarget {
    /// Object name: the subfolder's basename when importing a subpath, else the repo name.
    fn object_name(&self) -> String {
        self.subpath
            .as_deref()
            .and_then(|p| p.rsplit('/').next())
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.repo)
            .to_string()
    }
}

fn strip_git_suffix(s: &str) -> &str {
    s.strip_suffix(".git").unwrap_or(s)
}

/// Parse a pasted URL into a [`GitTarget`], or `None` if it isn't a recognizable git source.
pub fn parse_git_target(input: &str) -> Option<GitTarget> {
    let raw = input.trim();
    let url = reqwest::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let segments: Vec<String> = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();

    // Known hosts may get a stored token, so they are always reached over https.
    match host.trim_start_matches("www.") {
        "github.com" => parse_github("https://github.com".into(), &segments, raw),
        "gitlab.com" => parse_gitlab("https://gitlab.com".into(), &segments, raw),
        "codeberg.org" => parse_gitea("https://codeberg.org".into(), &segments, raw),
        _ => parse_generic(format!("{}://{}", url.scheme(), host), &host, &segments, raw),
    }
}

const BAD_SUBPATH: &str = "unsupported path in the repository URL";

/// Repo-relative path for a URL subpath. Only plain names are accepted (no `.`, `..`, `:`, `\`
/// or empty parts), so no root, drive or UNC prefix can make the join leave the repo on any OS.
fn subpath_rel(sub: &str) -> ServiceResult<PathBuf> {
    let bad = || ServiceError::Validation(BAD_SUBPATH.into());
    let mut out = PathBuf::new();
    for part in sub.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains([':', '\\', '\0']) {
            return Err(bad());
        }
        let mut comps = Path::new(part).components();
        if !matches!((comps.next(), comps.next()), (Some(Component::Normal(_)), None)) {
            return Err(bad());
        }
        out.push(part);
    }
    Ok(out)
}

/// The directory to ingest: the repo root, or `rel` below it if it resolves inside the repo.
fn ingest_dir(repo_root: &Path, rel: Option<&Path>) -> ServiceResult<PathBuf> {
    let Some(rel) = rel else {
        return Ok(repo_root.to_path_buf());
    };
    let missing = || ServiceError::Other(format!("path not found in repository: {}", rel.display()));
    let root = repo_root.canonicalize()?;
    let dir = root.join(rel).canonicalize().map_err(|_| missing())?;
    if !dir.starts_with(&root) {
        return Err(ServiceError::Validation(BAD_SUBPATH.into()));
    }
    if !dir.is_dir() {
        return Err(missing());
    }
    Ok(dir)
}

/// A stored token only ever goes out with an https request.
fn token_for<'a>(url: &str, token: Option<&'a str>) -> Option<&'a str> {
    token.filter(|_| url.starts_with("https://"))
}

fn gitea_archive_url(target: &GitTarget, reference: &str) -> String {
    format!("{}/{}/{}/archive/{reference}.zip", target.base, target.owner, target.repo)
}

fn gitea_repo_api_url(target: &GitTarget) -> String {
    format!("{}/api/v1/repos/{}/{}", target.base, target.owner, target.repo)
}

fn join_subpath(parts: &[String], drop_last_file: bool) -> Option<String> {
    let mut parts: Vec<&String> = parts.iter().collect();
    if drop_last_file {
        parts.pop();
    }
    let joined = parts.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("/");
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

// github.com/<owner>/<repo>[/tree|blob/<ref>/<subpath...>]
fn parse_github(base: String, seg: &[String], raw: &str) -> Option<GitTarget> {
    if seg.len() < 2 {
        return None;
    }
    let owner = seg[0].clone();
    let repo = strip_git_suffix(&seg[1]).to_string();
    let (reference, subpath) = match seg.get(2).map(String::as_str) {
        Some(kind @ ("tree" | "blob")) if seg.len() >= 4 => {
            (Some(seg[3].clone()), join_subpath(&seg[4..], kind == "blob"))
        }
        _ => (None, None),
    };
    Some(GitTarget {
        host: GitHost::GitHub,
        clone_url: format!("{base}/{owner}/{repo}.git"),
        web_url: raw.to_string(),
        base,
        owner,
        repo,
        reference,
        subpath,
    })
}

// gitlab.com/<group>[/<subgroup>...]/<repo>[/-/tree|blob/<ref>/<subpath...>]
fn parse_gitlab(base: String, seg: &[String], raw: &str) -> Option<GitTarget> {
    let dash = seg.iter().position(|s| s == "-");
    let (project, reference, subpath) = match dash {
        Some(k) => {
            let project = &seg[..k];
            let after = &seg[k + 1..];
            match after.first().map(String::as_str) {
                Some(kind @ ("tree" | "blob")) if after.len() >= 2 => (
                    project,
                    Some(after[1].clone()),
                    join_subpath(&after[2..], kind == "blob"),
                ),
                _ => (project, None, None),
            }
        }
        None => (seg, None, None),
    };
    if project.len() < 2 {
        return None;
    }
    let repo = strip_git_suffix(project.last()?).to_string();
    let owner = project[..project.len() - 1].join("/");
    let full_path = format!("{owner}/{repo}");
    Some(GitTarget {
        host: GitHost::GitLab,
        clone_url: format!("{base}/{full_path}.git"),
        web_url: raw.to_string(),
        base,
        owner,
        repo,
        reference,
        subpath,
    })
}

// codeberg.org/<owner>/<repo>[/src/branch|commit|tag/<ref>/<subpath...>]
fn parse_gitea(base: String, seg: &[String], raw: &str) -> Option<GitTarget> {
    if seg.len() < 2 {
        return None;
    }
    let owner = seg[0].clone();
    let repo = strip_git_suffix(&seg[1]).to_string();
    let (reference, subpath) = match (seg.get(2).map(String::as_str), seg.get(3)) {
        (Some("src"), Some(kind)) if matches!(kind.as_str(), "branch" | "commit" | "tag") && seg.len() >= 5 => {
            (Some(seg[4].clone()), join_subpath(&seg[5..], false))
        }
        _ => (None, None),
    };
    Some(GitTarget {
        host: GitHost::Gitea,
        clone_url: format!("{base}/{owner}/{repo}.git"),
        web_url: raw.to_string(),
        base,
        owner,
        repo,
        reference,
        subpath,
    })
}

// Unknown host: only treat as git if the URL clearly points at a `.git` repo.
fn parse_generic(base: String, _host: &str, seg: &[String], raw: &str) -> Option<GitTarget> {
    if seg.len() < 2 || !seg.last()?.ends_with(".git") {
        return None;
    }
    let repo = strip_git_suffix(seg.last()?).to_string();
    let owner = seg[..seg.len() - 1].join("/");
    Some(GitTarget {
        host: GitHost::Generic,
        clone_url: raw.to_string(),
        web_url: raw.to_string(),
        base,
        owner,
        repo,
        reference: None,
        subpath: None,
    })
}

pub async fn import(
    pool: &SqlitePool,
    library: &Library,
    target: GitTarget,
    folder_id: Option<FolderId>,
) -> ServiceResult<UrlImportReport> {
    let subpath = target.subpath.as_deref().map(subpath_rel).transpose()?;
    let staging = tempfile::Builder::new()
        .prefix("gcf-git-")
        .tempdir()
        .map_err(ServiceError::Io)?;

    let token = super::get_git_token(pool, &host_key(&target)).await?;

    let repo_root = match target.host {
        GitHost::Generic => clone_repo(&target, staging.path()).await?,
        _ => {
            let client = https_only_client()?;
            download_and_extract(&client, &target, token.as_deref(), staging.path()).await?
        }
    };

    let ingest_dir = ingest_dir(&repo_root, subpath.as_deref())?;

    let meta = DirObjectMeta {
        name: target.object_name(),
        source_url: Some(target.web_url.clone()),
        author: Some(target.owner.clone()),
        license: None,
    };
    let folder_report =
        folder_import::import_dir_as_object(pool, library, &ingest_dir, folder_id, meta).await?;

    let imported = folder_report.stl_count;
    let skipped = folder_report.skipped_count;
    let warning = if imported == 0 && folder_report.other_count == 0 && folder_report.image_count == 0 {
        Some("No printable or supported files were found in this repository.".to_string())
    } else {
        None
    };

    Ok(UrlImportReport {
        object: folder_report.object,
        source: ImportSource::Git,
        model_files_imported: imported,
        files_skipped: skipped,
        cover_imported: folder_report.image_count > 0,
        auth_required: false,
        warning,
    })
}

fn host_key(target: &GitTarget) -> String {
    target
        .base
        .rsplit('/')
        .next()
        .unwrap_or(&target.base)
        .to_string()
}

/// Download the repo/ref zipball and extract it, returning the archive's content root.
async fn download_and_extract(
    client: &reqwest::Client,
    target: &GitTarget,
    token: Option<&str>,
    dest: &Path,
) -> ServiceResult<PathBuf> {
    let (url, req) = archive_request(client, target, token).await?;
    let resp = req.send().await.map_err(http_err)?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let hint = if status.as_u16() == 404 {
            " (private repo or wrong branch? add a token in Settings)"
        } else {
            ""
        };
        return Err(ServiceError::Other(format!(
            "archive download failed: {status}{hint} — {}",
            body.chars().take(160).collect::<String>()
        )));
    }
    let bytes = resp.bytes().await.map_err(http_err)?;
    drop(url);

    let zip_path = dest.join("archive.zip");
    std::fs::write(&zip_path, &bytes)?;
    let extract_dir = dest.join("extracted");
    std::fs::create_dir_all(&extract_dir)?;
    extract_zip(&zip_path, &extract_dir)?;
    single_content_root(&extract_dir)
}

/// Build the host-specific archive URL and attach auth headers.
async fn archive_request(
    client: &reqwest::Client,
    target: &GitTarget,
    token: Option<&str>,
) -> ServiceResult<(String, reqwest::RequestBuilder)> {
    match target.host {
        GitHost::GitHub => {
            let url = match &target.reference {
                Some(r) => format!(
                    "https://api.github.com/repos/{}/{}/zipball/{}",
                    target.owner, target.repo, r
                ),
                None => format!(
                    "https://api.github.com/repos/{}/{}/zipball",
                    target.owner, target.repo
                ),
            };
            let mut req = client.get(&url).header("Accept", "application/vnd.github+json");
            if let Some(t) = token_for(&url, token) {
                req = req.bearer_auth(t);
            }
            Ok((url, req))
        }
        GitHost::GitLab => {
            let project = percent_encode_path(&format!("{}/{}", target.owner, target.repo));
            let mut url =
                format!("https://gitlab.com/api/v4/projects/{project}/repository/archive.zip");
            if let Some(r) = &target.reference {
                url.push_str(&format!("?sha={}", percent_encode_path(r)));
            }
            let mut req = client.get(&url);
            if let Some(t) = token_for(&url, token) {
                req = req.header("PRIVATE-TOKEN", t);
            }
            Ok((url, req))
        }
        GitHost::Gitea => {
            let reference = match &target.reference {
                Some(r) => r.clone(),
                None => gitea_default_branch(client, target, token).await?,
            };
            let url = gitea_archive_url(target, &reference);
            let mut req = client.get(&url);
            if let Some(t) = token_for(&url, token) {
                req = req.header("Authorization", format!("token {t}"));
            }
            Ok((url, req))
        }
        GitHost::Generic => Err(ServiceError::Other("generic host uses git clone".into())),
    }
}

async fn gitea_default_branch(
    client: &reqwest::Client,
    target: &GitTarget,
    token: Option<&str>,
) -> ServiceResult<String> {
    let url = gitea_repo_api_url(target);
    let mut req = client.get(&url);
    if let Some(t) = token_for(&url, token) {
        req = req.header("Authorization", format!("token {t}"));
    }
    let resp = req.send().await.map_err(http_err)?.error_for_status().map_err(http_err)?;
    let v: serde_json::Value = resp.json().await.map_err(http_err)?;
    Ok(v.get("default_branch")
        .and_then(|b| b.as_str())
        .unwrap_or("main")
        .to_string())
}

async fn clone_repo(target: &GitTarget, dest: &Path) -> ServiceResult<PathBuf> {
    let checkout = dest.join("repo");
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("clone").arg("--depth").arg("1");
    if let Some(r) = &target.reference {
        cmd.arg("--branch").arg(r);
    }
    cmd.arg(&target.clone_url).arg(&checkout);
    let output = cmd.output().await.map_err(|e| {
        ServiceError::Other(format!(
            "git clone failed — is git installed? ({e})"
        ))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ServiceError::Other(format!(
            "git clone failed: {}",
            stderr.trim().chars().take(200).collect::<String>()
        )));
    }
    Ok(checkout)
}

/// Extract a zip into `dest`. `enclosed_name` guards against zip-slip path traversal.
fn extract_zip(zip_path: &Path, dest: &Path) -> ServiceResult<()> {
    let file = std::fs::File::open(zip_path)?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| ServiceError::Other(format!("zip: {e}")))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| ServiceError::Other(format!("zip: {e}")))?;
        let rel = match entry.enclosed_name() {
            Some(p) => p,
            None => continue,
        };
        let out = dest.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
        } else {
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut f = std::fs::File::create(&out)?;
            std::io::copy(&mut entry, &mut f)?;
        }
    }
    Ok(())
}

/// Git archives wrap everything in one top-level dir (`repo-<sha>/`); descend into it.
fn single_content_root(dir: &Path) -> ServiceResult<PathBuf> {
    let mut only_dir: Option<PathBuf> = None;
    let mut count = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        count += 1;
        if entry.file_type()?.is_dir() {
            only_dir = Some(entry.path());
        }
    }
    match only_dir {
        Some(d) if count == 1 => Ok(d),
        _ => Ok(dir.to_path_buf()),
    }
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(url: &str) -> GitTarget {
        parse_git_target(url).unwrap_or_else(|| panic!("expected git target for {url}"))
    }

    #[test]
    fn github_repo_root() {
        let g = t("https://github.com/prusa3d/PrusaSlicer");
        assert_eq!(g.host, GitHost::GitHub);
        assert_eq!(g.owner, "prusa3d");
        assert_eq!(g.repo, "PrusaSlicer");
        assert_eq!(g.reference, None);
        assert_eq!(g.subpath, None);
        assert_eq!(g.clone_url, "https://github.com/prusa3d/PrusaSlicer.git");
        assert_eq!(g.object_name(), "PrusaSlicer");
    }

    #[test]
    fn github_dot_git_suffix() {
        assert_eq!(t("https://github.com/a/b.git").repo, "b");
    }

    #[test]
    fn github_tree_subpath() {
        let g = t("https://github.com/owner/repo/tree/main/models/brackets");
        assert_eq!(g.reference.as_deref(), Some("main"));
        assert_eq!(g.subpath.as_deref(), Some("models/brackets"));
        assert_eq!(g.object_name(), "brackets");
    }

    #[test]
    fn github_blob_drops_filename() {
        let g = t("https://github.com/owner/repo/blob/dev/parts/gear.stl");
        assert_eq!(g.reference.as_deref(), Some("dev"));
        assert_eq!(g.subpath.as_deref(), Some("parts"));
    }

    #[test]
    fn gitlab_nested_group_and_subpath() {
        let g = t("https://gitlab.com/group/sub/repo/-/tree/master/cad/v2");
        assert_eq!(g.host, GitHost::GitLab);
        assert_eq!(g.owner, "group/sub");
        assert_eq!(g.repo, "repo");
        assert_eq!(g.reference.as_deref(), Some("master"));
        assert_eq!(g.subpath.as_deref(), Some("cad/v2"));
    }

    #[test]
    fn gitlab_plain_repo() {
        let g = t("https://gitlab.com/owner/repo");
        assert_eq!(g.owner, "owner");
        assert_eq!(g.repo, "repo");
        assert_eq!(g.reference, None);
    }

    #[test]
    fn codeberg_src_branch_subpath() {
        let g = t("https://codeberg.org/owner/repo/src/branch/main/stl");
        assert_eq!(g.host, GitHost::Gitea);
        assert_eq!(g.reference.as_deref(), Some("main"));
        assert_eq!(g.subpath.as_deref(), Some("stl"));
    }

    #[test]
    fn generic_requires_dot_git() {
        assert_eq!(t("https://git.example.com/me/thing.git").host, GitHost::Generic);
        assert!(parse_git_target("https://git.example.com/me/thing").is_none());
    }

    #[test]
    fn rejects_non_git_urls() {
        assert!(parse_git_target("https://www.thingiverse.com/thing:1").is_none());
        assert!(parse_git_target("not a url").is_none());
        assert!(parse_git_target("https://github.com/onlyowner").is_none());
    }

    #[test]
    fn percent_encodes_slashes() {
        assert_eq!(percent_encode_path("group/sub/repo"), "group%2Fsub%2Frepo");
    }

    #[test]
    fn known_hosts_always_use_https() {
        for (url, base) in [
            ("http://codeberg.org/o/r", "https://codeberg.org"),
            ("http://www.codeberg.org/o/r/src/branch/main/stl", "https://codeberg.org"),
            ("http://github.com/o/r", "https://github.com"),
            ("http://www.gitlab.com/g/r", "https://gitlab.com"),
        ] {
            let g = t(url);
            assert_eq!(g.base, base, "{url}");
            assert!(g.clone_url.starts_with(&format!("{base}/")), "{url}");
            assert_eq!(host_key(&g), base.trim_start_matches("https://"));
        }
        let g = t("http://codeberg.org/o/r");
        assert_eq!(gitea_archive_url(&g, "main"), "https://codeberg.org/o/r/archive/main.zip");
        assert_eq!(gitea_repo_api_url(&g), "https://codeberg.org/api/v1/repos/o/r");
        assert_eq!(t("http://git.example.com/me/thing.git").base, "http://git.example.com");
    }

    #[test]
    fn tokens_only_go_out_over_https() {
        assert_eq!(token_for("https://codeberg.org/x", Some("t")), Some("t"));
        assert_eq!(token_for("http://codeberg.org/x", Some("t")), None);
        assert_eq!(token_for("HTTP://codeberg.org/x", Some("t")), None);
        assert_eq!(token_for("https://codeberg.org/x", None), None);
    }

    #[test]
    fn subpaths_must_be_plain_names() {
        assert_eq!(subpath_rel("models/brackets").unwrap(), PathBuf::from("models").join("brackets"));
        assert_eq!(subpath_rel("a b/c-d_e.f").unwrap(), PathBuf::from("a b").join("c-d_e.f"));
        for bad in [
            "C:", "C:foo", "c:/x", "C:\\Users", "\\\\server\\share", "//server/share", "/etc", "..",
            "a/../b", ".", "a/./b", "a\\b", "a//b", "", "a/", "x/\0", "\\\\?\\C:\\x",
        ] {
            assert!(matches!(subpath_rel(bad), Err(ServiceError::Validation(_))), "{bad:?}");
        }
        let g = t("https://github.com/o/r/tree/main/C:");
        assert!(matches!(subpath_rel(g.subpath.as_deref().unwrap()), Err(ServiceError::Validation(_))));
    }

    #[test]
    fn ingest_dir_stays_inside_the_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("models/brackets")).unwrap();
        std::fs::create_dir_all(tmp.path().join("outside")).unwrap();
        let canon = repo.canonicalize().unwrap();
        assert_eq!(ingest_dir(&repo, None).unwrap(), repo);
        assert_eq!(
            ingest_dir(&repo, Some(Path::new("models/brackets"))).unwrap(),
            canon.join("models/brackets")
        );
        assert!(matches!(ingest_dir(&repo, Some(Path::new("missing"))), Err(ServiceError::Other(_))));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path().join("outside"), repo.join("escape")).unwrap();
            assert!(matches!(ingest_dir(&repo, Some(Path::new("escape"))), Err(ServiceError::Validation(_))));
        }
    }
}
