-- name: folders(owner, account) -> Document
SELECT data FROM mail_folders WHERE owner = $1 AND account = $2 ORDER BY name COLLATE "C";

-- name: status(owner, account) -> Document
SELECT COALESCE((SELECT data FROM mail_sync_status WHERE owner=$1 AND account=$2),
 jsonb_build_object('_owner',$1::text,'_account',$2::text,'phase','connecting','mode','','ready',false,'imported',0,'total',0,'at','0001-01-01T00:00:00Z')) AS "data!";

-- name: health()
WITH progress AS (
    SELECT trunc(extract(epoch FROM (now() - at)))::bigint AS age, data->>'phase' AS phase FROM mail_sync_status
), oldest AS (SELECT * FROM progress WHERE age>=0 ORDER BY age DESC LIMIT 1)
SELECT coalesce((SELECT age FROM oldest),0) AS "last_progress_age_sec!",
    coalesce((SELECT CASE WHEN age>180 THEN 'stalled' ELSE phase END FROM oldest),'idle') AS "phase!",
    count(*) AS "reconnects_1h!" FROM mail_changelog
WHERE entity='status' AND status_phase='reconnecting' AND at >= now()-interval '1 hour';

-- name: cache_body(key, owner, account, plain, html, images) -> Document
UPDATE mail_messages SET body_cached = true, data = data || jsonb_build_object('bodyPlain', $4::text, 'bodyHTML', $5::text, 'inlineImages', $6::jsonb) WHERE key = $1 AND owner = $2 AND account = $3 RETURNING data;

-- name: cached_fingerprint(key, owner, account, fingerprint)
UPDATE mail_messages SET data=jsonb_set(data,'{_fingerprint}',to_jsonb($4::text))
WHERE key=$1 AND owner=$2 AND account=$3 AND body_cached AND data->>'_fingerprint' IS DISTINCT FROM $4;

-- name: message(owner, account, key) -> Message
SELECT data-ARRAY['bodyPlain','bodyHTML','inlineImages'] AS "data!",body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND key=$3;

-- name: cached(owner, account, key) -> Message
SELECT data, body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND key=$3 AND body_cached;

-- name: latest(owner, account, folder, uid) -> Message
SELECT data, body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND folder=$3 AND uid=$4 ORDER BY uidvalidity DESC LIMIT 1;

-- name: by_keys(owner, account, keys) -> Message
SELECT data, body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND key=ANY($3);

-- name: inbox_uncached(owner, account) -> Message
SELECT data, body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND folder='INBOX' AND NOT body_cached ORDER BY date DESC LIMIT 50;

-- name: history(owner, account, before?, key, take) -> Message
SELECT data-ARRAY['bodyPlain','bodyHTML','inlineImages'] AS "data!",body_cached FROM mail_messages WHERE owner=$1 AND account=$2
AND date<=coalesce($3::timestamptz,'infinity') AND (date<coalesce($3,'infinity') OR key>$4) ORDER BY date DESC,key LIMIT $5::bigint;

-- name: thread(owner, account, thread_id) -> Message
SELECT data, body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND thread_id=$3 ORDER BY date DESC,key;

-- name: merged_threads(owner, account, roots) -> Message
SELECT data-ARRAY['bodyPlain','bodyHTML','inlineImages'] AS "data!",false AS "body_cached!" FROM mail_messages WHERE owner=$1 AND account=$2 AND thread_id=ANY($3) ORDER BY date DESC,key;

-- name: generation(owner, account, folder, validity) -> Message
SELECT data, body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND folder=$3 AND uidvalidity=$4 ORDER BY date DESC,key;

-- name: with_flag(owner, account, flag) -> Message
SELECT data-ARRAY['bodyPlain','bodyHTML','inlineImages'] AS "data!",body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND $3=ANY(flags) ORDER BY date DESC,key;

-- name: rule_preview(owner, account, folder) -> Message
SELECT data-ARRAY['bodyPlain','bodyHTML','inlineImages'] AS "data!",body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND folder=$3 ORDER BY date DESC,key LIMIT 500;

-- name: rule_page(owner, account, folder, validity, after) -> Message
SELECT data-ARRAY['bodyPlain','bodyHTML','inlineImages'] AS "data!",body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND folder=$3 AND uidvalidity=$4 AND key>$5 ORDER BY key LIMIT 200;

-- name: allocate(owner, amount)
INSERT INTO mail_sync_counters (owner, value) VALUES ($1, $2) ON CONFLICT (owner) DO UPDATE SET value = mail_sync_counters.value + $2 RETURNING value;

