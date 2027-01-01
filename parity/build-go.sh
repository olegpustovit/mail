#!/bin/sh
# Run from the old Go checkout. No production source edits or TLS bypass.
set -eu
cd "$(dirname "$0")/.."
w=parity/.work
mkdir -p "$w"
cache="$HOME/go/pkg/mod/cache/download"
client=github.com/olegpustovit/identity/idclient-go
version=$(awk -v m="$client" '$1 == m {print $2}' go.mod)
for ext in zip info mod; do
  test -s "$cache/$client/@v/$version.$ext" || { echo 'Missing cached private ID client' >&2; exit 1; }
done
for protocol in imap smtp; do
  name=$(echo "$protocol" | tr a-z A-Z)
  sed -e '/^import ($/a\    "os"' \
      -e "s/net.JoinHostPort(host, ${protocol}Port)/os.Getenv(\"MAIL_TEST_${name}_ADDR\")/" \
      "$protocol/client.go" > "$w/$protocol.go"
  grep -q "MAIL_TEST_${name}_ADDR" "$w/$protocol.go"
done
cat > "$w/overlay.json" <<'EOF'
{"Replace":{"/src/imap/client.go":"/work/imap.go","/src/smtp/client.go":"/work/smtp.go"}}
EOF
podman run --rm --security-opt label=disable -v "$PWD:/src:ro" -v "$PWD/$w:/work" \
    -v "$cache:/modules:ro" -w /src \
    -e GOPROXY=file:///modules,https://proxy.golang.org -e GOMODCACHE=/work/modules \
    -e GOCACHE=/work/build -e CGO_ENABLED=0 docker.io/library/golang:1.26 sh -ec '
    go build -overlay=/work/overlay.json -ldflags="-s -w" -o /work/go-host ./cmd/mail
    go build -overlay=/work/overlay.json -ldflags="-s -w" -o /work/go-stdio .'
