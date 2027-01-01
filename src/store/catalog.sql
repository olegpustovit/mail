WITH rels AS (
    SELECT c.oid, c.relname, c.relkind, c.relrowsecurity, c.relforcerowsecurity, c.relpersistence, c.relam, c.relispartition, c.relhassubclass, c.reloptions, c.relreplident
    FROM pg_class c JOIN pg_namespace n ON c.relnamespace = n.oid
    WHERE n.nspname = $1 AND c.relkind NOT IN ('i','I') AND c.relname <> '_lean_migrations'
), details AS (
    SELECT jsonb_build_array('relation', r.relname, r.relkind, r.relrowsecurity, r.relforcerowsecurity, r.relpersistence <> 'u', r.relam, r.relispartition, r.relhassubclass, r.reloptions, r.relreplident) AS spec FROM rels r
    UNION ALL SELECT jsonb_build_array('column', r.relname, a.attnum, a.attname, a.atttypid, a.atttypmod,
        a.attstorage, to_jsonb(a)->>'attcompression',
        -- PostgreSQL assigns a transient pg_attver on creation.
        ARRAY(SELECT opt FROM unnest(a.attoptions) opt WHERE NOT starts_with(opt,'pg_attver=')),
        a.attnotnull, a.attidentity, a.attgenerated, a.attcollation, pg_get_expr(d.adbin, d.adrelid))
    FROM rels r JOIN pg_attribute a ON a.attrelid = r.oid AND a.attnum > 0 AND NOT a.attisdropped
    LEFT JOIN pg_attrdef d ON d.adrelid = r.oid AND d.adnum = a.attnum
    UNION ALL SELECT jsonb_build_array('constraint', r.relname, c.conname, c.convalidated, c.condeferrable,
        c.condeferred, pg_get_constraintdef(c.oid, true))
    FROM rels r JOIN pg_constraint c ON c.conrelid = r.oid
    UNION ALL SELECT jsonb_build_array('index', r.relname, c.relname, c.relam, i.indisunique,
        (to_jsonb(i)->>'indnullsnotdistinct')::boolean, i.indisprimary, i.indisvalid, i.indisready, i.indislive, c.reloptions, i.indimmediate, i.indnkeyatts, i.indoption::text,
        i.indclass::text, i.indcollation::text,
        ARRAY(SELECT pg_get_indexdef(i.indexrelid, n, false) FROM generate_series(1, i.indnatts) n),
        pg_get_expr(i.indpred, i.indrelid))
    FROM rels r JOIN pg_index i ON i.indrelid = r.oid JOIN pg_class c ON c.oid = i.indexrelid
    UNION ALL SELECT jsonb_build_array('inheritance', r.relname)
    FROM rels r JOIN pg_inherits i ON i.inhrelid = r.oid
    UNION ALL SELECT jsonb_build_array('trigger', r.relname, t.tgname)
    FROM rels r JOIN pg_trigger t ON t.tgrelid = r.oid AND NOT t.tgisinternal
    UNION ALL SELECT jsonb_build_array('policy', r.relname, p.polname)
    FROM rels r JOIN pg_policy p ON p.polrelid = r.oid
    UNION ALL SELECT jsonb_build_array('rule', r.relname, w.rulename)
    FROM rels r JOIN pg_rewrite w ON w.ev_class = r.oid
)
SELECT spec::text FROM details ORDER BY spec::text COLLATE "C" LIMIT 513;