-- name: journal(id, owner, account, seq, entity, op, key, movement, actor, tx_id, data)
INSERT INTO mail_changelog (id,owner,account,seq,entity,op,key,move_transaction,actor,tx_id,at,committed,status_phase,data)
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,clock_timestamp(),false,coalesce($11::jsonb#>>'{status,phase}',''),$11);

-- name: pending(owner)
SELECT id, owner,account,seq,entity,op,key,data ? 'folder' AS "has_folder!" FROM mail_changelog
WHERE NOT committed AND ($1 = '' OR owner=$1) ORDER BY owner,seq;

-- name: publish(owner, first, last)
UPDATE mail_changelog SET committed=true WHERE owner=$1 AND seq BETWEEN $2 AND $3;

-- name: recovered(ids)
UPDATE mail_changelog SET committed=true WHERE id=ANY($1);

-- name: changes(owner, account, cursor) -> Change
SELECT id, owner, account, seq, entity, op, key, move_transaction, actor, tx_id, at, committed, data
FROM mail_changelog WHERE owner=$1 AND account=$2 AND committed AND seq>$3 ORDER BY seq LIMIT 1000;

-- name: activity(owner, account) -> Change
SELECT id, owner, account, seq, entity, op, key, move_transaction, actor, tx_id, at, committed, data
FROM mail_changelog WHERE owner=$1 AND account=$2 AND committed AND actor LIKE 'mcp:%' AND entity IN ('msg','folder') ORDER BY seq DESC LIMIT 100;

-- name: undo_activity(owner, account, seq) -> Change
SELECT id, owner, account, seq, entity, op, key, move_transaction, actor, tx_id, at, committed, data
FROM mail_changelog WHERE owner=$1 AND account=$2 AND committed AND actor LIKE 'mcp:%' AND seq=$3;

-- name: cursor(owner, account) -> Cursor
SELECT coalesce(max(seq),0) AS "seq!" FROM mail_changelog WHERE owner=$1 AND account=$2 AND committed;

-- name: acknowledged(owner, account, tx_id) -> Cursor
SELECT seq FROM mail_changelog WHERE owner=$1 AND account=$2 AND tx_id=$3 AND entity='tx' AND committed LIMIT 1;

-- name: history_missing(owner, account, cursor)
SELECT ($3::bigint <> 0 AND coalesce($3<min(seq)-1 OR $3>max(seq),true)) AS "missing!"
FROM mail_changelog WHERE owner=$1 AND account=$2 AND committed;

-- name: reset(id)
DELETE FROM mail_messages m USING mail_changelog c WHERE c.id=$1 AND m.owner=c.owner AND m.account=c.account AND m.folder=c.data#>>'{folder,name}';

-- name: remove_messages(id)
DELETE FROM mail_messages m USING mail_changelog c WHERE c.id=$1 AND m.key=c.key AND m.owner=c.owner AND m.account=c.account;

-- name: remove_folders(id)
DELETE FROM mail_folders m USING mail_changelog c WHERE c.id=$1 AND m.id=c.key AND m.owner=c.owner AND m.account=c.account;

-- name: remove_sync_status(id)
DELETE FROM mail_sync_status m USING mail_changelog c WHERE c.id=$1 AND m.owner=c.owner;

-- name: remove_preferences(id)
DELETE FROM mail_preferences m USING mail_changelog c WHERE c.id=$1 AND m.id=c.owner;

-- name: put_message(id)
INSERT INTO mail_messages (key, owner, account, folder, uid, uidvalidity, flags, date, thread_id, message_id, subject_key, body_cached, data)
SELECT key,owner,account,coalesce(d->>'folder',''),d->>'id',(d->>'uidValidity')::bigint,
    CASE WHEN jsonb_typeof(d->'flags')='array' THEN ARRAY(SELECT jsonb_array_elements_text(d->'flags')) END,
    (d->>'date')::timestamptz,coalesce(d->>'threadId',''),coalesce(d->>'messageId',''),coalesce(d->>'_subjectKey',''),coalesce((d->>'_bodyCached')::bool,false),d
FROM (SELECT key,owner,account,data->'message' AS d FROM mail_changelog WHERE id=$1) j
WHERE d->>'_owner'=owner AND d->>'_account'=account
ON CONFLICT (key) DO UPDATE SET owner = EXCLUDED.owner, account = EXCLUDED.account, folder = EXCLUDED.folder, uid = EXCLUDED.uid,
	uidvalidity = EXCLUDED.uidvalidity, flags = EXCLUDED.flags, date = EXCLUDED.date, thread_id = EXCLUDED.thread_id, message_id = EXCLUDED.message_id,
	subject_key = EXCLUDED.subject_key,
	data = EXCLUDED.data || CASE WHEN mail_messages.body_cached THEN jsonb_strip_nulls(jsonb_build_object('bodyPlain', mail_messages.data->'bodyPlain', 'bodyHTML', mail_messages.data->'bodyHTML', 'inlineImages', mail_messages.data->'inlineImages')) ELSE '{}'::jsonb END,
	body_cached = mail_messages.body_cached OR EXCLUDED.body_cached
RETURNING key, CASE WHEN body_cached THEN data END AS cached;

-- name: put_folder(id) -> Applied
INSERT INTO mail_folders(id,owner,account,name,data)
SELECT key,owner,account,d->>'name',d FROM (SELECT key,owner,account,data->'folder' AS d FROM mail_changelog WHERE id=$1) j
WHERE d->>'_owner'=owner AND d->>'_account'=account
ON CONFLICT(id) DO UPDATE SET owner=excluded.owner, account=excluded.account, name=excluded.name, data=excluded.data RETURNING id AS key;

-- name: put_status(id) -> Applied
INSERT INTO mail_sync_status(owner,account,at,data)
SELECT owner,account,(d->>'at')::timestamptz,d FROM (SELECT key,owner,account,data->'status' AS d FROM mail_changelog WHERE id=$1) j
WHERE d->>'_owner'=owner AND d->>'_account'=account
ON CONFLICT(owner) DO UPDATE SET account=excluded.account, at=excluded.at, data=excluded.data RETURNING owner AS key;

-- name: put_preferences(id) -> Applied
INSERT INTO mail_preferences(id,data)
SELECT owner,data->'preferences' FROM mail_changelog WHERE id=$1 AND jsonb_typeof(data->'preferences')='object'
ON CONFLICT(id) DO UPDATE SET data=excluded.data RETURNING id AS key;

-- name: nodes(owner, account, ids)
SELECT id, thread FROM mail_thread_nodes WHERE owner=$1 AND account=$2 AND id=ANY($3);

-- name: peers(owner, account, keys, identifiers, subjects, first, last)
SELECT thread_id,message_id,date,subject_key FROM mail_messages WHERE owner=$1 AND account=$2
AND (key=ANY($3) OR message_id=ANY($4) OR (subject_key=ANY($5) AND date BETWEEN $6 AND $7));

-- name: merge_nodes(owner, account, roots, targets)
UPDATE mail_thread_nodes SET thread=n.target FROM unnest($3::text[],$4::text[]) n(root,target)
WHERE owner=$1 AND account=$2 AND thread=n.root;

-- name: put_nodes(owner, account, ids, identifiers, threads)
INSERT INTO mail_thread_nodes (id,owner,account,identifier,thread)
SELECT n.id,$1,$2,n.identifier,n.thread FROM unnest($3::text[],$4::text[],$5::text[]) n(id,identifier,thread)
ON CONFLICT(id) DO UPDATE SET owner=excluded.owner, account=excluded.account, identifier=excluded.identifier, thread=excluded.thread;

-- name: email_dates(dates)
SELECT d::timestamptz AS "date!" FROM unnest($1::text[]) d;

-- name: insert_move(id, owner, account, actor, transaction, kind, from_folder, from_uid, from_validity, target, cur_folder, cur_uid, cur_validity, marker, until?, state, return_target, undo, cleanup, next_attempt?, error, created, expires?)
INSERT INTO mail_moves (id, owner, account, actor, transaction, kind, from_folder, from_uid, from_validity, target, cur_folder, cur_uid, cur_validity, marker, until, state, return_target, undo, cleanup, next_attempt, error, created, expires)
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23) ON CONFLICT DO NOTHING;

