"""
WhatsApp MCP Server.
Provides WhatsApp messaging, media/file dispatch, contact verification,
and group inspection using neonize (whatsmeow multi-device protocol) via FastMCP.
"""

from __future__ import annotations

import asyncio
import io
import json
import logging
import mimetypes
import os
import re
import sqlite3
import sys
import threading
import time
import base64
import subprocess
from pathlib import Path
from typing import Any, Dict, List, Optional

import segno
from dotenv import load_dotenv
from mcp.server.mcpserver import MCPServer
from neonize.client import NewClient
from neonize.events import ConnectedEv, DisconnectedEv, QREv
from neonize.proto.waCompanionReg.WAWebProtobufsCompanionReg_pb2 import DeviceProps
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
device_props = DeviceProps(os="macOS", platformType=DeviceProps.SAFARI)
client = NewClient(DB_PATH, props=device_props)
is_client_connected = False
pairing_needed = False
pairing_in_progress = False
latest_qr_bytes: Optional[bytes] = None
latest_qr_time: float = 0.0
qr_ready_event = threading.Event()
connected_event = threading.Event()
whatsapp_thread_running = False
whatsapp_thread: Optional[threading.Thread] = None

# Initialize FastMCP Server
mcp = MCPServer("whatsapp-mcp")


# ---------------------------------------------------------
# WhatsApp Gateway Event Handlers
# ---------------------------------------------------------

@client.event(ConnectedEv)
def on_connected(c: NewClient, _: ConnectedEv):
    global is_client_connected, pairing_needed, pairing_in_progress
    is_client_connected = True
    pairing_needed = False
    pairing_in_progress = False
    qr_ready_event.set()
    connected_event.set()
    try:
        (Path(__file__).parent / "qr.png").unlink(missing_ok=True)
    except Exception:
        pass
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
    connected_event.clear()
    logger.warning("WhatsApp client disconnected. Auto-reconnecting in background...")


@client.event.qr
def on_qr_bytes(_: NewClient, data: bytes):
    global latest_qr_bytes, latest_qr_time, pairing_needed
    latest_qr_bytes = data
    latest_qr_time = time.time()
    pairing_needed = True
    qr_ready_event.set()
    try:
        qr = segno.make_qr(data)
        qr_file = Path(__file__).parent / "qr.png"
        qr.save(qr_file, scale=5)
        for extra_target in [
            "/tmp/whatsapp_qr.png",
        ]:
            try:
                qr.save(extra_target, scale=5)
            except Exception:
                pass
    except Exception as e:
        logger.debug("Error saving qr.png: %s", e)


@client.event(QREv)
def on_qr(_: NewClient, qr_ev: QREv):
    global pairing_needed
    pairing_needed = True
    logger.warning("WhatsApp client requires pairing. Use 'whatsapp_login' tool or 'python pair.py'.")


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


def _ensure_whatsapp_running():
    """Starts the WhatsApp background connection thread if not already running."""
    global whatsapp_thread, whatsapp_thread_running
    if whatsapp_thread_running and whatsapp_thread and whatsapp_thread.is_alive():
        return
    whatsapp_thread_running = True
    whatsapp_thread = threading.Thread(target=_start_whatsapp_thread, daemon=True)
    whatsapp_thread.start()


def _start_whatsapp_thread():
    """Runs the blocking neonize connection loop in a background daemon thread with auto-reconnect."""
    global is_client_connected, whatsapp_thread_running
    whatsapp_thread_running = True
    logger.info("Starting WhatsApp client daemon (session: %s)...", DB_PATH)
    while whatsapp_thread_running:
        if not is_device_paired() and not pairing_in_progress:
            logger.info("WhatsApp client is not paired or has logged out. Terminating connection loop.")
            break
        try:
            client.connect()
        except Exception as e:
            logger.error("WhatsApp connection thread encountered an error: %s", e)
        is_client_connected = False
        connected_event.clear()
        if not is_device_paired() and not pairing_in_progress:
            logger.info("WhatsApp client logged out. Terminating connection loop.")
            break
        logger.info("WhatsApp connection terminated. Reconnecting in 3 seconds...")
        time.sleep(3)
    whatsapp_thread_running = False


# ---------------------------------------------------------
# Helper Functions
# ---------------------------------------------------------

ALIASES_FILE = Path(__file__).parent / "aliases.json"


