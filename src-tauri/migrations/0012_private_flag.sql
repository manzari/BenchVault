ALTER TABLE folders ADD COLUMN is_private INTEGER NOT NULL DEFAULT 0;
ALTER TABLE objects ADD COLUMN is_private INTEGER NOT NULL DEFAULT 0;

CREATE VIEW ai_hidden_folders AS
WITH RECURSIVE hidden(id) AS (
  SELECT id FROM folders WHERE is_private = 1
  UNION
  SELECT f.id FROM folders f JOIN hidden h ON f.parent_id = h.id
)
SELECT id FROM hidden;

CREATE VIEW ai_visible_folders AS
SELECT f.* FROM folders f
WHERE f.deleted_at IS NULL
  AND f.id NOT IN (SELECT id FROM ai_hidden_folders);

CREATE VIEW ai_visible_objects AS
SELECT o.* FROM objects o
WHERE o.deleted_at IS NULL
  AND o.is_private = 0
  AND (o.folder_id IS NULL
       OR o.folder_id NOT IN (SELECT id FROM ai_hidden_folders));

CREATE VIEW ai_visible_assets AS
SELECT a.* FROM assets a
WHERE a.deleted_at IS NULL
  AND EXISTS (
    SELECT 1 FROM object_assets oa
    JOIN ai_visible_objects o ON o.id = oa.object_id
    WHERE oa.asset_id = a.id)
  AND NOT EXISTS (
    SELECT 1 FROM object_assets oa
    WHERE oa.asset_id = a.id
      AND oa.object_id NOT IN (SELECT id FROM ai_visible_objects));
