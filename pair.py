"""
Interactive WhatsApp terminal pairing tool.
Supports both 8-digit phone pairing codes and dynamic, self-refreshing QR codes.
Session is stored in whatsapp.sqlite3.
"""

import argparse
import io
import json
import os
from pathlib import Path
import re
import sys
import threading
import time

import segno
from neonize.client import NewClient
from neonize.events import ConnectedEv, PairStatusEv
from neonize.proto.waCompanionReg.WAWebProtobufsCompanionReg_pb2 import DeviceProps

DB_PATH = str(Path(__file__).parent / "whatsapp.sqlite3")


def clean_db():
    for f in Path(__file__).parent.glob("whatsapp.sqlite3*"):
        try:
            f.unlink()
        except Exception:
            pass


def pair_with_phone(phone_number: str):
    """Pairs using an 8-character code sent to your phone."""
    clean_db()
    device_props = DeviceProps(os="macOS", platformType=DeviceProps.SAFARI)
    client = NewClient(DB_PATH, props=device_props)
    cleaned = re.sub(r"[^\d]", "", phone_number)
    if len(cleaned) == 10 and cleaned[0] in "6789":
        cleaned = f"91{cleaned}"

    is_connected = threading.Event()

    @client.event(ConnectedEv)
    def on_connected(c: NewClient, _: ConnectedEv):
        print("\n" + "=" * 50)
        print("  WHATSAPP SUCCESSFULLY LINKED!")
        print("=" * 50 + "\n")
        is_connected.set()
        time.sleep(2)
        sys.exit(0)

    print(f"\nConnecting to WhatsApp gateway for +{cleaned}...")
    t = threading.Thread(target=client.connect, daemon=True)
    t.start()

    time.sleep(3)

    try:
        raw_code = client.PairPhone(cleaned, show_push_notification=True)
        code = f"{raw_code[:4]}-{raw_code[4:]}" if len(raw_code) == 8 else raw_code
        print("\n" + "=" * 56)
        print("  WHATSAPP PAIRING CODE")
        print("=" * 56)
        print(f"  Code:  {code}")
        print("=" * 56)
        print(f"1. Open WhatsApp on phone (+{cleaned}).")
        print("2. Navigate to Settings > Linked Devices > Link a Device.")
        print("3. Tap 'Link with phone number instead'.")
        print(f"4. Enter the pairing code: {code}\n")
        print("Waiting for phone confirmation...")
        while not is_connected.is_set():
            time.sleep(1)
    except Exception as e:
        print(f"\nError requesting pairing code: {e}")
        sys.exit(1)


def run_qr_loop():
    print("Starting WhatsApp self-refreshing QR engine...")
    clean_db()

    device_props = DeviceProps(os="macOS", platformType=DeviceProps.SAFARI)
    client = NewClient(DB_PATH, props=device_props)
    is_linked = threading.Event()
    last_qr_time = [time.time()]

    @client.event.qr
    def on_qr(_: NewClient, data_qr: bytes):
        last_qr_time[0] = time.time()
        qr = segno.make_qr(data_qr)
        print("\n" + "=" * 56)
        print("  SCAN THIS QR CODE IN WHATSAPP")
        print("  WhatsApp > Settings > Linked Devices > Link a Device")
        print("=" * 56 + "\n")
        buf = io.StringIO()
        qr.terminal(out=buf, compact=True)
        ascii_qr = buf.getvalue()
        sys.stdout.write(ascii_qr)
        sys.stdout.flush()

        base_qr_file = Path(__file__).parent / "qr.png"
        qr.save(base_qr_file, scale=5)
        for extra_target in ["/tmp/whatsapp_qr.png"]:
            try:
                qr.save(extra_target, scale=5)
            except Exception:
                pass

        print("\n[Saved] Fresh QR image updated.")
        print("Waiting for scan (auto-rotates every 20s)...")

    @client.event(PairStatusEv)
    def on_pair_status(_: NewClient, status: PairStatusEv):
        print(
            f"\n[Pairing Status] ID: {status.ID}, Business: {getattr(status, 'BusinessName', '')}"
        )

    @client.event(ConnectedEv)
    def on_connected(c: NewClient, _: ConnectedEv):
        print("\n" + "=" * 50)
        print("  WHATSAPP SUCCESSFULLY LINKED!")
        user = "Unknown"
        name = ""
        try:
            me = c.get_me()
            user = getattr(me.JID, "User", "Unknown") if me and me.JID else "Unknown"
            name = getattr(me, "PushName", "")
            print(f"  Connected Phone: +{user} ({name})")
        except Exception:
            pass
        print("  Session saved to whatsapp.sqlite3")
        print("=" * 50 + "\n")
        is_linked.set()
        time.sleep(2)
        os._exit(0)

    def watchdog():
        # Wait up to 35 seconds of inactivity before recycling process
        while not is_linked.is_set():
            time.sleep(2)
            if time.time() - last_qr_time[0] > 35:
                print(
                    "\n[Watchdog] Handshake expired. Refreshing QR session via execv..."
                )
                clean_db()
                os.execv(sys.executable, [sys.executable] + sys.argv)

    w_thread = threading.Thread(target=watchdog, daemon=True)
    w_thread.start()

    try:
        client.connect()
    except KeyboardInterrupt:
        print("\nPairing aborted by user.")
        sys.exit(0)
    except Exception as e:
        print(f"[Info] Session terminated ({e}). Re-executing...")
        if not is_linked.is_set():
            clean_db()
            os.execv(sys.executable, [sys.executable] + sys.argv)


def main():
    parser = argparse.ArgumentParser(description="WhatsApp Pairing Tool")
    parser.add_argument(
        "--phone",
        "-p",
        help="Phone number with country code for 8-digit pairing code",
        default=None,
    )
    args = parser.parse_args()

    if args.phone:
        pair_with_phone(args.phone)
    else:
        run_qr_loop()


if __name__ == "__main__":
    main()
