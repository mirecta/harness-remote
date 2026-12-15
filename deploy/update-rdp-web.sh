#!/usr/bin/env bash
# Rebuilds the browser RDP client from rust-rdp/web-client and copies it into static/rdp/.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
RDP=${RUST_RDP:-$HOME/git/rust-rdp}
"$RDP/web-client/build.sh"
cp "$RDP/web-client/pkg/rdp_web.js" "$RDP/web-client/pkg/rdp_web_bg.wasm" static/rdp/
echo "static/rdp updated from $(git -C "$RDP" rev-parse --short HEAD)"