def _read_aliases() -> Dict[str, str]:
    """Reads all aliases from aliases.json safely."""
    if not ALIASES_FILE.exists():
        return {}
    try:
        with open(ALIASES_FILE, "r", encoding="utf-8") as f:
            data = json.load(f)
            if isinstance(data, dict):
                return data
    except Exception as e:
        logger.debug("Could not read aliases.json: %s", e)
    return {}


def _write_aliases(aliases: Dict[str, str]) -> None:
    """Writes all aliases to aliases.json formatted with indent."""
    with open(ALIASES_FILE, "w", encoding="utf-8") as f:
        json.dump(aliases, f, indent=2, ensure_ascii=False)


def _lookup_alias(recipient: str) -> Optional[str]:
    """Looks up an alias in aliases.json (case-insensitive)."""
    aliases = _read_aliases()
    return aliases.get(recipient.strip().lower())


def _resolve_jid(recipient: str) -> JID:
    """
    Parses a phone number, raw JID, or configured alias into a WhatsApp JID.
    Explicit phone numbers (e.g. '+919876543210'), JIDs ('...@s.whatsapp.net'),
    or explicit aliases from aliases.json are supported.
    """
    recipient = recipient.strip()
    if "@" in recipient:
        user, server = recipient.split("@", 1)
        return build_jid(user, server=server)

    # Check explicit alias mapping first
    alias_target = _lookup_alias(recipient)
    if alias_target:
        return _resolve_jid(alias_target)

    # Reject unmapped contact names containing alphabetic characters
    if any(c.isalpha() for c in recipient):
        raise ValueError(
            f"Contact alias '{recipient}' not found in aliases.json. "
            "Please explicitly ask the user for the recipient's phone number with country code "
            "(e.g. '+919876543210') or add this alias to aliases.json."
        )

    # Pure phone number
    cleaned = re.sub(r"[^\d]", "", recipient)
    if not cleaned or len(cleaned) < 5:
        raise ValueError(
            f"Invalid phone number format: '{recipient}'. "
            "Please explicitly provide a valid phone number with country code (e.g. '+919876543210')."
        )

    if len(cleaned) == 10 and cleaned[0] in "6789":
        cleaned = f"91{cleaned}"
    return build_jid(cleaned)


async def _wait_for_connection(timeout: float = 4.0) -> bool:
    """Ensures WhatsApp background thread is running and waits for the connection to establish."""
    if not is_device_paired() or pairing_needed:
        return False
    _ensure_whatsapp_running()
    if is_client_connected and getattr(client, "is_connected", False):
        return True

    if not is_client_connected:
        connected_event.clear()

    loop = asyncio.get_running_loop()
    try:
        await asyncio.wait_for(
            loop.run_in_executor(None, connected_event.wait, timeout),
            timeout=timeout,
        )
    except (asyncio.TimeoutError, TimeoutError):
        pass

    return bool(is_client_connected and getattr(client, "is_connected", False))


async def _check_connection(timeout: float = 4.0) -> Optional[Dict[str, Any]]:
    """Returns an error dictionary if client is not ready after waiting for connection."""
    if not is_device_paired() or pairing_needed:
        return {
            "error": "WhatsApp is not linked yet. Please use 'whatsapp_login' tool or run 'python pair.py' in a terminal."
        }
    connected = await _wait_for_connection(timeout=timeout)
    if not connected:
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
    if not paired:
        return {
            "status": "unpaired",
            "paired": False,
            "connected": False,
            "message": "Device not linked. Call 'whatsapp_login' tool to pair via QR code.",
        }

    # Device is paired in SQLite database. Start connection if needed.
    _ensure_whatsapp_running()

    # Wait up to 2.5s for live connection if not already connected
    connected = False
    if is_client_connected and getattr(client, "is_connected", False):
        connected = True
    else:
        connected = await _wait_for_connection(timeout=2.5)

    user_info = {}
    if connected:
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

    if not user_info:
        try:
            with sqlite3.connect(DB_PATH) as con:
                row = con.execute("SELECT jid, platform, push_name, business_name FROM whatsmeow_device LIMIT 1;").fetchone()
                if row and row[0]:
                    raw_jid = row[0]
                    user = raw_jid.split("@")[0].split(":")[0]
                    server = raw_jid.split("@")[1] if "@" in raw_jid else "s.whatsapp.net"
                    user_info = {
                        "phone_number": f"+{user}",
                        "push_name": row[2] or row[3] or "",
                        "jid": f"{user}@{server}",
                        "platform": row[1] or "android",
                    }
        except Exception as e:
            logger.debug("Could not read device info from sqlite: %s", e)

    return {
        "status": "connected",
        "paired": True,
        "connected": True,
        **user_info,
        "message": "WhatsApp is paired and active.",
    }