-- name: save_move(id, owner, account, actor, transaction, kind, from_folder, from_uid, from_validity, target, cur_folder, cur_uid, cur_validity, marker, until?, state, return_target, undo, cleanup, next_attempt?, error, created, expires?)
UPDATE mail_moves SET (actor, transaction, kind, from_folder, from_uid, from_validity, target, cur_folder, cur_uid, cur_validity, marker, until, state, return_target, undo, cleanup, next_attempt, error, created, expires)
= ($4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23) WHERE id=$1 AND owner=$2 AND account=$3;

-- name: load_move(id, owner, account) -> Move
SELECT id, owner, account, actor, transaction, kind, from_folder, from_uid, from_validity, target, cur_folder, cur_uid, cur_validity, marker, until, state, return_target, undo, cleanup, next_attempt, error, created, expires
FROM mail_moves WHERE id=$1 AND owner=$2 AND account=$3;

-- name: relocation(id, owner, account) -> Move
SELECT id, owner, account, actor, transaction, kind, from_folder, from_uid, from_validity, target, cur_folder, cur_uid, cur_validity, marker, until, state, return_target, undo, cleanup, next_attempt, error, created, expires
FROM mail_moves WHERE id=$1 AND owner=$2 AND account=$3 AND state IN ('moved','snoozed');

-- name: snoozed_at(owner, account, folder, uid, validity) -> Move
SELECT id, owner, account, actor, transaction, kind, from_folder, from_uid, from_validity, target, cur_folder, cur_uid, cur_validity, marker, until, state, return_target, undo, cleanup, next_attempt, error, created, expires
FROM mail_moves WHERE owner=$1 AND account=$2 AND kind='snooze' AND state='snoozed' AND cur_folder=$3 AND cur_uid=$4 AND cur_validity=$5 LIMIT 1;

-- Which kinds of jobs are due. A push device is due when there is news, its session ended, or a minute has passed.
-- name: due()
SELECT EXISTS(SELECT FROM mail_rule_applications WHERE state='pending' AND (next_attempt IS NULL OR next_attempt<=now()))
    OR EXISTS(SELECT FROM mail_rule_jobs WHERE state='pending' AND next_attempt<=now()) AS "rules!",
  EXISTS(SELECT FROM mail_push_devices d WHERE next_attempt<=now() AND (next_attempt<=now()-interval '1 minute'
    OR EXISTS(SELECT FROM mail_changelog c WHERE c.owner=d.owner AND c.account=d.account AND c.committed AND c.seq>d.cursor)
    OR NOT EXISTS(SELECT FROM auth a WHERE a.id=d.session AND a.kind='session' AND a.email=split_part(d.owner,chr(10),1) AND a.expires>now()))) AS "push!",
  EXISTS(SELECT FROM mail_folder_ops WHERE state='pending' AND next_attempt<=now())
    OR EXISTS(SELECT FROM mail_outbox WHERE status='pending' AND send_at<=now() AND retry_at<=now())
    OR EXISTS(SELECT FROM mail_moves WHERE state IN ('moving','waking','moved','snoozed','awake','undone') AND next_attempt<=now()) AS "mail!";

-- name: due_move() -> Move
SELECT id, owner, account, actor, transaction, kind, from_folder, from_uid, from_validity, target, cur_folder, cur_uid, cur_validity, marker, until, state, return_target, undo, cleanup, next_attempt, error, created, expires
FROM mail_moves WHERE state IN ('moving','waking','moved','snoozed','awake','undone') AND next_attempt<=now() ORDER BY next_attempt LIMIT 1;

