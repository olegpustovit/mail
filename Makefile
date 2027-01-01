MOTE ?= mote
export APP_DATABASE_URL ?= postgres://postgres:mail@127.0.0.1:36083/mail_dev

.PHONY: dev test parity ui-test check release-stage

dev:
	$(MOTE) dev

test:
	$(MOTE) sql --check
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	$(MOTE) t

# Drives the real binary against local IMAP, SMTP and identity peers.
parity:
	cargo build --features parity
	mkdir -p parity/.work
	python3 parity/run.py target/debug/mail > parity/.work/candidate.jsonl
	diff -u parity/baseline.jsonl parity/.work/candidate.jsonl

ui-test:
	cd ui && bun install --frozen-lockfile && bun run test && bun run build && bun run test:browser && bun run test:performance

check: test parity
	python3 parity/check.py

release-stage:
	$(MOTE) ui
	# The build may run in a container, which does not see this shell's environment.
	$(MOTE) build --shipping -- --config "env.MAIL_VERSION='$$(git rev-parse --short HEAD)'"
	rm -rf .release
	mkdir .release
	cp dist/mail-aarch64 .release/mail-server
