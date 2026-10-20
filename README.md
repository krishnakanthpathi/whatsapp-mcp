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
4. **Contact & Group Discovery**:
   - `whatsapp_list_contacts`: Searches and lists saved contacts/recipients from your address book.
   - `whatsapp_check_number`: Verifies if a given phone number is registered on WhatsApp.
   - `whatsapp_list_groups`: Lists all joined WhatsApp groups with participant counts and JIDs.
   - `whatsapp_get_group_members`: Retrieves all participants of a group, resolving their real phone numbers, names, and admin roles.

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
