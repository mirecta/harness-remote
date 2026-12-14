#!/usr/bin/env bash
# Usage: deploy/install.sh [ssh-host]   — installs/updates harnessr on the server (binary, service, nginx, config).
# Also migrates an old install named "harness" (data, config, service, nginx site) — backup first.
set -euo pipefail
HOST="${1:-server}"
cd "$(dirname "$0")/.."
BIN=target/docker/release/harnessr
[ -x "$BIN" ] || { echo "run deploy/build.sh first"; exit 1; }
scp -q "$BIN" "$HOST":/tmp/harnessr.new
scp -q deploy/harnessr.service "$HOST":/tmp/harnessr.service
scp -q deploy/nginx-harnessr.talasek.conf "$HOST":/tmp/nginx-harnessr.conf
scp -q deploy/config.example.toml "$HOST":/tmp/harnessr-config.toml
ssh "$HOST" bash -s <<'REMOTE'
set -euo pipefail
# ---- one-time migration from the old name (only our own files)
if [ -f /etc/systemd/system/harness.service ] && grep -q "shared task board" /etc/systemd/system/harness.service && [ ! -e /var/lib/harnessr ]; then
  echo "migrating harness → harnessr"
  systemctl stop harness
  cp -a /var/lib/harness "/var/lib/harness.bak-$(date +%Y%m%d-%H%M%S)"
  mv /var/lib/harness /var/lib/harnessr
  for f in /var/lib/harnessr/harness.db*; do [ -e "$f" ] && mv "$f" "${f/harness.db/harnessr.db}"; done
  rm -f /var/lib/harnessr/worker.sock
  mkdir -p /etc/harnessr
  if [ -f /etc/harness/config.toml ]; then
    sed -e 's|/var/lib/harness\b|/var/lib/harnessr|; s|harness\.talasek|harnessr.talasek|; s|ssh server harness\b|ssh server harnessr|; s|/etc/harness/|/etc/harnessr/|' \
      /etc/harness/config.toml > /etc/harnessr/config.toml
    chmod 640 /etc/harnessr/config.toml
    rm /etc/harness/config.toml; rmdir /etc/harness 2>/dev/null || true
  fi
  systemctl disable harness 2>/dev/null || true
  rm -f /etc/systemd/system/harness.service
  if [ -x /usr/local/bin/harness ] && /usr/local/bin/harness --help 2>/dev/null | grep -q worker-link; then rm -f /usr/local/bin/harness; fi
  if [ -f /etc/nginx/sites-available/harness.talasek ] && grep -q "127.0.0.1:8890" /etc/nginx/sites-available/harness.talasek; then
    rm -f /etc/nginx/sites-enabled/harness.talasek /etc/nginx/sites-available/harness.talasek
  fi
fi
# ---- install / update
install -m 755 /tmp/harnessr.new /usr/local/bin/harnessr
mkdir -p /etc/harnessr /var/lib/harnessr
[ -f /etc/harnessr/config.toml ] || install -m 640 /tmp/harnessr-config.toml /etc/harnessr/config.toml
install -m 644 /tmp/harnessr.service /etc/systemd/system/harnessr.service
if ! cmp -s /tmp/nginx-harnessr.conf /etc/nginx/sites-available/harnessr.talasek; then
  install -m 644 /tmp/nginx-harnessr.conf /etc/nginx/sites-available/harnessr.talasek
  ln -sf /etc/nginx/sites-available/harnessr.talasek /etc/nginx/sites-enabled/harnessr.talasek
  nginx -t && systemctl reload nginx
fi
systemctl daemon-reload
systemctl enable --now harnessr
systemctl restart harnessr
rm -f /tmp/harnessr.new /tmp/harnessr.service /tmp/nginx-harnessr.conf /tmp/harnessr-config.toml
systemctl --no-pager --lines=3 status harnessr
REMOTE
