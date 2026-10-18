"""
WhatsApp MCP Server.
Provides WhatsApp messaging, media/file dispatch, contact verification,
and group inspection using neonize (whatsmeow multi-device protocol) via FastMCP.
"""

from __future__ import annotations

import asyncio
import logging
import mimetypes
import os
import re
import sys
import threading
from pathlib import Path
from typing import Any, Dict, List, Optional

from dotenv import load_dotenv
from mcp.server.mcpserver import MCPServer
from neonize.client import NewClient
from neonize.events import ConnectedEv, QREv
from neonize.utils.jid import JID, build_jid

# Load environment configuration
load_dotenv(Path(__file__).parent / ".env")
DB_PATH = os.getenv("WHATSAPP_DB_PATH", str(Path(__file__).parent / "whatsapp.sqlite3"))

# Setup logging to stderr ONLY (keep stdout clean for JSON-RPC transport)
logging.basicConfig(
    level=logging.INFO,
    format="[%(asctime)s] [%(levelname)s] %(name)s: %(message)s",
    stream=sys.stderr,
)
logger = logging.getLogger("whatsapp-mcp")

# Initialize WhatsApp client
client = NewClient(DB_PATH)
is_client_connected = False
pairing_needed = False

# Initialize FastMCP Server
mcp = MCPServer("whatsapp-mcp")


# ---------------------------------------------------------
# WhatsApp Gateway Event Handlers
# ---------------------------------------------------------

@client.event(ConnectedEv)
def on_connected(c: NewClient, _: ConnectedEv):
    global is_client_connected, pairing_needed
    is_client_connected = True
    pairing_needed = False
    try:
        me = c.get_me()
        user = getattr(me.JID, "User", "Unknown") if me and me.JID else "Unknown"
        logger.info("WhatsApp connected successfully! Linked phone: +%s", user)
    except Exception as e:
        logger.info("WhatsApp connected successfully! (Error fetching me: %s)", e)


@client.event(QREv)
def on_qr(_: NewClient, qr_ev: QREv):
    global pairing_needed
    pairing_needed = True
    logger.warning("WhatsApp client is NOT paired yet. Please run 'python pair.py' in a terminal to pair via QR code.")


def _start_whatsapp_thread():
    """Runs the blocking neonize connection loop in a background daemon thread."""
    logger.info("Starting WhatsApp client daemon (session: %s)...", DB_PATH)
    try:
        client.connect()
    except Exception as e:
        logger.error("WhatsApp connection thread encountered an error: %s", e)


# ---------------------------------------------------------
# Helper Functions
# ---------------------------------------------------------

def _resolve_jid(recipient: str) -> JID:
    """Parses a phone number or raw string into a WhatsApp JID."""
    recipient = recipient.strip()
    if "@" in recipient:
        user, server = recipient.split("@", 1)
        return JID(User=user, Server=server)

    # Strip non-digits (e.g. "+91 98765-43210" -> "919876543210")
    cleaned = re.sub(r"[^\d]", "", recipient)
    if not cleaned:
        raise ValueError(f"Invalid phone number or recipient format: {recipient}")
    return build_jid(cleaned)


def _check_connection() -> Optional[Dict[str, Any]]:
    """Returns an error dictionary if client is not ready."""
    if not client.is_logged_in() or pairing_needed:
        return {
            "error": "WhatsApp is not linked yet. Please run 'python pair.py' in a terminal to scan the QR code."
        }
    if not is_client_connected and not client.is_connected():
        return {
            "error": "WhatsApp client is currently connecting or offline. Please retry in a few seconds."
        }
    return None


# ---------------------------------------------------------
# MCP Tools: Identity & Status
# ---------------------------------------------------------

@mcp.tool()
async def whatsapp_status() -> Dict[str, Any]:
    """
    Returns the current WhatsApp connection state, linked phone number, and account details.
    """
    logged_in = client.is_logged_in()
    connected = client.is_connected() or is_client_connected

    if not logged_in:
        return {
            "status": "unpaired",
            "connected": False,
            "message": "Device not linked. Run 'python pair.py' in a terminal to scan the QR code.",
        }

    user_info = {}
    try:
        me = await asyncio.to_thread(client.get_me)
        if me and me.JID:
            user_info = {
                "phone_number": f"+{me.JID.User}",
                "push_name": getattr(me, "PushName", ""),
                "jid": f"{me.JID.User}@{me.JID.Server}",
            }
    except Exception as e:
        logger.warning("Could not fetch profile info: %s", e)

    return {
        "status": "connected" if connected else "connecting",
        "logged_in": logged_in,
        "connected": connected,
        **user_info,
    }


# ---------------------------------------------------------
# MCP Tools: Messaging & Media
# ---------------------------------------------------------

