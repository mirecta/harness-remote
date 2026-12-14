#!/usr/bin/env bash
# Usage: deploy/install.sh [ssh-host]   — copies the release binary + config to the server.
set -euo pipefail
HOST="${1:-server}"
cd "$(dirname "$0")/.."
BIN=target/docker/release/harness
[ -x "$BIN" ] || { echo "run deploy/build.sh first"; exit 1; }
scp -q "$BIN" "$HOST":/tmp/harness.new
scp -q deploy/harness.service "$HOST":/tmp/harness.service
scp -q deploy/nginx-harness.talasek.conf "$HOST":/tmp/nginx-harness.conf
scp -q deploy/config.example.toml "$HOST":/tmp/harness-config.toml
ssh "$HOST" bash -s <<'REMOTE'
set -euo pipefail
install -m 755 /tmp/harness.new /usr/local/bin/harness
mkdir -p /etc/harness /var/lib/harness
[ -f /etc/harness/config.toml ] || install -m 640 /tmp/harness-config.toml /etc/harness/config.toml
install -m 644 /tmp/harness.service /etc/systemd/system/harness.service
if [ ! -f /etc/nginx/sites-available/harness.talasek ]; then
  install -m 644 /tmp/nginx-harness.conf /etc/nginx/sites-available/harness.talasek
  ln -sf /etc/nginx/sites-available/harness.talasek /etc/nginx/sites-enabled/harness.talasek
  nginx -t && systemctl reload nginx
fi
systemctl daemon-reload
systemctl enable --now harness
systemctl restart harness
rm -f /tmp/harness.new /tmp/harness.service /tmp/nginx-harness.conf /tmp/harness-config.toml
systemctl --no-pager --lines=3 status harness
REMOTE
