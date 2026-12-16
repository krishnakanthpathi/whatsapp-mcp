# `tvbox-wa-bridge` (Rust `rust-tvbox` branch)

Self-hosted Rust WhatsApp Web bridge, loopback HTTP gateway, terminal CLI, and OpenCode MCP server for `tvbox` (ARM64 Linux). Built from scratch around `whatsapp-rust` with strict per-session chat isolation so concurrent chats or bridge restarts cannot misroute files or drop replies.

## Features

- **Single native binary** (~15-25 MB RAM on `tvbox`, no Podman/Node container overhead).
- **Terminal CLI**:
  - `tvbox-wa-bridge login` — displays QR code directly in terminal (plus `--phone` / `--code` 8-character pair code and `status.json` SVG for the web dashboard).
  - `tvbox-wa-bridge logout` — deregisters companion device on WhatsApp servers and clears local auth/session files.
  - `tvbox-wa-bridge status` — shows live gateway health, connected account, active turns, and OpenCode server status.
  - `tvbox-wa-bridge serve` — runs the persistent daemon, OpenCode SSE permission/form handler, and loopback HTTP gateway (`127.0.0.1:49375`).
  - `tvbox-wa-bridge mcp` — zero-idle-RAM JSON-RPC 2.0 stdio MCP server for OpenCode (`whatsapp_status`, `whatsapp_send_message`, `whatsapp_send_file`, `whatsapp_list_chats`, `whatsapp_read_messages`).
- **Per-session chat lock**: Every OpenCode session stays bound to its originating WhatsApp number; cross-chat targeting and ambiguous sends are rejected instead of falling back to a global `lastDigits`.
- **Restart recovery**: Active OpenCode turns are tracked in `pending-turns.json` and completed replies are delivered if the daemon restarts mid-turn.
- **WhatsApp Markdown formatter**: Converts headings, bold/italic/strikethrough, links, compact tables (`<= 52` chars as monospace blocks), and wide tables (as bullet lists).

## Build & Deploy

Cross-compile from Apple Silicon macOS using `cargo-zigbuild`:

```bash
cd /Users/krishnakanth/Projects/whatsapp-mcp-rust
cargo test
./deploy/install.sh
```

## Pairing & Control on `tvbox`

```bash
systemctl --user stop opencode-wa.service
/usr/local/bin/tvbox-wa-bridge login
# or with 8-char phone pairing code:
/usr/local/bin/tvbox-wa-bridge login --phone 91XXXXXXXXXX
systemctl --user start opencode-wa.service
```

To unlink cleanly from terminal:

```bash
/usr/local/bin/tvbox-wa-bridge logout
```