-- name: moves_for_rename(owner, account) -> Move
SELECT id, owner, account, actor, transaction, kind, from_folder, from_uid, from_validity, target, cur_folder, cur_uid, cur_validity, marker, until, state, return_target, undo, cleanup, next_attempt, error, created, expires
FROM mail_moves WHERE owner=$1 AND account=$2;

-- name: decorations(owner, account, folders, uids, validities, markers) -> Move
SELECT id, owner, account, actor, transaction, kind, from_folder, from_uid, from_validity, target, cur_folder, cur_uid, cur_validity, marker, until, state, return_target, undo, cleanup, next_attempt, error, created, expires
FROM mail_moves WHERE owner=$1 AND account=$2 AND state IN ('snoozed','moved','moving','failed')
AND (marker=ANY($6) OR (cur_folder,cur_uid,cur_validity) IN (SELECT * FROM unnest($3::text[],$4::text[],$5::bigint[]))) ORDER BY created;

-- name: pause_moves(id, owner)
UPDATE mail_moves SET next_attempt=now()+interval '30 seconds' WHERE id=$1 AND owner=$2 AND next_attempt<=now();

-- name: insert_rename(id, owner, account, actor, transaction, from_name, to_name, delimiter, generations, validity, state, next_attempt, created, expires?, references_updated, error)
INSERT INTO mail_folder_ops (id, owner, account, actor, transaction, from_name, to_name, delimiter, generations, validity, state, next_attempt, created, expires, references_updated, error)
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16);

-- name: folder_op(id, owner, account) -> FolderOp
SELECT id, owner, account, actor, transaction, from_name, to_name, delimiter, generations, validity, state, next_attempt, created, expires, references_updated, error
FROM mail_folder_ops WHERE id=$1 AND owner=$2 AND account=$3;

-- name: cancellable(id, owner, account) -> FolderOp
SELECT id, owner, account, actor, transaction, from_name, to_name, delimiter, generations, validity, state, next_attempt, created, expires, references_updated, error
FROM mail_folder_ops WHERE id=$1 AND owner=$2 AND account=$3 AND state='pending' AND NOT references_updated;

-- name: pending_renames(owner, account) -> FolderOp
SELECT id, owner, account, actor, transaction, from_name, to_name, delimiter, generations, validity, state, next_attempt, created, expires, references_updated, error
FROM mail_folder_ops WHERE owner=$1 AND account=$2 AND state='pending' ORDER BY created;

-- name: done_renames(owner, account) -> FolderOp
SELECT id, owner, account, actor, transaction, from_name, to_name, delimiter, generations, validity, state, next_attempt, created, expires, references_updated, error
FROM mail_folder_ops WHERE owner=$1 AND account=$2 AND state='done' ORDER BY created;

-- name: due_rename() -> FolderOp
SELECT id, owner, account, actor, transaction, from_name, to_name, delimiter, generations, validity, state, next_attempt, created, expires, references_updated, error
FROM mail_folder_ops WHERE state='pending' AND next_attempt<=now() ORDER BY created LIMIT 1;

-- name: pause_folder_ops(id, owner)
UPDATE mail_folder_ops SET next_attempt=now()+interval '30 seconds' WHERE id=$1 AND owner=$2;

-- name: insert_rule(owner, account, job)
INSERT INTO mail_rule_jobs (id, owner, account, source_folder, source_uid, source_validity, source_key, subject, actions, step, state, created, next_attempt, attempts, error, expires)
SELECT d->>'id',$1,$2,d#>>'{source,folder}',d#>>'{source,id}',(d#>>'{source,validity}')::bigint,d->>'_sourceKey',
    d->>'subject',d->'actions',(d->>'step')::int,d->>'state',(d->>'created')::timestamptz,(d->>'_nextAttempt')::timestamptz,
    (d->>'_attempts')::int,coalesce(d->>'error',''),(d->>'_expires')::timestamptz
FROM (SELECT $3::jsonb AS d) j WHERE d->>'_owner'=$1::text AND d->>'_account'=$2::text
ON CONFLICT DO NOTHING;

-- name: due_rule() -> RuleJob
SELECT id, owner, account, source_folder, source_uid, source_validity, source_key, subject, actions, step, state, created, next_attempt, attempts, error, expires
FROM mail_rule_jobs WHERE state='pending' AND next_attempt<=now() ORDER BY created LIMIT 1;

-- name: rule(id, owner, account) -> RuleJob
SELECT id, owner, account, source_folder, source_uid, source_validity, source_key, subject, actions, step, state, created, next_attempt, attempts, error, expires
FROM mail_rule_jobs WHERE id=$1 AND owner=$2 AND account=$3 AND state='pending';

-- name: open_rules(owner, account) -> RuleJob
SELECT id, owner, account, source_folder, source_uid, source_validity, source_key, subject, actions, step, state, created, next_attempt, attempts, error, expires
FROM mail_rule_jobs WHERE owner=$1 AND account=$2 AND state IN ('pending','failed') ORDER BY created DESC LIMIT 30;

-- name: rules_for_rename(owner, account) -> RuleJob
SELECT id, owner, account, source_folder, source_uid, source_validity, source_key, subject, actions, step, state, created, next_attempt, attempts, error, expires
FROM mail_rule_jobs WHERE owner=$1 AND account=$2 AND state IN ('pending','failed');

-- name: pause_rule_jobs(id, owner)
UPDATE mail_rule_jobs SET next_attempt=now()+interval '30 seconds' WHERE id=$1 AND owner=$2;

