-- name: folders(owner, account) -> Document
SELECT data FROM mail_folders WHERE owner = $1 AND account = $2 ORDER BY name COLLATE "C";
