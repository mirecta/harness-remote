#!/usr/bin/env bash
# Usage: deploy/install-worker.sh [pc-ssh-host]
# Installs the harness binary as `harnessr` + the worker user service on this PC (no argument) or on another PC over SSH.
# The PC must reach the server with `ssh server` using a key without an interactive prompt.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN=target/docker/release/harness
[ -x "$BIN" ] || BIN=target/release/harness
[ -x "$BIN" ] || { echo "run deploy/build.sh first"; exit 1; }
if [ $# -ge 1 ]; then
  HOST="$1"
  scp -q "$BIN" "$HOST":/tmp/harness.new
  scp -q deploy/harnessr-worker.service "$HOST":/tmp/harnessr-worker.service
  RUN="ssh $HOST bash -s"
else
  install -m 755 "$BIN" /tmp/harness.new
  install -m 644 deploy/harnessr-worker.service /tmp/harnessr-worker.service
  RUN="bash -s"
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
if [ -d ~/.config/harness ] && [ ! -e ~/.config/harnessr ]; then
  mkdir -p ~/.config/harnessr
  if [ -f ~/.config/harness/projects.toml ] && grep -q "^# Managed by \`harness" ~/.config/harness/projects.toml; then
    sed 's/`harness init`/`harnessr init`/' ~/.config/harness/projects.toml > ~/.config/harnessr/projects.toml && rm ~/.config/harness/projects.toml
  fi
  if [ -f ~/.config/harness/worker.toml ] && grep -q "harness worker\|harness init" ~/.config/harness/worker.toml; then
    mv ~/.config/harness/worker.toml ~/.config/harnessr/worker.toml
  fi
  rmdir ~/.config/harness 2>/dev/null || true
fi
mkdir -p ~/.local/bin ~/.config/systemd/user ~/.config/harnessr
install -m 755 /tmp/harness.new ~/.local/bin/harnessr
install -m 644 /tmp/harnessr-worker.service ~/.config/systemd/user/harnessr-worker.service
rm -f /tmp/harness.new /tmp/harnessr-worker.service
~/.local/bin/harnessr commands   # /join, /next, /task, /done, /board, /handoff, /note for Claude Code and Zed
systemctl --user daemon-reload
systemctl --user enable --now harnessr-worker
systemctl --user restart harnessr-worker
loginctl show-user "$USER" -p Linger | grep -q yes || echo "tip: 'sudo loginctl enable-linger $USER' keeps the worker running while you are logged out"
sleep 2; systemctl --user --no-pager --lines=5 status harnessr-worker
echo; echo "Next: in each project folder run  harnessr init"
REMOTE