-- name: insert_application(id, owner, account, rules?, folder, validity, max_uid, after, scanned, matched, state, error, created, expires?)
INSERT INTO mail_rule_applications (id, owner, account, rules, folder, validity, max_uid, after, scanned, matched, state, error, created, expires)
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14) ON CONFLICT DO NOTHING;

-- name: due_application() -> Application
SELECT id, owner, account, rules, folder, validity, max_uid, after, scanned, matched, state, error, created, expires
FROM mail_rule_applications WHERE state='pending' AND (next_attempt IS NULL OR next_attempt<=now()) ORDER BY created LIMIT 1;

-- name: application(id) -> Application
SELECT id, owner, account, rules, folder, validity, max_uid, after, scanned, matched, state, error, created, expires
FROM mail_rule_applications WHERE id=$1 AND state='pending';

-- name: applications(owner, account) -> Application
SELECT id, owner, account, rules, folder, validity, max_uid, after, scanned, matched, state, error, created, expires
FROM mail_rule_applications WHERE owner=$1 AND account=$2 ORDER BY created DESC LIMIT 5;

-- name: applications_for_rename(owner, account) -> Application
SELECT id, owner, account, rules, folder, validity, max_uid, after, scanned, matched, state, error, created, expires
FROM mail_rule_applications WHERE owner=$1 AND account=$2 AND state='pending';

-- name: pause_rule_applications(id, owner)
UPDATE mail_rule_applications SET next_attempt=now()+interval '30 seconds' WHERE id=$1 AND owner=$2;

-- name: claim_send(id) -> Outbox
UPDATE mail_outbox SET status='sending' WHERE id=$1 AND status='pending' AND send_at<=now() AND retry_at<=now()
RETURNING id, owner, account, payload, send_at, created, status, retry_at, error, actor, payload_expires;

-- name: receipt(id, owner) -> Outbox
SELECT id, owner, account, payload, send_at, created, status, retry_at, error, actor, payload_expires
FROM mail_outbox WHERE id=$1 AND owner=$2;

-- name: outbox_message(id, owner, account) -> Outbox
SELECT id, owner, account, payload, send_at, created, status, retry_at, error, actor, payload_expires
FROM mail_outbox WHERE id=$1 AND owner=$2 AND account=$3;

-- name: outbox(owner, account) -> Outbox
SELECT id, owner, account, payload, send_at, created, status, retry_at, error, actor, payload_expires
FROM mail_outbox WHERE owner=$1 AND account=$2 AND status NOT IN ('sent','cancelled','restored') ORDER BY created DESC LIMIT 100;

-- name: due_send() -> Outbox
SELECT id, owner, account, payload, send_at, created, status, retry_at, error, actor, payload_expires
FROM mail_outbox WHERE status='pending' AND send_at<=now() AND retry_at<=now() ORDER BY send_at LIMIT 1;

-- name: restorable(id, owner, account) -> Outbox
SELECT id, owner, account, payload, send_at, created, status, retry_at, error, actor, payload_expires
FROM mail_outbox WHERE id=$1 AND owner=$2 AND account=$3 AND status IN ('uncertain','restored');

-- name: pause_outbox(id, owner)
UPDATE mail_outbox SET retry_at=now()+interval '30 seconds' WHERE id=$1 AND owner=$2;

-- name: put_device(id, owner, account, session, name, zone, payload, cursor, next_attempt, error)
INSERT INTO mail_push_devices (id, owner, account, session, name, zone, payload, "cursor", next_attempt, error)
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
ON CONFLICT(id) DO UPDATE SET owner=$2, account=$3, session=$4, name=$5, zone=$6, payload=$7, "cursor"=$8, next_attempt=$9, error=$10;

-- name: devices(owner, account) -> Device
SELECT id, owner, account, session, name, zone, payload, "cursor", next_attempt, error
FROM mail_push_devices WHERE owner=$1 AND account=$2;

-- name: due_devices() -> Device
SELECT id, owner, account, session, name, zone, payload, "cursor", next_attempt, error
FROM mail_push_devices d WHERE next_attempt<=now() AND (next_attempt<=now()-interval '1 minute'
    OR EXISTS(SELECT FROM mail_changelog c WHERE c.owner=d.owner AND c.account=d.account AND c.committed AND c.seq>d.cursor)
    OR NOT EXISTS(SELECT FROM auth a WHERE a.id=d.session AND a.kind='session' AND a.email=split_part(d.owner,chr(10),1) AND a.expires>now())) ORDER BY next_attempt LIMIT 20;

-- name: reschedule(id, owner, account, until?)
UPDATE mail_moves SET until=$4,next_attempt=$4 WHERE id=$1 AND owner=$2 AND account=$3 AND state='snoozed' RETURNING id;

-- name: wake(id, owner, account, target, undo, automatic)
UPDATE mail_moves SET state='waking',return_target=$4,undo=$5,next_attempt=now() WHERE id=$1 AND owner=$2 AND account=$3
AND state IN ('snoozed','moved') AND (NOT $6::bool OR (state='snoozed' AND next_attempt<=now()));

-- name: move_error(id, owner, account, permanent)
UPDATE mail_moves SET
    error=CASE WHEN $4::bool THEN 'The message location changed or the mailbox cannot retain move markers. Refresh before trying again.' ELSE 'Message could not be relocated. It will be checked before retrying.' END,
    next_attempt=CASE WHEN $4 THEN NULL ELSE now()+interval '1 minute' END,
    state=CASE WHEN $4 THEN 'failed' ELSE state END WHERE id=$1 AND owner=$2 AND account=$3;

