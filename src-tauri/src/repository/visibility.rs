//! All SQL against the `ai_*` visibility views. Callers outside `service::ai` must not use it.

use std::collections::HashSet;

use serde::Serialize;
use sqlx::{Row, SqlitePool};

use super::search::build_match_expr;
use super::{assets, folders, objects, tags};
use crate::domain::{
    Asset, AssetId, EntityKind, Folder, FolderId, ObjectFull, ObjectId, ObjectSummary, SearchHit,
    Tag, TagId,
};

pub const MAX_OBJECT_PAGE: i64 = 200;
pub const MAX_SEARCH_HITS: i64 = 100;

/// Which objects `visible_objects` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderScope {
    /// Every visible object, in any folder or at the root.
    All,
    /// Only objects at the library root (no folder).
    Root,
    /// Only objects directly inside this folder, not its subfolders.
    Folder(FolderId),
}

#[derive(Debug, Clone, Serialize)]
pub struct FolderWithCount {
    pub folder: Folder,
    /// Visible objects directly inside the folder.
    pub object_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TagWithCount {
    pub tag: Tag,
    /// Visible objects, folders and assets carrying the tag.
    pub usage_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ObjectPage {
    pub items: Vec<ObjectSummary>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
}

async fn exists(pool: &SqlitePool, sql: &str, id: i64) -> sqlx::Result<bool> {
    let hit: i64 = sqlx::query_scalar(sql).bind(id).fetch_one(pool).await?;
    Ok(hit != 0)
}

pub async fn folder_visible(pool: &SqlitePool, id: FolderId) -> sqlx::Result<bool> {
    exists(pool, "SELECT EXISTS(SELECT 1 FROM ai_visible_folders WHERE id = ?)", id.0).await
}

pub async fn object_visible(pool: &SqlitePool, id: ObjectId) -> sqlx::Result<bool> {
    exists(pool, "SELECT EXISTS(SELECT 1 FROM ai_visible_objects WHERE id = ?)", id.0).await
}

pub async fn asset_visible(pool: &SqlitePool, id: AssetId) -> sqlx::Result<bool> {
    exists(pool, "SELECT EXISTS(SELECT 1 FROM ai_visible_assets WHERE id = ?)", id.0).await
}

/// Same rule as `visible_tags`: attached to at least one visible object, folder or asset.
pub async fn tag_visible(pool: &SqlitePool, id: TagId) -> sqlx::Result<bool> {
    exists(
        pool,
        "SELECT EXISTS(SELECT 1 FROM entity_tags et WHERE et.tag_id = ? AND (
            (et.entity_kind = 'object' AND et.entity_id IN (SELECT id FROM ai_visible_objects))
            OR (et.entity_kind = 'folder' AND et.entity_id IN (SELECT id FROM ai_visible_folders))
            OR (et.entity_kind = 'asset' AND et.entity_id IN (SELECT id FROM ai_visible_assets))))",
        id.0,
    )
    .await
}

pub async fn visible_folders(pool: &SqlitePool) -> sqlx::Result<Vec<FolderWithCount>> {
    let rows = sqlx::query(
        "SELECT f.*, COUNT(o.id) AS object_count
         FROM ai_visible_folders f
         LEFT JOIN ai_visible_objects o ON o.folder_id = f.id
         GROUP BY f.id
         ORDER BY f.name COLLATE NOCASE, f.id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let object_count = r.get::<i64, _>("object_count");
            FolderWithCount { folder: folders::map_row(r), object_count }
        })
        .collect())
}

