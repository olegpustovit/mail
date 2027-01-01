## Local checks

Run checks on the host before pushing; this fork does not use GitHub Actions.
Use stable Rust, the Mote CLI tag pinned in Cargo.toml, Bun and a disposable
PostgreSQL 18 database with CREATEDB rights (`APP_DATABASE_URL`, never production).

```sh
(cd ui && bun install --frozen-lockfile && bunx playwright install chromium)
make ui-test
make test parity
```

Before a release, run `make check` for the additional budgets and `make release-stage`
to stage the arm64 binary locally. Staging does not deploy it.

## Deploy

See [Deploy in the README](README.md#deploy).