-- name: move_paused(id, owner, account)
UPDATE mail_moves SET next_attempt=now()+interval '1 minute',error='Relocation is paused; check the connected account and message location.' WHERE id=$1 AND owner=$2 AND account=$3 AND state NOT IN ('failed','cancelled') AND next_attempt<=now();

-- name: rename_pending(owner, account)
SELECT EXISTS(SELECT FROM mail_folder_ops WHERE owner=$1 AND account=$2 AND state='pending') AS "pending!";

-- name: rewriting(id, owner, account)
UPDATE mail_folder_ops SET references_updated=true WHERE id=$1 AND owner=$2 AND account=$3 AND state='pending';

-- name: finish_rename(id, owner, account, state)
UPDATE mail_folder_ops SET state=$4, expires=now()+interval '14 days' WHERE id=$1 AND owner=$2 AND account=$3 AND state='pending';

-- name: retry_rename(id, owner, account)
UPDATE mail_folder_ops SET next_attempt=now(),error='' WHERE id=$1 AND owner=$2 AND account=$3 AND state='pending';

-- name: cancel_rename(id, owner, account)
UPDATE mail_folder_ops SET state='cancelled',expires=now()+interval '14 days',error='' WHERE id=$1 AND owner=$2 AND account=$3 AND state='pending' AND NOT references_updated RETURNING id;

-- name: rename_failed(id, error)
UPDATE mail_folder_ops SET next_attempt=now()+interval '1 minute',error=CASE WHEN length($2::text)>500 THEN left($2,500)||'…' ELSE $2 END WHERE id=$1 AND state='pending';

-- name: rewrite_rule(id, owner, account, folder, actions)
UPDATE mail_rule_jobs SET source_folder=$4, actions=$5 WHERE id=$1 AND owner=$2 AND account=$3;

-- name: rewrite_application(id, folder, rules?)
UPDATE mail_rule_applications SET folder=$2, rules=$3 WHERE id=$1 AND state='pending';

-- name: payloads(owner, account, after?)
SELECT id,payload AS "payload!" FROM mail_outbox WHERE owner=$1 AND account=$2 AND payload IS NOT NULL AND status IN ('pending','sending','uncertain','cancelled','restored') AND ($3::text IS NULL OR id>$3) ORDER BY id LIMIT 1;

-- name: rewrite_payload(id, owner, account, old, new_payload)
UPDATE mail_outbox SET payload=$5 WHERE id=$1 AND owner=$2 AND account=$3 AND payload=$4;

-- name: advance_application(id, rules?, folder, validity, max_uid, after, scanned, matched, state, error)
UPDATE mail_rule_applications SET (rules,folder,validity,max_uid,after,scanned,matched,state,error,expires)
    = ($2,$3,$4,$5,$6,$7,$8,$9,$10,CASE WHEN $9='done' THEN now()+interval '14 days' ELSE expires END) WHERE id=$1 AND state='pending';

-- name: finish_application(id, state, error)
UPDATE mail_rule_applications SET state=$2,error=$3,expires=now()+interval '14 days' WHERE id=$1;

-- name: advance_rule(id, owner, account, step, done)
UPDATE mail_rule_jobs SET step=$4,error='',state=CASE WHEN $5::bool THEN 'done' ELSE state END,
    expires=CASE WHEN $5 THEN now()+interval '14 days' ELSE expires END WHERE id=$1 AND owner=$2 AND account=$3 AND state='pending';

-- name: rule_wait_rename(id)
UPDATE mail_rule_jobs SET next_attempt=now()+interval '10 seconds',error='Paused until folder rename recovery completes.' WHERE id=$1;

-- name: rule_failed(id, error, attempts)
UPDATE mail_rule_jobs SET state=CASE WHEN $3::int>=5 THEN 'failed' ELSE 'pending' END,
    error=CASE WHEN length($2::text)>500 THEN left($2,500)||'…' ELSE $2 END,attempts=$3,
    next_attempt=now()+$3*interval '1 minute',expires=CASE WHEN $3>=5 THEN now()+interval '14 days' ELSE expires END WHERE id=$1;

-- name: retry_rule(id, owner, account)
UPDATE mail_rule_jobs SET state='pending',attempts=0,error='',next_attempt=now(),expires=NULL WHERE id=$1 AND owner=$2 AND account=$3 AND state='failed';

-- name: forwarded(id, owner, account)
SELECT EXISTS(SELECT FROM mail_outbox WHERE id=$1 AND owner=$2 AND account=$3) AS "sent!";

-- name: queue(id, owner, account, payload, send_at, actor)
INSERT INTO mail_outbox(id,owner,account,payload,send_at,created,status,actor) VALUES($1,$2,$3,$4,$5,now(),'pending',$6) ON CONFLICT DO NOTHING;

-- name: cancel_send(id, owner, account)
UPDATE mail_outbox SET status='cancelled',payload_expires=now()+interval '14 days' WHERE id=$1 AND owner=$2 AND account=$3 AND status='pending' RETURNING id;

-- name: restore(id, owner, account)
UPDATE mail_outbox SET status='restored',payload_expires=now()+interval '14 days' WHERE id=$1 AND owner=$2 AND account=$3 AND status IN ('uncertain','restored');

-- name: interrupted()
UPDATE mail_outbox SET status='uncertain',error='Server restarted during delivery; check Sent before retrying.' WHERE status='sending';

