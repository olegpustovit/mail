-- name: known(owner, account, folder, validity)
SELECT uid FROM mail_messages WHERE owner=$1 AND account=$2 AND folder=$3 AND uidvalidity=$4;

-- name: metadata(owner, account, keys)
SELECT data-ARRAY['bodyPlain','bodyHTML','inlineImages'] AS "data!" FROM mail_messages WHERE owner=$1 AND account=$2 AND key=ANY($3);
