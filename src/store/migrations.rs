//! Adopt only the complete Go schema, never repair it by re-running IF NOT EXISTS.
use crate::db::MIGRATIONS;
use mote_pg::{self as pg, Error, Param, Pg};
use std::io;

fn invalid(reason: &'static str) -> Error {
    io::Error::new(io::ErrorKind::InvalidData, reason).into()
}

async fn catalog(conn: &mut Pg, schema: &str) -> Result<Vec<String>, Error> {
    let mut specs = vec![];
    conn.query(
        include_str!("catalog.sql"),
        &[Param::Text(schema)],
        |mut row| {
            specs.push(row.text().ok().flatten().map(str::to_owned));
        },
    )
    .await?;
    if specs.len() > 512 {
        return Err(invalid("unexpected Mail catalog size"));
    }
    specs
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| invalid("invalid catalog row"))
}

/// Use a dedicated connection: closing it releases the same lock as Go pg.Migrate.
pub async fn migrate(url: &str) -> Result<(), Error> {
    let mut db = Pg::connect(url).await?;
    db.batch("SELECT pg_advisory_lock(7710001)").await?;
    let mut state = None;
    db.query("SELECT current_schema()::text,
              to_regclass(format('%I._lean_migrations', current_schema())) IS NOT NULL,
              EXISTS (SELECT FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
                WHERE n.nspname <> current_schema() AND pg_table_is_visible(c.oid)
                AND (c.relname IN ('auth','accounts','linked_mailboxes','identities','_lean_migrations')
                  OR starts_with(c.relname,'mail_')))", &[], |mut row| {
        state = (|| Some((row.text().ok()??.to_owned(),row.bool().ok()??,row.bool().ok()??)))();
    }).await?;
    let (schema, recorded, shadowed) =
        state.ok_or_else(|| invalid("missing current Mail schema"))?;
    if shadowed {
        return Err(invalid(
            "Mail tables resolve outside current schema; check search_path",
        ));
    }
    // An empty history table is not proof of adoption. Never let the
    // idempotent Go DDL fill holes in a partially installed legacy schema.
    let tracked = recorded
        && db
            .query("SELECT 1 FROM _lean_migrations LIMIT 1", &[], |_| {})
            .await?
            != 0;
    if !tracked {
        let actual = catalog(&mut db, &schema).await?;
        if !actual.is_empty() {
            let mut tx = db.transaction().await?;
            tx.batch("SET LOCAL search_path = pg_temp, pg_catalog")
                .await?;
            tx.batch(MIGRATIONS[0].1).await?;
            let mut reference = None;
            tx.query(
                "SELECT nspname::text FROM pg_namespace WHERE oid = pg_my_temp_schema()",
                &[],
                |mut row| {
                    reference = row.text().ok().flatten().map(str::to_owned);
                },
            )
            .await?;
            let expected = catalog(
                &mut tx,
                &reference.ok_or_else(|| invalid("missing reference schema"))?,
            )
            .await?;
            tx.rollback().await?;
            if actual != expected {
                return Err(invalid("existing database differs from the Go Mail schema"));
            }
            pg::adopt(&mut db, MIGRATIONS, 1).await?;
        }
    }
    pg::migrate(&mut db, MIGRATIONS).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_then_restart() {
        pg::test::run(async |schema| {
            migrate(schema.url()).await?;
            migrate(schema.url()).await?;
            let mut db = schema.connect().await?;
            assert_eq!(
                db.query("SELECT 1 FROM _lean_migrations", &[], |_| {})
                    .await? as usize,
                MIGRATIONS.len()
            );
            assert_eq!(
                db.query("SELECT 1 FROM mail_messages", &[], |_| {}).await?,
                0
            );
            Ok(())
        });
    }

    const GO_DDL_HASH: [u8; 32] = [
        185, 233, 115, 219, 191, 156, 76, 92, 163, 238, 46, 181, 109, 183, 79, 108, 108, 114, 101,
        138, 120, 124, 123, 106, 9, 116, 95, 87, 144, 141, 78, 115,
    ];

    #[test]
    fn adopts_go_without_replacing_tables_or_rows() {
        pg::test::run(async |schema| {
            let mut db = schema.connect().await?;
            let go = std::env::var("MAIL_TEST_GO_DDL")
                .map(|p| std::fs::read_to_string(p).unwrap())
                .unwrap_or_else(|_| MIGRATIONS[0].1.into());
            // The original Go constants differ only by blank lines. Pin their
            // normalized bytes even after removing Go from this repository.
            let normalized = go
                .lines()
                .filter(|l| !l.trim().is_empty() && !l.starts_with("--"))
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(pg::sha256(normalized.as_bytes()), GO_DDL_HASH);
            db.batch(&go).await?;
            db.batch(
                "INSERT INTO accounts VALUES ('a','b','legacy','id');
                INSERT INTO mail_sync_counters VALUES ('a',41);
                INSERT INTO mail_push_keys VALUES ('vapid','public','private');
                CREATE TEMP TABLE old_oid AS SELECT 'accounts'::regclass::oid AS id",
            )
            .await?;
            migrate(schema.url()).await?;
            migrate(schema.url()).await?;
            db.batch(&go).await?;
            assert_eq!(
                db.query(
                    "SELECT 1 FROM accounts, mail_sync_counters, mail_push_keys, old_oid o
                WHERE accounts.email=owner AND value=41 AND secret='legacy' AND private='private'
                AND o.id='accounts'::regclass::oid",
                    &[],
                    |_| {}
                )
                .await?,
                1
            );
            assert_eq!(
                db.query("SELECT 1 FROM _lean_migrations", &[], |_| {})
                    .await? as usize,
                MIGRATIONS.len()
            );
            Ok(())
        });
    }

    #[test]
    fn refuses_drift_and_shadowing_without_installing_a_ledger() {
        pg::test::run(async |schema| {
            let mut db = schema.connect().await?;
            db.batch(MIGRATIONS[0].1).await?;
            let empty = pg::test::Schema::create(schema.url().split_once('?').unwrap().0).await?;
            let mixed = format!("{},{}", empty.url(), schema.name());
            let result = migrate(&mixed).await;
            empty.drop_schema().await?;
            assert!(result.unwrap_err().to_string().contains("search_path"));
            for drift in [
                "ALTER TABLE auth SET UNLOGGED",
                "ALTER TABLE auth SET LOGGED; ALTER TABLE mail_moves ALTER COLUMN error DROP NOT NULL",
                "ALTER TABLE mail_moves ALTER COLUMN error SET NOT NULL; DROP INDEX mail_changelog_seq",
            ] {
                db.batch(drift).await?;
                assert!(
                    migrate(schema.url())
                        .await
                        .unwrap_err()
                        .to_string()
                        .contains("differs")
                );
                assert_eq!(
                    db.query(
                        "SELECT 1 WHERE to_regclass('_lean_migrations') IS NOT NULL",
                        &[],
                        |_| {}
                    )
                    .await?,
                    0
                );
            }
            Ok(())
        });
    }
}
