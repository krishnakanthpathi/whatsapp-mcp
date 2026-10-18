"""
Interactive WhatsApp terminal pairing tool.
Renders a QR code in your terminal to pair your phone once.
Session is stored in whatsapp.sqlite3.
"""

import sys
import time
from pathlib import Path

import segno
from neonize.client import NewClient
from neonize.events import ConnectedEv, QREv, PairStatusEv

DB_PATH = str(Path(__file__).parent / "whatsapp.sqlite3")
client = NewClient(DB_PATH)


@client.event.qr
def on_qr(_: NewClient, data_qr: bytes):
    qr = segno.make_qr(data_qr)
    print("\n" + "=" * 50)
    print("  SCAN THIS QR CODE IN WHATSAPP")
    print("  WhatsApp > Settings > Linked Devices > Link a Device")
    print("=" * 50 + "\n")
    qr.terminal(compact=True)
    qr.save("qr.png", scale=5)
    print("\n[Optional] Saved QR image to qr.png if terminal scan has contrast/line-height issues.")
    print("Waiting for you to scan...")


@client.event(PairStatusEv)
def on_pair_status(_: NewClient, status: PairStatusEv):
    print(f"\n[Pairing Status] ID: {status.ID}, Business: {getattr(status, 'BusinessName', '')}")


@client.event(ConnectedEv)
def on_connected(c: NewClient, _: ConnectedEv):
    print("\n" + "=" * 50)
    print("  WHATSAPP SUCCESSFULLY LINKED!")
    try:
        me = c.get_me()
        user = getattr(me.JID, "User", "Unknown") if me and me.JID else "Unknown"
        name = getattr(me, "PushName", "")
        print(f"  Connected Phone: +{user} ({name})")
    except Exception:
        pass
    print("  Session saved to whatsapp.sqlite3")
    print("  You can now start the MCP server!")
    print("=" * 50 + "\n")
    # Gracefully exit after 3 seconds
    time.sleep(3)
    sys.exit(0)


def main():
    print("Starting WhatsApp companion client...")
    print(f"Using session storage: {DB_PATH}")
    try:
        client.connect()
    except KeyboardInterrupt:
        print("\nPairing aborted by user.")


if __name__ == "__main__":
    main()
