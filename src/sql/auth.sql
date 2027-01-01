-- name: sweep()
DELETE FROM auth WHERE expires < now();

-- name: record(id,kind) -> Record
SELECT subject,email,data,client_id,redirect,challenge,resource,family
FROM auth WHERE id=$1 AND kind=$2 AND expires > now();

-- name: take_consent(id) -> Record
DELETE FROM auth WHERE id=$1 AND kind='consent' AND expires > now()
RETURNING subject,email,data,client_id,redirect,challenge,resource,family;

-- name: put(id,kind,email,subject,data,seconds)
INSERT INTO auth (id,kind,email,subject,data,created,expires)
VALUES ($1,$2,$3,$4,$5,now(),now()+$6::integer*interval '1 second');

-- name: code(id,email,subject,client_id,redirect,challenge,resource)
INSERT INTO auth (id,kind,email,subject,client_id,redirect,challenge,resource,created,expires)
VALUES ($1,'code',$2,$3,$4,$5,$6,$7,now(),now()+interval '5 minutes');

-- Serialize rotation with family/client revocation, including across processes.
-- name: lock_client(client_id)
SELECT pg_advisory_xact_lock(hashtextextended($1, 0))::text AS lock;

-- name: rotate(id,kind,access,refresh,family)
WITH used AS (
 DELETE FROM auth WHERE id=$1 AND kind=$2 AND expires>now() RETURNING *
)
INSERT INTO auth (id,kind,email,subject,client_id,redirect,challenge,resource,family,data,created,last_used,expires)
SELECT t.id,t.kind,u.email,u.subject,u.client_id,u.redirect,u.challenge,u.resource,$5,u.data,
       coalesce(u.created,now()),u.last_used,now()+t.ttl
FROM used u CROSS JOIN (VALUES ($3::text,'access',interval '1 hour'),($4::text,'refresh',interval '720 hours')) t(id,kind,ttl)
RETURNING id;

-- name: revoke_family(family,email,client_id)
DELETE FROM auth WHERE family=$1 AND kind IN ('access','refresh') AND email=$2 AND client_id=$3;

-- name: touch(id)
UPDATE auth SET last_used=now() WHERE id=$1 AND kind='access' AND expires>now() RETURNING id;

-- name: revoke_client(email,client_id)
DELETE FROM auth WHERE email=$1 AND client_id=$2 AND kind IN ('access','refresh','code');

-- name: clients(email)
SELECT a.client_id AS "client_id!", c.data AS "data?", min(a.created) AS granted,max(a.last_used) AS last_used
FROM auth a LEFT JOIN auth c ON c.kind='client' AND c.id=rtrim(translate(encode(sha256(convert_to(a.client_id,'UTF8')), 'base64'),'+/','-_'),'=')
WHERE a.email=$1 AND a.kind IN ('access','refresh') AND a.expires>now() AND a.client_id<>''
GROUP BY a.client_id,c.data ORDER BY max(a.last_used) DESC NULLS LAST;

-- name: active_session(email,id)
SELECT id FROM auth WHERE email=$1 AND id=$2 AND kind='session' AND expires>now();

-- name: sessions(email)
SELECT id,data,created,expires AS "expires!" FROM auth WHERE email=$1 AND kind='session' AND expires>now();

-- name: logout(id)
DELETE FROM auth WHERE id=$1 AND kind='session';

-- name: revoke_other_sessions(email,id)
DELETE FROM auth WHERE email=$1 AND kind='session' AND id<>$2;

-- name: bind(subject,email)
INSERT INTO identities(subject,email,created) VALUES ($1,$2,now()) ON CONFLICT DO NOTHING;

-- name: owner(subject)
SELECT email FROM identities WHERE subject=$1;

-- name: subject(email)
SELECT subject FROM identities WHERE email=$1;

-- name: owners()
SELECT email AS "scope!" FROM accounts WHERE length(secret)>0 UNION ALL SELECT scope FROM linked_mailboxes;

-- name: mailboxes(owner,address?)
SELECT address AS "address!",provider AS "provider!",scope AS "scope!",mailbox_id AS "mailbox_id!" FROM (
 SELECT icloud_email AS address,'icloud' AS provider,email AS scope,mailbox_id,0 AS priority FROM accounts WHERE email=$1 AND length(secret)>0
 UNION ALL SELECT address,provider,scope,'',1 FROM linked_mailboxes WHERE owner=$1
) boxes WHERE $2::text IS NULL OR address=$2 ORDER BY priority,address;

-- name: credentials(owner,scope)
SELECT 'icloud' AS "provider!",icloud_email AS "address!",secret AS "secret!" FROM accounts WHERE email=$1 AND $2::text=$1 AND secret IS NOT NULL
UNION ALL SELECT provider,address,secret FROM linked_mailboxes WHERE owner=$1 AND scope=$2 AND $1<>$2;

-- name: create_primary(owner,address,secret,generation)
INSERT INTO accounts(email,icloud_email,secret,mailbox_id) VALUES ($1,$2,$3,$4) ON CONFLICT (email) DO NOTHING RETURNING email;

-- name: save_primary(owner,address,secret,generation)
INSERT INTO accounts(email,icloud_email,secret) VALUES ($1,$2,$3)
ON CONFLICT (email) DO UPDATE SET icloud_email=EXCLUDED.icloud_email, secret=EXCLUDED.secret,
 mailbox_id=CASE WHEN accounts.mailbox_id<>'' AND accounts.icloud_email<>EXCLUDED.icloud_email THEN $4 ELSE accounts.mailbox_id END;

-- name: save_mailbox(owner,address,provider,scope,secret)
INSERT INTO linked_mailboxes(owner,address,provider,scope,secret) VALUES ($1,$2,$3,$4,$5)
ON CONFLICT (owner,address) DO UPDATE SET secret=EXCLUDED.secret WHERE linked_mailboxes.provider=EXCLUDED.provider RETURNING scope;

-- name: delete_primary(owner,address?,generation?)
DELETE FROM accounts WHERE email=$1 AND ($2::text IS NULL OR (icloud_email=$2 AND mailbox_id=$3)) RETURNING email;

-- name: delete_mailbox(owner,scope)
DELETE FROM linked_mailboxes WHERE owner=$1 AND scope=$2;
