"""
Unit tests for WhatsApp MCP recipient resolution.
Verifies that explicit phone numbers, group JIDs, and configured aliases resolve correctly,
while unknown contact names are cleanly rejected with actionable prompts.
"""

import unittest
from unittest.mock import patch
from server import _resolve_jid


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


if __name__ == "__main__":
    unittest.main()
