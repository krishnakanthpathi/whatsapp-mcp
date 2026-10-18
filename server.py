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
import sqlite3
import sys
import threading
import time
from pathlib import Path
from typing import Any, Dict, List, Optional

from dotenv import load_dotenv
from mcp.server.mcpserver import MCPServer
from neonize.client import NewClient
from neonize.events import ConnectedEv, DisconnectedEv, QREv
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


@client.event(DisconnectedEv)
def on_disconnected(_client: NewClient, _ev: DisconnectedEv):
    global is_client_connected
    is_client_connected = False
    logger.warning("WhatsApp client disconnected.")
    try:
        _client.stop()
    except Exception as e:
        logger.debug("Error stopping client on disconnect: %s", e)


@client.event.qr
def on_qr_bytes(_: NewClient, _data: bytes):
    # Suppress default terminal QR print to avoid polluting stdout
    pass


@client.event(QREv)
def on_qr(_: NewClient, qr_ev: QREv):
    global pairing_needed
    pairing_needed = True
    logger.warning("WhatsApp client is NOT paired yet. Please run 'python pair.py' in a terminal to pair via QR code.")


def is_device_paired() -> bool:
    """Checks whether a paired companion device exists in the local database."""
    try:
        if not Path(DB_PATH).exists():
            return False
        with sqlite3.connect(DB_PATH) as con:
            cur = con.cursor()
            cur.execute("SELECT name FROM sqlite_master WHERE type='table' AND name='whatsmeow_device';")
            if not cur.fetchone():
                return False
            cur.execute("SELECT count(*) FROM whatsmeow_device;")
            row = cur.fetchone()
            return bool(row and row[0] > 0)
    except Exception as e:
        logger.warning("Error checking device pairing in DB: %s", e)
        return False


def _start_whatsapp_thread():
    """Runs the blocking neonize connection loop in a background daemon thread with auto-reconnect."""
    if not is_device_paired():
        logger.warning("WhatsApp client is not paired yet. Skipping auto-connect until paired via 'python pair.py'.")
        return

    logger.info("Starting WhatsApp client daemon (session: %s)...", DB_PATH)
    while True:
        try:
            client.connect()
        except Exception as e:
            logger.error("WhatsApp connection thread encountered an error: %s", e)
        global is_client_connected
        is_client_connected = False
        logger.info("WhatsApp connection terminated. Reconnecting in 3 seconds...")
        time.sleep(3)


# ---------------------------------------------------------
# Helper Functions
# ---------------------------------------------------------

def _resolve_jid(recipient: str) -> JID:
    """Parses a phone number or raw string into a WhatsApp JID."""
    recipient = recipient.strip()
    if "@" in recipient:
        user, server = recipient.split("@", 1)
        return build_jid(user, server=server)

    # Strip non-digits (e.g. "+91 98765-43210" -> "919876543210")
    cleaned = re.sub(r"[^\d]", "", recipient)
    if not cleaned:
        raise ValueError(f"Invalid phone number or recipient format: {recipient}")
    if len(cleaned) == 10 and cleaned[0] in "6789":
        cleaned = f"91{cleaned}"
    return build_jid(cleaned)


