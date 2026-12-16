#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HOST="${TVBOX_HOST:-tvbox}"
TARGET="${CARGO_TARGET:-aarch64-unknown-linux-musl}"
BIN_LOCAL="$ROOT/target/$TARGET/release/tvbox-wa-bridge"

echo "Building $TARGET release binary with cargo zigbuild..."
(cd "$ROOT" && cargo zigbuild --release --target "$TARGET")

echo "Uploading binary and systemd unit to $HOST..."
scp -q "$BIN_LOCAL" "$HOST:/tmp/tvbox-wa-bridge.new"
scp -q "$ROOT/deploy/opencode-wa.service" "$HOST:/tmp/opencode-wa.service.new"

ssh -o BatchMode=yes "$HOST" '
set -euo pipefail
sudo install -m 0755 -o root -g root /tmp/tvbox-wa-bridge.new /usr/local/bin/tvbox-wa-bridge
rm -f /tmp/tvbox-wa-bridge.new

systemctl --user stop opencode-wa.service 2>/dev/null || true

# Retire Podman Quadlet definition if present so native systemd unit takes over cleanly.
if [ -f /home/kk/.config/containers/systemd/opencode-wa.container ]; then
  mv /home/kk/.config/containers/systemd/opencode-wa.container \
     /home/kk/.config/containers/systemd/opencode-wa.container.disabled-podman
fi

mkdir -p /home/kk/.config/systemd/user
mv /tmp/opencode-wa.service.new /home/kk/.config/systemd/user/opencode-wa.service
chmod 0644 /home/kk/.config/systemd/user/opencode-wa.service

# Convert container mount paths in ~/.config/opencode-wa.env to host paths and preserve allowlist settings.
python3 - << "PY"
import pathlib
env_path = pathlib.Path("/home/kk/.config/opencode-wa.env")
if env_path.exists():
    replacements = {
        "OPENCODE_STATE_FILE": "/home/kk/.local/state/opencode/service.json",
        "OPENCODE_CONFIG_SERVICE_FILE": "/home/kk/.config/opencode/service.json",
        "WA_DATA_DIR": "/home/kk/.local/share/opencode-whatsapp",
    }
    drop_keys = {"WHATSAPP_AUTH_DIR", "SESSIONS_FILE"}
    lines = []
    seen = set()
    for line in env_path.read_text().splitlines():
        if "=" in line and not line.lstrip().startswith("#"):
            k, _ = line.split("=", 1)
            key = k.strip()
            if key in drop_keys:
                continue
            if key in replacements:
                lines.append(f"{key}={replacements[key]}")
                seen.add(key)
                continue
        lines.append(line)
    for k, v in replacements.items():
        if k not in seen:
            lines.append(f"{k}={v}")
    env_path.write_text("\n".join(lines) + "\n")
    env_path.chmod(0o600)
PY

# Point OpenCode global whatsapp MCP server to native Rust stdio subcommand.
python3 - << "PY"
import json, pathlib
p = pathlib.Path("/home/kk/.config/opencode/opencode.json")
cfg = json.loads(p.read_text()) if p.exists() else {}
cfg.setdefault("mcp", {}).setdefault("servers", {})["whatsapp"] = {
    "type": "local",
    "command": ["/usr/local/bin/tvbox-wa-bridge", "mcp"],
}
p.write_text(json.dumps(cfg, indent=2) + "\n")
PY

systemctl --user daemon-reload
systemctl --user enable opencode-wa.service
systemctl --user restart opencode-wa.service
sleep 2
systemctl --user --no-pager status opencode-wa.service | head -n 15
/usr/local/bin/tvbox-wa-bridge status || true
'