@mcp.tool()
async def whatsapp_login(phone_number: Optional[str] = None) -> Dict[str, Any]:
    """
    Pairs and logs in to WhatsApp using either an 8-digit pairing code (if phone_number is provided)
    or a self-refreshing dynamic QR code (if phone_number is omitted).

    phone_number: Phone number with country code (e.g. '+919876543210', '14155552671').
                  If provided, returns an 8-character code to enter on your phone.
                  If omitted, generates a continuous live QR code image ('qr.png') to scan.
    """
    global pairing_in_progress

    # Check if already paired and connected
    if is_device_paired() and is_client_connected and client.is_connected:
        user_info = {}
        try:
            me = await asyncio.to_thread(client.get_me)
            if me and me.JID:
                user_info = {
                    "phone_number": f"+{me.JID.User}",
                    "push_name": getattr(me, "PushName", ""),
                }
        except Exception:
            pass
        return {
            "status": "already_logged_in",
            "message": "WhatsApp client is already linked and connected.",
            **user_info,
        }

    pairing_in_progress = True

    # Kill any stale pairing workers first
    subprocess.run(["pkill", "-f", "pair.py"], check=False)
    await asyncio.sleep(0.3)

    base_qr_file = Path(__file__).parent / "qr.png"
    base_qr_file.unlink(missing_ok=True)

    pair_script = Path(__file__).parent / "pair.py"
    pair_cmd = [sys.executable, str(pair_script)]
    if phone_number and phone_number.strip():
        pair_cmd.extend(["--phone", phone_number.strip()])

    # Launch pair.py as continuous detached background worker with auto-restart watchdog
    subprocess.Popen(
        pair_cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )

    # Wait up to 10s for the fresh QR code to be written
    for _ in range(20):
        if base_qr_file.exists() and base_qr_file.stat().st_size > 500:
            break
        await asyncio.sleep(0.5)

    qr_data_uri = None
    if base_qr_file.exists():
        try:
            with open(base_qr_file, "rb") as f:
                b64 = base64.b64encode(f.read()).decode("utf-8")
                qr_data_uri = f"data:image/png;base64,{b64}"
        except Exception:
            pass

    return {
        "status": "awaiting_user_scan",
        "action_required": "Device is NOT linked yet. Display the live QR code image to the user immediately so they can scan it with their phone camera.",
        "qr_file": str(base_qr_file.resolve()),
        "validity_seconds": 20,
        "warning": "⚠️ Fresh live QR code generated! Auto-rotates every 20 seconds. Scan immediately in WhatsApp > Linked Devices.",
        "instructions": (
            "1. Open WhatsApp on your phone.\n"
            "2. Navigate to Settings > Linked Devices > Link a Device.\n"
            "3. Point your camera at the QR code on screen.\n"
            "⚠️ NOTE: WhatsApp QR codes auto-rotate every 20 seconds. Scan immediately."
        ),
        "qr_data_uri": qr_data_uri,
    }


@mcp.tool()
async def whatsapp_logout() -> Dict[str, Any]:
    """
    Logs out the current WhatsApp session, invalidates credentials on WhatsApp servers,
    and clears the local session database.
    """
    global is_client_connected, pairing_needed, pairing_in_progress, whatsapp_thread_running

    if not is_device_paired():
        return {
            "status": "unpaired",
            "message": "No active WhatsApp session found to log out.",
        }

    try:
        if is_client_connected and client.is_connected:
            await asyncio.to_thread(client.logout)
        else:
            try:
                client.stop()
            except Exception:
                pass
    except Exception as e:
        logger.warning("Remote logout error: %s", e)

    pairing_in_progress = False
    whatsapp_thread_running = False

    # Clean up local session database files
    db_file = Path(DB_PATH)
    for p in db_file.parent.glob(f"{db_file.name}*"):
        try:
            p.unlink(missing_ok=True)
        except Exception as e:
            logger.warning("Could not delete session file %s: %s", p, e)

    try:
        (Path(__file__).parent / "qr.png").unlink(missing_ok=True)
    except Exception:
        pass

    is_client_connected = False
    pairing_needed = True

    return {
        "status": "logged_out",
        "message": "Successfully logged out of WhatsApp and cleared local session. Call 'whatsapp_login' to pair again.",
    }


# ---------------------------------------------------------
# MCP Tools: Messaging & Media
# ---------------------------------------------------------