pub async fn visible_objects(
    pool: &SqlitePool,
    scope: FolderScope,
    tag: Option<&str>,
    limit: i64,
    offset: i64,
) -> sqlx::Result<ObjectPage> {
    let limit = limit.clamp(1, MAX_OBJECT_PAGE);
    let offset = offset.max(0);

    let mut filter = String::new();
    match scope {
        FolderScope::All => {}
        FolderScope::Root => filter.push_str(" AND o.folder_id IS NULL"),
        FolderScope::Folder(_) => filter.push_str(" AND o.folder_id = ?"),
    }
    if tag.is_some() {
        filter.push_str(
            " AND EXISTS (SELECT 1 FROM entity_tags et JOIN tags t ON t.id = et.tag_id
                          WHERE et.entity_kind = 'object' AND et.entity_id = o.id
                            AND t.name = ? COLLATE NOCASE)",
        );
    }

    let count_sql = format!("SELECT COUNT(*) FROM ai_visible_objects o WHERE 1 = 1{filter}");
    let items_sql = format!(
        "SELECT o.id, o.folder_id, o.name, o.updated_at, o.is_private,
                CASE WHEN o.cover_asset_id IN (SELECT id FROM ai_visible_assets)
                     THEN o.cover_asset_id END AS cover_asset_id,
                (SELECT COUNT(*) FROM object_assets oa
                  WHERE oa.object_id = o.id AND oa.role = 'stl_part'
                    AND oa.asset_id IN (SELECT id FROM ai_visible_assets)) AS stl_count,
                (SELECT COUNT(*) FROM object_assets oa
                  WHERE oa.object_id = o.id AND oa.role = 'gcode'
                    AND oa.asset_id IN (SELECT id FROM ai_visible_assets)) AS gcode_count
         FROM ai_visible_objects o
         WHERE 1 = 1{filter}
         ORDER BY o.name COLLATE NOCASE, o.id
         LIMIT ? OFFSET ?"
    );

    let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql);
    let mut items_q = sqlx::query(&items_sql);
    if let FolderScope::Folder(f) = scope {
        count_q = count_q.bind(f.0);
        items_q = items_q.bind(f.0);
    }
    if let Some(t) = tag {
        count_q = count_q.bind(t);
        items_q = items_q.bind(t);
    }
    let total = count_q.fetch_one(pool).await?;
    let rows = items_q.bind(limit).bind(offset).fetch_all(pool).await?;

    let items = rows
        .into_iter()
        .map(|r| ObjectSummary {
            id: ObjectId(r.get::<i64, _>("id")),
            folder_id: r.try_get::<Option<i64>, _>("folder_id").unwrap_or(None).map(FolderId),
            name: r.get("name"),
            cover_asset_id: r.try_get::<Option<i64>, _>("cover_asset_id").unwrap_or(None).map(AssetId),
            stl_count: r.get("stl_count"),
            gcode_count: r.get("gcode_count"),
            updated_at: r.get("updated_at"),
            is_private: r.get::<i64, _>("is_private") != 0,
        })
        .collect();
    Ok(ObjectPage { items, total, limit, offset })
}

/// The object with only its visible assets; cover and main project are cleared when they point
/// at a hidden asset. `None` when the object is hidden or missing.
pub async fn visible_object_full(pool: &SqlitePool, id: ObjectId) -> sqlx::Result<Option<ObjectFull>> {
    if !object_visible(pool, id).await? {
        return Ok(None);
    }
    let mut full = match objects::get_full(pool, id).await {
        Ok(f) => f,
        Err(sqlx::Error::RowNotFound) => return Ok(None),
        Err(e) => return Err(e),
    };

    let visible: HashSet<i64> = sqlx::query_scalar::<_, i64>(
        "SELECT asset_id FROM object_assets
         WHERE object_id = ? AND asset_id IN (SELECT id FROM ai_visible_assets)",
    )
    .bind(id.0)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    full.assets.retain(|a| visible.contains(&a.asset.id.0));
    if full.main_project_asset_id.is_some_and(|m| !visible.contains(&m.0)) {
        full.main_project_asset_id = None;
    }
    if let Some(cover) = full.object.cover_asset_id {
        if !asset_visible(pool, cover).await? {
            full.object.cover_asset_id = None;
        }
    }

    // Re-check: the object (or its folder) may have turned private while it was being read.
    if !object_visible(pool, id).await? {
        return Ok(None);
    }
    Ok(Some(full))
}

