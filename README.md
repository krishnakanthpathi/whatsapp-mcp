# WhatsApp MCP Server (`whatsapp-mcp`)

A native Python MCP (Model Context Protocol) server for WhatsApp integration powered by `neonize` (Go `whatsmeow` multi-device engine) and `FastMCP`. Connects to your standard mobile phone number via a one-time terminal QR code pairing.

## Features

1. **Identity & Status**:
   - `whatsapp_status`: Returns linked account phone number, push name, and connection state.
   - `whatsapp_login`: Connects and pairs via 8-digit phone pairing code (if `phone_number` given) or QR code image/ASCII (if omitted).
   - `whatsapp_logout`: Unlinks session, invalidates credentials on WhatsApp servers, and deletes local session data.
2. **Text Messaging**:
   - `whatsapp_send_message`: Sends text messages to any international phone number (e.g. `+919876543210`) or group JID (`12345@g.us`).
3. **Media & File Dispatch**:
   - `whatsapp_send_file`: Sends local images, PDFs, Word docs, code files, audio, and videos with optional captions.
4. **Phone Number Verification**:
   - `whatsapp_check_number`: Verifies if an explicit phone number is registered on WhatsApp.
5. **Contact & Alias Management**:
   - `whatsapp_set_alias`: Maps a friendly contact name (e.g. `dad`, `Rahul`) to an international phone number or group JID in `aliases.json`.
   - `whatsapp_list_aliases`: Lists all configured contact aliases and their mapped numbers.
   - `whatsapp_delete_alias`: Removes a saved contact alias.
   - **Addressing**: Supports raw phone numbers (`+919876543210`), group JIDs (`12345@g.us`), or saved contact aliases. Unrecognized contact names are safely rejected to prevent misrouting.

---

## One-Time Device Pairing

Before starting the MCP server, link your mobile number by running:

```bash
cd /Users/krishnakanth/Projects/whatsapp-mcp
.venv/bin/python pair.py
```

Scan the printed QR code with your phone (**WhatsApp > Settings > Linked Devices > Link a Device**). 
The session will be saved locally to `whatsapp.sqlite3`. You only need to do this once.

---

## Antigravity MCP Configuration

Add this entry to your `~/.gemini/config/mcp_config.json`:

```json
{
  "mcpServers": {
    "whatsapp-mcp": {
      "command": "/Users/krishnakanth/Projects/whatsapp-mcp/.venv/bin/python3",
      "args": [
        "/Users/krishnakanth/Projects/whatsapp-mcp/server.py"
      ],
      "env": {
        "PYTHONPATH": "/Users/krishnakanth/Projects/whatsapp-mcp"
      }
    }
  }
}
```
