-- name: known(owner, account, folder, validity)
SELECT uid FROM mail_messages WHERE owner=$1 AND account=$2 AND folder=$3 AND uidvalidity=$4;

-- name: metadata(owner, account, keys)
SELECT data-ARRAY['bodyPlain','bodyHTML','inlineImages'] AS "data!" FROM mail_messages WHERE owner=$1 AND account=$2 AND key=ANY($3);

-- name: baseline(owner)
SELECT value FROM mail_sync_counters WHERE owner=$1;

-- name: previous(owner, account, sequences)
SELECT seq, coalesce((data#>>'{before,syncId}')::bigint,0) AS "version!",
    coalesce(data#>>'{before,actor}','') AS "actor!"
FROM mail_changelog WHERE owner=$1 AND account=$2 AND seq=ANY($3::bigint[]) AND committed AND entity='msg';