-- name: finish_send(id, owner, status, error)
UPDATE mail_outbox SET status=$3,error=$4,
    retry_at=CASE WHEN $3='pending' THEN now()+interval '10 seconds' ELSE retry_at END,
    payload_expires=CASE WHEN $3='sent' THEN now()+interval '14 days' ELSE payload_expires END,
    payload=CASE WHEN $3='sent' THEN NULL ELSE payload END WHERE id=$1 AND owner=$2;

-- name: keys()
SELECT public,private FROM mail_push_keys WHERE id='vapid';

-- name: insert_keys(public, private)
INSERT INTO mail_push_keys(id,public,private) VALUES('vapid',$1,$2) ON CONFLICT DO NOTHING;

-- name: device_count(owner, id)
SELECT count(*) AS "count!" FROM mail_push_devices WHERE owner=$1 AND id<>$2;

-- name: device_cursor(id, owner, account)
SELECT "cursor" AS seq FROM mail_push_devices WHERE id=$1 AND owner=$2 AND account=$3;

-- name: remove_device(id, owner, account)
DELETE FROM mail_push_devices WHERE id=$1 AND owner=$2 AND account=$3;

-- name: current_device(id, owner, session, payload)
SELECT id FROM mail_push_devices WHERE id=$1 AND owner=$2 AND session=$3 AND payload=$4;

-- name: drop_device(id, owner, session, payload)
DELETE FROM mail_push_devices WHERE id=$1 AND owner=$2 AND session=$3 AND payload=$4;

-- name: push_unavailable(id, owner, session, payload)
UPDATE mail_push_devices SET next_attempt=now()+interval '1 minute',error='Push unavailable; retrying.' WHERE id=$1 AND owner=$2 AND session=$3 AND payload=$4;

-- name: advance_device(id, owner, session, cursor, next_attempt, error, payload)
UPDATE mail_push_devices SET "cursor"=$4,next_attempt=$5,error=$6 WHERE id=$1 AND owner=$2 AND session=$3 AND payload=$7;

-- name: preferences(owner)
SELECT '{"theme":"system","signal":false,"density":"default","readingFont":"sans","motion":"system","keyPreset":"gmail","keymap":{},"notifications":"none","quietHours":false,"quietStart":"22:00","quietEnd":"07:30","undoSeconds":10,"remoteContent":"block","allowedSenders":[],"stripTracking":true,"vip":[],"identities":[],"rules":[]}'::jsonb || coalesce((SELECT data FROM mail_preferences WHERE id=$1),'{}') AS "data!";

-- name: sweep_changelog()
DELETE FROM mail_changelog WHERE committed AND at<now()-interval '14 days';

-- name: sweep_outbox()
UPDATE mail_outbox SET payload=NULL,payload_expires=NULL WHERE status IN ('sent','cancelled','restored') AND payload_expires<=now();

-- name: unlink_outbox(owner)
UPDATE mail_outbox SET status='cancelled' WHERE owner=$1 AND status='pending';

-- name: unlink_moves(owner)
UPDATE mail_moves SET state='cancelled',expires=now()+interval '14 days',next_attempt=NULL WHERE owner=$1;

-- name: unlink_folder_ops(owner)
UPDATE mail_folder_ops SET state='cancelled',expires=now()+interval '14 days' WHERE owner=$1;

-- name: job_document(id)
SELECT data->'ruleJob' AS data FROM mail_changelog WHERE id=$1;

-- name: sweep_moves()
DELETE FROM mail_moves WHERE expires<now();

-- name: sweep_folder_ops()
DELETE FROM mail_folder_ops WHERE expires<now();

-- name: sweep_rule_jobs()
DELETE FROM mail_rule_jobs WHERE expires<now();

-- name: sweep_rule_applications()
DELETE FROM mail_rule_applications WHERE expires<now();

-- name: unlink_messages(owner)
DELETE FROM mail_messages WHERE owner=$1;

-- name: unlink_folders(owner)
DELETE FROM mail_folders WHERE owner=$1;

-- name: unlink_thread_nodes(owner)
DELETE FROM mail_thread_nodes WHERE owner=$1;

-- name: unlink_changelog(owner)
DELETE FROM mail_changelog WHERE owner=$1;

-- name: unlink_push_devices(owner)
DELETE FROM mail_push_devices WHERE owner=$1;

-- name: unlink_rule_jobs(owner)
DELETE FROM mail_rule_jobs WHERE owner=$1;

-- name: unlink_rule_applications(owner)
DELETE FROM mail_rule_applications WHERE owner=$1;

-- name: unlink_sync_status(owner)
DELETE FROM mail_sync_status WHERE owner=$1;

-- name: unlink_preferences(owner)
DELETE FROM mail_preferences WHERE id=$1;

-- name: unlink_sync_counters(owner)
DELETE FROM mail_sync_counters WHERE owner=$1;

-- name: count_messages(owner, account, folders?, since?, before?, unread)
SELECT count(*) AS "total!" FROM mail_messages WHERE owner=$1 AND account=$2 AND ($3::text[] IS NULL OR folder=ANY($3))
  AND ($4::timestamptz IS NULL OR date >= $4) AND ($5::timestamptz IS NULL OR date < $5)
  AND (NOT $6::bool OR (data->>'unread')::bool);

-- name: list_messages(owner, account, folders?, since?, before?, unread, by_location, skip, take?) -> Message
SELECT data-ARRAY['bodyPlain','bodyHTML','inlineImages'] AS "data!",body_cached FROM mail_messages WHERE owner=$1 AND account=$2 AND ($3::text[] IS NULL OR folder=ANY($3))
  AND ($4::timestamptz IS NULL OR date >= $4) AND ($5::timestamptz IS NULL OR date < $5)
  AND (NOT $6::bool OR (data->>'unread')::bool)
