"""
Unit tests for WhatsApp MCP recipient resolution and alias management.
Verifies that explicit phone numbers, group JIDs, and configured aliases resolve correctly,
and tests setting, listing, and deleting aliases dynamically.
"""

import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from server import (
    _resolve_jid,
    whatsapp_set_alias,
    whatsapp_list_aliases,
    whatsapp_delete_alias,
)


class TestRecipientResolution(unittest.TestCase):
    def test_explicit_international_number(self):
        jid = _resolve_jid("+919876543210")
        self.assertEqual(jid.User, "919876543210")
        self.assertEqual(jid.Server, "s.whatsapp.net")

    def test_explicit_10_digit_indian_number(self):
        jid = _resolve_jid("9876543210")
        self.assertEqual(jid.User, "919876543210")
        self.assertEqual(jid.Server, "s.whatsapp.net")

    def test_explicit_group_jid(self):
        jid = _resolve_jid("120363424593372951@g.us")
        self.assertEqual(jid.User, "120363424593372951")
        self.assertEqual(jid.Server, "g.us")

    @patch("server._lookup_alias")
    def test_configured_aliases_resolve_correctly(self, mock_lookup):
        mock_aliases = {
            "father": "+919876543211",
            "dad": "+919876543211",
            "mother": "+919876543212",
            "mom": "+919876543212",
            "alice": "+14155552671",
        }
        mock_lookup.side_effect = lambda key: mock_aliases.get(key.strip().lower())

        test_cases = [
            ("father", "919876543211"),
            ("Father", "919876543211"),
            ("dad", "919876543211"),
            ("Mother", "919876543212"),
            ("Mom", "919876543212"),
            ("Alice", "14155552671"),
        ]
        for alias, expected_phone in test_cases:
            jid = _resolve_jid(alias)
            self.assertEqual(jid.User, expected_phone, f"Failed for alias '{alias}'")
            self.assertEqual(jid.Server, "s.whatsapp.net")

    @patch("server._lookup_alias", return_value=None)
    def test_unconfigured_contact_names_are_rejected(self, mock_lookup):
        for name in ["UnknownPerson", "RandomFriend", "ColleagueXYZ"]:
            with self.assertRaises(ValueError) as ctx:
                _resolve_jid(name)
            self.assertIn("not found in aliases.json", str(ctx.exception))
            self.assertIn("explicitly ask the user", str(ctx.exception))

    def test_invalid_short_number(self):
        with self.assertRaises(ValueError) as ctx:
            _resolve_jid("123")
        self.assertIn("Invalid phone number format", str(ctx.exception))


class TestAliasManagement(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.temp_file = Path(self.temp_dir.name) / "aliases.json"
        self.patcher = patch("server.ALIASES_FILE", self.temp_file)
        self.patcher.start()

    async def asyncTearDown(self):
        self.patcher.stop()
        self.temp_dir.cleanup()

    async def test_set_and_list_alias(self):
        res = await whatsapp_set_alias("Rahul", "+919876543210")
        self.assertEqual(res["status"], "success")
        self.assertEqual(res["phone_number"], "+919876543210")

        list_res = await whatsapp_list_aliases()
        self.assertEqual(list_res["count"], 1)
        self.assertEqual(list_res["aliases"]["rahul"], "+919876543210")

        # Resolve through recipient resolver
        jid = _resolve_jid("Rahul")
        self.assertEqual(jid.User, "919876543210")

    async def test_set_alias_with_10_digit_number(self):
        res = await whatsapp_set_alias("dad", "9876543210")
        self.assertEqual(res["status"], "success")
        self.assertEqual(res["phone_number"], "+919876543210")

    async def test_set_alias_invalid_number(self):
        res = await whatsapp_set_alias("test", "not_a_number")
        self.assertIn("error", res)

    async def test_delete_alias(self):
        await whatsapp_set_alias("friend", "+919876543210")
        del_res = await whatsapp_delete_alias("friend")
        self.assertEqual(del_res["status"], "success")

        # Confirm deleted
        list_res = await whatsapp_list_aliases()
        self.assertEqual(list_res["count"], 0)

        # Deleting non-existent alias
        del_res2 = await whatsapp_delete_alias("friend")
        self.assertEqual(del_res2["status"], "not_found")


if __name__ == "__main__":
    unittest.main()