def _check_connection() -> Optional[Dict[str, Any]]:
    """Returns an error dictionary if client is not ready."""
    if not is_device_paired() or pairing_needed:
        return {
            "error": "WhatsApp is not linked yet. Please run 'python pair.py' in a terminal to scan the QR code."
        }
    if not is_client_connected or not client.is_connected:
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
    paired = is_device_paired()
    connected = bool(is_client_connected and client.is_connected)

    if not paired:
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
                "platform": getattr(me, "Platform", ""),
            }
    except Exception as e:
        logger.warning("Could not fetch profile info: %s", e)

    return {
        "status": "connected" if connected else "connecting",
        "paired": paired,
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
    Verifies if a phone number is registered on WhatsApp, retrieves its canonical JID,
    and returns its saved contact name and push name if known.
    phone_number: Number with country code (e.g. '+919876543210', '9492667840').
    """
    err = _check_connection()
    if err:
        return err

    try:
        cleaned = re.sub(r"[^\d]", "", phone_number)
        if len(cleaned) == 10 and cleaned[0] in "6789":
            cleaned = f"91{cleaned}"

        results = await asyncio.to_thread(client.is_on_whatsapp, cleaned)
        if not results:
            return {"on_whatsapp": False, "phone_number": f"+{cleaned}"}

        r = results[0]
        verified_name = None
        if hasattr(r, "VerifiedName") and hasattr(r.VerifiedName, "Details"):
            verified_name = getattr(r.VerifiedName.Details, "verifiedName", "") or None

        # Resolve contact name from local database
        name = ""
        push_name = ""
        business_name = ""
        try:
            with sqlite3.connect(DB_PATH) as con:
                cur = con.cursor()
                row = cur.execute(
                    """SELECT first_name, full_name, push_name, business_name 
                       FROM whatsmeow_contacts 
                       WHERE their_jid = ? OR their_jid LIKE ?;""",
                    (f"{cleaned}@s.whatsapp.net", f"%{cleaned}%")
                ).fetchone()
                if row:
                    name = row[1] or row[0] or row[2] or row[3] or ""
                    push_name = row[2] or ""
                    business_name = row[3] or ""
        except Exception as e:
            logger.debug("Could not lookup contact name in DB: %s", e)

        return {
            "on_whatsapp": bool(r.IsIn),
            "phone_number": f"+{cleaned}",
            "name": name or verified_name or push_name or None,
            "saved_name": name or None,
            "push_name": push_name or None,
            "business_name": business_name or None,
            "verified_name": verified_name,
            "jid": f"{r.JID.User}@{r.JID.Server}" if r.JID else f"{cleaned}@s.whatsapp.net",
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


@mcp.tool()
async def whatsapp_list_contacts(
    query: Optional[str] = None,
    limit: int = 50,
) -> List[Dict[str, Any]]:
    """
    Lists contacts and saved recipients from the WhatsApp address book with optional search.
    query: Optional search keyword to filter contacts by name or phone number.
    limit: Maximum number of contacts to return (default: 50).
    """
    if not is_device_paired():
        return [{"error": "WhatsApp is not linked yet. Please run 'python pair.py' in a terminal to scan the QR code."}]

    try:
        def _fetch():
            with sqlite3.connect(DB_PATH) as con:
                cur = con.cursor()
                if query:
                    like_q = f"%{query}%"
                    cur.execute("""
                        SELECT their_jid, first_name, full_name, push_name, business_name
                        FROM whatsmeow_contacts
                        WHERE full_name LIKE ? OR push_name LIKE ? OR business_name LIKE ? OR their_jid LIKE ?
                        ORDER BY COALESCE(NULLIF(full_name, ''), NULLIF(push_name, ''), business_name) COLLATE NOCASE ASC
                        LIMIT ?;
                    """, (like_q, like_q, like_q, like_q, limit))
                else:
                    cur.execute("""
                        SELECT their_jid, first_name, full_name, push_name, business_name
                        FROM whatsmeow_contacts
                        WHERE (full_name != '' OR push_name IS NOT NULL OR business_name IS NOT NULL)
                        ORDER BY COALESCE(NULLIF(full_name, ''), NULLIF(push_name, ''), business_name) COLLATE NOCASE ASC
                        LIMIT ?;
                    """, (limit,))
                rows = cur.fetchall()
                results = []
                for their_jid, first_name, full_name, push_name, business_name in rows:
                    phone = their_jid.split("@")[0] if their_jid else ""
                    name = full_name or push_name or business_name or first_name or phone
                    results.append({
                        "name": name,
                        "phone_number": f"+{phone}" if phone else "",
                        "jid": their_jid,
                        "push_name": push_name,
                        "business_name": business_name,
                    })
                return results

        return await asyncio.to_thread(_fetch)
    except Exception as e:
        logger.error("Error listing WhatsApp contacts: %s", e)
        return [{"error": str(e)}]


@mcp.tool()
async def whatsapp_get_group_members(group_jid: str) -> Dict[str, Any]:
    """
    Retrieves all participants of a WhatsApp group, resolving their real phone numbers, names, and admin roles.
    group_jid: The group JID (e.g. '120363424593372951@g.us').
    """
    err = _check_connection()
    if err:
        return err

    try:
        jid = _resolve_jid(group_jid)
        info = await asyncio.to_thread(client.get_group_info, jid)

        def _resolve_members():
            with sqlite3.connect(DB_PATH) as con:
                cur = con.cursor()
                members = []
                for p in info.Participants:
                    jid_user = getattr(p.JID, "User", "")
                    lid_user = getattr(p.LID, "User", "")

                    phone = ""
                    # Check LID mapping in local database
                    if lid_user:
                        row = cur.execute("SELECT pn FROM whatsmeow_lid_map WHERE lid = ?;", (lid_user,)).fetchone()
                        if row:
                            phone = row[0]

                    # Fallback to JID user if it's already a standard phone number
                    if not phone and jid_user and len(jid_user) <= 15:
                        phone = jid_user

                    # Lookup saved contact name if available
                    name = ""
                    if phone:
                        row_c = cur.execute(
                            "SELECT full_name, push_name, business_name FROM whatsmeow_contacts WHERE their_jid = ?;",
                            (f"{phone}@s.whatsapp.net",)
                        ).fetchone()
                        if row_c:
                            name = row_c[0] or row_c[1] or row_c[2] or ""

                    members.append({
                        "phone_number": f"+{phone}" if phone else None,
                        "name": name or "Unknown",
                        "is_admin": bool(p.IsAdmin),
                        "is_super_admin": bool(p.IsSuperAdmin),
                        "jid": f"{jid_user}@s.whatsapp.net" if jid_user else None,
                        "lid": f"{lid_user}@lid" if lid_user else None,
                    })
                return members

        resolved_members = await asyncio.to_thread(_resolve_members)
        group_name = getattr(info.GroupName, "Name", "Unnamed Group") if info.GroupName else "Unnamed Group"
        return {
            "group_name": group_name,
            "group_jid": f"{jid.User}@{jid.Server}",
            "member_count": len(resolved_members),
            "members": resolved_members,
        }
    except Exception as e:
        logger.error("Error retrieving group members: %s", e)
        return {"error": str(e)}


# ---------------------------------------------------------
# Main Server Runner
# ---------------------------------------------------------

async def main():
    async def _launch_whatsapp():
        # Allow FastMCP's stdio_server to claim and divert fd 1 (stdout) to fd 2 (stderr)
        # before neonize's Go runtime prints anything to stdout
        await asyncio.sleep(0.5)
        t = threading.Thread(target=_start_whatsapp_thread, daemon=True)
        t.start()

    asyncio.create_task(_launch_whatsapp())

    logger.info("Starting WhatsApp MCP stdio transport...")
    await mcp.run_stdio_async()


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except (KeyboardInterrupt, SystemExit):
        logger.info("WhatsApp MCP Server shutting down.")