@mcp.tool()
async def whatsapp_send_message(recipient: str, message: str) -> Dict[str, Any]:
    """
    Sends a text message to a WhatsApp phone number or group JID.
    recipient: Phone number with country code (e.g. '+919876543210', '14155552671') or group JID ('123456@g.us').
    message: The text content to send.
    """
    err = _check_connection()
    if err:
        return err

    try:
        jid = _resolve_jid(recipient)
        resp = await asyncio.to_thread(client.send_message, to=jid, message=message)
        msg_id = getattr(resp, "ID", "") or "sent"
        return {
            "success": True,
            "recipient": str(jid.User),
            "server": str(jid.Server),
            "message_id": str(msg_id),
            "content": message,
        }
    except Exception as e:
        logger.error("Error sending WhatsApp message: %s", e, exc_info=True)
        return {"error": str(e)}


@mcp.tool()
async def whatsapp_send_file(
    recipient: str,
    file_path: str,
    caption: Optional[str] = None,
) -> Dict[str, Any]:
    """
    Sends a local file (image, PDF, document, audio, video) to a WhatsApp recipient.
    recipient: Phone number with country code (e.g. '+919876543210') or group JID.
    file_path: Absolute or relative local path to the file on disk.
    caption: Optional text caption accompanying the media/document.
    """
    err = _check_connection()
    if err:
        return err

    path_obj = Path(file_path).expanduser().resolve()
    if not path_obj.exists():
        return {"error": f"File not found: {file_path}"}

    try:
        jid = _resolve_jid(recipient)
        mime_type, _ = mimetypes.guess_type(str(path_obj))
        mime_type = mime_type or "application/octet-stream"

        if mime_type.startswith("image/"):
            resp = await asyncio.to_thread(
                client.send_image,
                to=jid,
                file=str(path_obj),
                caption=caption,
            )
            media_type = "image"
        elif mime_type.startswith("audio/"):
            resp = await asyncio.to_thread(
                client.send_audio,
                to=jid,
                file=str(path_obj),
            )
            media_type = "audio"
        elif mime_type.startswith("video/"):
            resp = await asyncio.to_thread(
                client.send_video,
                to=jid,
                file=str(path_obj),
                caption=caption,
            )
            media_type = "video"
        else:
            # Document (PDF, Word, Code, ZIP, etc.)
            resp = await asyncio.to_thread(
                client.send_document,
                to=jid,
                file=str(path_obj),
                caption=caption,
                filename=path_obj.name,
            )
            media_type = "document"

        msg_id = getattr(resp, "ID", "") or "sent"
        return {
            "success": True,
            "recipient": str(jid.User),
            "media_type": media_type,
            "file": path_obj.name,
            "message_id": str(msg_id),
        }
    except Exception as e:
        logger.error("Error sending WhatsApp file: %s", e, exc_info=True)
        return {"error": str(e)}


# ---------------------------------------------------------
# MCP Tools: Contacts & Groups
# ---------------------------------------------------------

@mcp.tool()
async def whatsapp_check_number(phone_number: str) -> Dict[str, Any]:
    """
    Verifies if a phone number is registered on WhatsApp and retrieves its canonical JID.
    phone_number: Number with country code (e.g. '+919876543210').
    """
    err = _check_connection()
    if err:
        return err

    try:
        cleaned = re.sub(r"[^\d]", "", phone_number)
        results = await asyncio.to_thread(client.is_on_whatsapp, cleaned)
        if not results:
            return {"on_whatsapp": False, "phone_number": phone_number}

        r = results[0]
        return {
            "on_whatsapp": bool(r.IsIn),
            "query": r.Query,
            "jid": f"{r.JID.User}@{r.JID.Server}" if r.JID else None,
            "verified_name": getattr(r, "VerifiedName", None),
        }
    except Exception as e:
        logger.error("Error checking WhatsApp number: %s", e)
        return {"error": str(e)}


@mcp.tool()
async def whatsapp_list_groups() -> List[Dict[str, Any]]:
    """
    Lists all joined WhatsApp groups, their names, group JIDs, and participant counts.
    """
    err = _check_connection()
    if err:
        return [err]

    try:
        groups = await asyncio.to_thread(client.get_joined_groups)
        out = []
        for g in groups:
            name = getattr(g.GroupName, "Name", "Unnamed Group") if g.GroupName else "Unnamed Group"
            out.append({
                "group_name": name,
                "jid": f"{g.JID.User}@{g.JID.Server}" if g.JID else None,
                "owner": f"{g.OwnerJID.User}@{g.OwnerJID.Server}" if g.OwnerJID else None,
                "participants_count": len(g.Participants) if g.Participants else 0,
            })
        return out
    except Exception as e:
        logger.error("Error listing WhatsApp groups: %s", e)
        return [{"error": str(e)}]


# ---------------------------------------------------------
# Main Server Runner
# ---------------------------------------------------------

async def main():
    # Start WhatsApp client in background thread
    t = threading.Thread(target=_start_whatsapp_thread, daemon=True)
    t.start()

    logger.info("Starting WhatsApp MCP stdio transport...")
    await mcp.run_stdio_async()


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except (KeyboardInterrupt, SystemExit):
        logger.info("WhatsApp MCP Server shutting down.")