@mcp.tool()
async def whatsapp_send_message(recipient: str, message: str) -> Dict[str, Any]:
    """
    Sends a text message to an explicit WhatsApp phone number or group JID.
    recipient: Phone number with country code (e.g. '+919876543210') or group JID ('120363...@g.us').
               Contact names are NOT accepted; explicitly provide the recipient's phone number.
    message: The text content to send.
    """
    try:
        jid = _resolve_jid(recipient)
    except Exception as e:
        return {"error": str(e)}

    err = await _check_connection()
    if err:
        return err

    try:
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
    Sends a local file (image, PDF, document, audio, video) to an explicit WhatsApp recipient.
    recipient: Phone number with country code (e.g. '+919876543210') or group JID ('120363...@g.us').
               Contact names are NOT accepted; explicitly provide the recipient's phone number.
    file_path: Absolute or relative local path to the file on disk.
    caption: Optional text caption accompanying the media/document.
    """
    try:
        jid = _resolve_jid(recipient)
    except Exception as e:
        return {"error": str(e)}

    err = await _check_connection()
    if err:
        return err

    path_obj = Path(file_path).expanduser().resolve()
    if not path_obj.exists():
        return {"error": f"File not found: {file_path}"}

    try:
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
# MCP Tools: Number Verification
# ---------------------------------------------------------

@mcp.tool()
async def whatsapp_check_number(phone_number: str) -> Dict[str, Any]:
    """
    Verifies if a phone number is registered on WhatsApp, retrieves its canonical JID,
    and returns its saved contact name and push name if known.
    phone_number: Number with country code (e.g. '+919876543210', '9492667840').
    """
    err = await _check_connection()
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
async def whatsapp_set_alias(name: str, phone_number: str) -> Dict[str, Any]:
    """
    Saves or updates a contact alias mapping a friendly name to a phone number or WhatsApp JID.
    name: The friendly contact name (e.g. 'dad', 'Rahul', 'Alice').
    phone_number: The recipient phone number with country code (e.g. '+919876543210') or group JID (e.g. '12345@g.us').
    """
    cleaned_name = name.strip()
    if not cleaned_name:
        return {"error": "Contact name cannot be empty."}

    # Validate phone number / JID format
    try:
        resolved = _resolve_jid(phone_number)
        canonical = f"+{resolved.User}" if resolved.Server == "s.whatsapp.net" else f"{resolved.User}@{resolved.Server}"
    except Exception as e:
        return {"error": f"Invalid phone number or JID: {e}"}

    aliases = _read_aliases()
    key = cleaned_name.lower()
    previous = aliases.get(key)
    aliases[key] = canonical
    _write_aliases(aliases)

    return {
        "status": "success",
        "name": cleaned_name,
        "phone_number": canonical,
        "message": f"Saved alias '{cleaned_name}' -> '{canonical}'." + (f" (Updated from '{previous}')" if previous else ""),
    }


@mcp.tool()
async def whatsapp_list_aliases() -> Dict[str, Any]:
    """
    Lists all saved contact aliases and their mapped phone numbers/JIDs.
    """
    aliases = _read_aliases()
    return {
        "count": len(aliases),
        "aliases": aliases,
    }


@mcp.tool()
async def whatsapp_delete_alias(name: str) -> Dict[str, Any]:
    """
    Deletes a saved contact alias.
    name: The contact name or alias to remove (case-insensitive).
    """
    cleaned_name = name.strip()
    key = cleaned_name.lower()
    aliases = _read_aliases()
    if key not in aliases:
        return {
            "status": "not_found",
            "message": f"Alias '{cleaned_name}' was not found in aliases.json.",
        }

    removed_val = aliases.pop(key)
    _write_aliases(aliases)
    return {
        "status": "success",
        "name": cleaned_name,
        "removed_phone_number": removed_val,
        "message": f"Deleted alias '{cleaned_name}' (was '{removed_val}').",
    }


# ---------------------------------------------------------
# Main Server Runner
# ---------------------------------------------------------

async def main():
    async def _launch_whatsapp():
        # Allow FastMCP's stdio_server to claim and divert fd 1 (stdout) to fd 2 (stderr)
        # before neonize's Go runtime prints anything to stdout
        await asyncio.sleep(0.5)
        if is_device_paired():
            _ensure_whatsapp_running()

    asyncio.create_task(_launch_whatsapp())

    logger.info("Starting WhatsApp MCP stdio transport...")
    await mcp.run_stdio_async()


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except (KeyboardInterrupt, SystemExit):
        logger.info("WhatsApp MCP Server shutting down.")