ORDER BY date DESC, CASE WHEN $7::bool THEN folder END COLLATE "C", CASE WHEN $7 THEN uid END COLLATE "C", key
OFFSET greatest($8::bigint,0) LIMIT $9;

-- name: mirror_count(owner, account, folder?, vip?, kinds, patterns)
SELECT count(*) AS "total!" FROM mail_messages CROSS JOIN LATERAL (SELECT CASE WHEN $4::text[] IS NOT NULL OR cardinality($5::text[])>0 THEN mail_messages.data-ARRAY['bodyPlain','bodyHTML','inlineImages'] END AS data OFFSET 0) m WHERE owner=$1 AND account=$2 AND ($3::text IS NULL OR folder=$3)
AND ($4::text[] IS NULL OR m.data->>'from' ~* ANY($4))
AND NOT EXISTS (SELECT FROM unnest($5::text[],$6::text[]) f(kind,pattern)
    WHERE (CASE kind
        WHEN 'from' THEN m.data->>'from' ~* pattern
        WHEN 'subject' THEN m.data->>'subject' ~* pattern
        WHEN 'to' THEN EXISTS (SELECT FROM jsonb_array_elements_text(CASE WHEN jsonb_typeof(m.data->'to')='array' THEN m.data->'to' ELSE '[]' END) r WHERE r ~* pattern)
        WHEN 'in' THEN folder ~* pattern
        WHEN 'unread' THEN (m.data->>'unread')::bool
        WHEN 'read' THEN NOT (m.data->>'unread')::bool
        WHEN 'flagged' THEN coalesce(m.data->>'flagColor','')<>''
        WHEN 'attachment' THEN jsonb_typeof(m.data->'attachments')='array' AND m.data->'attachments'<>'[]'::jsonb
        WHEN 'after' THEN date>=pattern::date::timestamp AT TIME ZONE 'UTC'
        WHEN 'before' THEN date<pattern::date::timestamp AT TIME ZONE 'UTC'
        ELSE m.data->>'subject' ~* pattern OR m.data->>'from' ~* pattern OR m.data->>'snippet' ~* pattern OR EXISTS (SELECT FROM jsonb_array_elements_text(CASE WHEN jsonb_typeof(m.data->'to')='array' THEN m.data->'to' ELSE '[]' END) r WHERE r ~* pattern)
    END) IS NOT TRUE);

-- name: mirror_page(owner, account, folder?, vip?, kinds, patterns, skip, take) -> Message
SELECT m.data AS "data!",body_cached FROM mail_messages CROSS JOIN LATERAL (SELECT mail_messages.data-ARRAY['bodyPlain','bodyHTML','inlineImages'] AS data OFFSET 0) m WHERE owner=$1 AND account=$2 AND ($3::text IS NULL OR folder=$3)
AND ($4::text[] IS NULL OR m.data->>'from' ~* ANY($4))
AND NOT EXISTS (SELECT FROM unnest($5::text[],$6::text[]) f(kind,pattern)
    WHERE (CASE kind
        WHEN 'from' THEN m.data->>'from' ~* pattern
        WHEN 'subject' THEN m.data->>'subject' ~* pattern
        WHEN 'to' THEN EXISTS (SELECT FROM jsonb_array_elements_text(CASE WHEN jsonb_typeof(m.data->'to')='array' THEN m.data->'to' ELSE '[]' END) r WHERE r ~* pattern)
        WHEN 'in' THEN folder ~* pattern
        WHEN 'unread' THEN (m.data->>'unread')::bool
        WHEN 'read' THEN NOT (m.data->>'unread')::bool
        WHEN 'flagged' THEN coalesce(m.data->>'flagColor','')<>''
        WHEN 'attachment' THEN jsonb_typeof(m.data->'attachments')='array' AND m.data->'attachments'<>'[]'::jsonb
        WHEN 'after' THEN date>=pattern::date::timestamp AT TIME ZONE 'UTC'
        WHEN 'before' THEN date<pattern::date::timestamp AT TIME ZONE 'UTC'
        ELSE m.data->>'subject' ~* pattern OR m.data->>'from' ~* pattern OR m.data->>'snippet' ~* pattern OR EXISTS (SELECT FROM jsonb_array_elements_text(CASE WHEN jsonb_typeof(m.data->'to')='array' THEN m.data->'to' ELSE '[]' END) r WHERE r ~* pattern)
    END) IS NOT TRUE)
ORDER BY date DESC,key OFFSET greatest($7::bigint,0) LIMIT least(greatest($8::bigint,1),2000);

-- name: rewrite_move(id, owner, account, from_folder, target, cur_folder, return_target)
UPDATE mail_moves SET from_folder=$4,target=$5,cur_folder=$6,return_target=$7 WHERE id=$1 AND owner=$2 AND account=$3;

-- name: push_window(owner, account, cursor)
SELECT seq, key, at, coalesce(data->'arrival'='true'::jsonb,false) AS "arrival!",
    coalesce(jsonb_typeof(data->'message')='object',false) AS "message!"
FROM mail_changelog WHERE owner=$1 AND account=$2 AND committed AND seq>$3 ORDER BY seq LIMIT 1000;

-- name: zone_clock(zone)
SELECT to_char(now() AT TIME ZONE name,'HH24:MI') AS "clock!" FROM pg_timezone_names WHERE name=$1;