pub async fn visible_asset(pool: &SqlitePool, id: AssetId) -> sqlx::Result<Option<Asset>> {
    let row = sqlx::query("SELECT * FROM ai_visible_assets WHERE id = ?")
        .bind(id.0)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(assets::map_row))
}

pub async fn visible_tags(pool: &SqlitePool) -> sqlx::Result<Vec<TagWithCount>> {
    let rows = sqlx::query(
        "SELECT t.*, COUNT(*) AS usage_count
         FROM entity_tags et
         JOIN tags t ON t.id = et.tag_id
         WHERE (et.entity_kind = 'object' AND et.entity_id IN (SELECT id FROM ai_visible_objects))
            OR (et.entity_kind = 'folder' AND et.entity_id IN (SELECT id FROM ai_visible_folders))
            OR (et.entity_kind = 'asset' AND et.entity_id IN (SELECT id FROM ai_visible_assets))
         GROUP BY t.id
         ORDER BY t.name COLLATE NOCASE, t.id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let usage_count = r.get::<i64, _>("usage_count");
            TagWithCount { tag: tags::map_row(r), usage_count }
        })
        .collect())
}

fn visible_kind_clause(kind: EntityKind) -> &'static str {
    match kind {
        EntityKind::Object => {
            "(entity_kind = 'object' AND entity_id IN (SELECT id FROM ai_visible_objects))"
        }
        EntityKind::Folder => {
            "(entity_kind = 'folder' AND entity_id IN (SELECT id FROM ai_visible_folders))"
        }
        EntityKind::Asset => {
            "(entity_kind = 'asset' AND entity_id IN (SELECT id FROM ai_visible_assets))"
        }
    }
}

/// FTS search over visible entities only. The visibility filter runs inside the `WHERE`, before
/// `LIMIT`; index rows of any other kind never match. `None` or empty `kinds` means all kinds.
/// Not ordered by `rank`: bm25 statistics cover hidden rows too, so the order could reveal their
/// text. Rows whose name matches come first, then by name; both depend only on the row itself.
pub async fn search_visible(
    pool: &SqlitePool,
    query: &str,
    kinds: Option<&[EntityKind]>,
    limit: i64,
) -> sqlx::Result<Vec<SearchHit>> {
    let match_expr = build_match_expr(query);
    if match_expr.is_empty() {
        return Ok(Vec::new());
    }
    const ALL: [EntityKind; 3] = [EntityKind::Object, EntityKind::Folder, EntityKind::Asset];
    let wanted: &[EntityKind] = match kinds {
        Some(ks) if !ks.is_empty() => ks,
        _ => &ALL,
    };
    let mut clauses: Vec<&str> = Vec::new();
    for k in wanted {
        let c = visible_kind_clause(*k);
        if !clauses.contains(&c) {
            clauses.push(c);
        }
    }

    let sql = format!(
        "SELECT entity_kind, entity_id, name,
                snippet(search_index, 3, '<b>', '</b>', '…', 16) AS body,
                instr(highlight(search_index, 2, char(1), char(2)), char(1)) > 0 AS name_hit
         FROM search_index
         WHERE search_index MATCH ? AND ({})
         ORDER BY name_hit DESC, name COLLATE NOCASE, entity_kind, entity_id
         LIMIT ?",
        clauses.join(" OR ")
    );
    let rows = sqlx::query(&sql)
        .bind(&match_expr)
        .bind(limit.clamp(1, MAX_SEARCH_HITS))
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| SearchHit {
            entity_kind: r.get("entity_kind"),
            entity_id: r.get("entity_id"),
            name: r.get("name"),
            snippet: r.try_get::<String, _>("body").unwrap_or_default(),
        })
        .collect())
}
