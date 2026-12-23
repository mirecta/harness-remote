#!/usr/bin/env bash
# Usage: deploy/install-worker.sh [--when-idle] [pc-ssh-host]
# Installs harnessr + the worker user service on this PC (no argument) or on another PC over SSH.
# --when-idle: do not restart a running worker (that ends its agents); it restarts itself once no agent is working.
# The PC must reach the server with `ssh server` using a key without an interactive prompt.
set -euo pipefail
cd "$(dirname "$0")/.."
WHEN_IDLE=0
if [ "${1:-}" = "--when-idle" ]; then WHEN_IDLE=1; shift; fi
BIN=target/docker/release/harnessr
[ -x "$BIN" ] || BIN=target/release/harnessr
[ -x "$BIN" ] || { echo "run deploy/build.sh first"; exit 1; }
if [ $# -ge 1 ]; then
  HOST="$1"
  scp -q "$BIN" "$HOST":/tmp/harnessr.new
  scp -q deploy/harnessr-worker.service "$HOST":/tmp/harnessr-worker.service
  RUN="ssh $HOST WHEN_IDLE=$WHEN_IDLE bash -s"
else
  install -m 755 "$BIN" /tmp/harnessr.new
  install -m 644 deploy/harnessr-worker.service /tmp/harnessr-worker.service
  RUN="env WHEN_IDLE=$WHEN_IDLE bash -s"
fi
$RUN <<'REMOTE'
set -euo pipefail
# migrate from the old local name "harness" (only things this project created)
if [ -f ~/.config/systemd/user/harness-worker.service ] && grep -q "harness web UI" ~/.config/systemd/user/harness-worker.service; then
  systemctl --user disable --now harness-worker 2>/dev/null || true
  rm -f ~/.config/systemd/user/harness-worker.service
fi
if [ -x ~/.local/bin/harness ] && ~/.local/bin/harness --help 2>/dev/null | grep -q worker-link; then
  rm -f ~/.local/bin/harness
fi
mkdir -p ~/.local/bin ~/.config/systemd/user ~/.config/harnessr
install -m 755 /tmp/harnessr.new ~/.local/bin/harnessr
install -m 644 /tmp/harnessr-worker.service ~/.config/systemd/user/harnessr-worker.service
rm -f /tmp/harnessr.new /tmp/harnessr-worker.service
~/.local/bin/harnessr commands   # /hssr-* slash commands for Claude Code and Zed
systemctl --user daemon-reload
if [ "$WHEN_IDLE" = 1 ] && systemctl --user is-active -q harnessr-worker; then
  systemctl --user enable harnessr-worker
  echo "installed; the running worker restarts itself once no agent is working"
else
  systemctl --user enable --now harnessr-worker
  systemctl --user restart harnessr-worker
fi
loginctl show-user "$USER" -p Linger | grep -q yes || echo "tip: 'sudo loginctl enable-linger $USER' keeps the worker running while you are logged out"
sleep 2; systemctl --user --no-pager --lines=5 status harnessr-worker
echo; echo "Next: in each project folder run  harnessr init"
REMOTE
