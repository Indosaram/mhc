# SPDX-License-Identifier: MIT
"""Tests for the ultimate-browsing cookie scripts, on synthetic browser databases.

Run: uv run --no-project --python 3.12 --with cryptography python -B tools/ulw-bench/cookie_scripts_test.py
"""
from __future__ import annotations

import base64
import contextlib
import ctypes
import hashlib
import io
import json
import os
import shutil
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
from cryptography.hazmat.primitives.padding import PKCS7

sys.dont_write_bytecode = True
SCRIPTS = Path(__file__).resolve().parents[2] / "assets/omo-latest/skills/ultimate-browsing/scripts"
sys.path.insert(0, str(SCRIPTS))

import cookie_crypto
import cookie_paths
import extract_cookies as script

HOST = ".example.com"
WIN_KEY = bytes(range(32))
APP_BOUND = b"v20" + bytes(range(40))


def host_hash(host: str = HOST) -> bytes:
    return hashlib.sha256(host.encode()).digest()


def encrypt_cbc(platform: str, secret: bytes, plaintext: bytes, prefix: bytes = b"v10") -> bytes:
    padder = PKCS7(128).padder()
    padded = padder.update(plaintext) + padder.finalize()
    key = cookie_crypto.derive_key(platform, secret)
    encryptor = Cipher(algorithms.AES128(key), modes.CBC(b" " * 16)).encryptor()
    return prefix + encryptor.update(padded) + encryptor.finalize()


def encrypt_gcm(key: bytes, plaintext: bytes) -> bytes:
    nonce = b"n" * 12
    encryptor = Cipher(algorithms.AES(key), modes.GCM(nonce)).encryptor()
    ciphertext = encryptor.update(plaintext) + encryptor.finalize()
    return b"v10" + nonce + ciphertext + encryptor.tag


class TempDirCase(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)

    def chrome_db(self, platform: str, encrypted: dict[str, bytes], plain: dict[str, str]) -> None:
        profile = self.root / cookie_paths.BROWSERS["chrome"]["dirs"][platform] / "Default"
        profile.mkdir(parents=True)
        rows = [(name, "", value) for name, value in encrypted.items()]
        rows += [(name, value, b"") for name, value in plain.items()]
        with contextlib.closing(sqlite3.connect(profile / "Cookies")) as conn:
            conn.execute(
                "CREATE TABLE cookies (name TEXT, value TEXT, encrypted_value BLOB, host_key TEXT, path TEXT, "
                "expires_utc INTEGER, is_secure INTEGER, is_httponly INTEGER, samesite INTEGER)"
            )
            conn.executemany(
                "INSERT INTO cookies VALUES (?, ?, ?, ?, '/', 0, 1, 1, 1)",
                [(name, value, blob, HOST) for name, value, blob in rows],
            )
            conn.commit()

    def firefox_db(self, base: Path) -> Path:
        profile = base / "Mozilla/Firefox/Profiles/abc.default-release"
        profile.mkdir(parents=True)
        db = profile / "cookies.sqlite"
        with contextlib.closing(sqlite3.connect(db)) as conn:
            conn.execute(
                "CREATE TABLE moz_cookies (name TEXT, value TEXT, host TEXT, path TEXT, expiry INTEGER, "
                "isSecure INTEGER, isHttpOnly INTEGER, sameSite INTEGER)"
            )
            conn.execute("INSERT INTO moz_cookies VALUES ('sid', 'fox', ?, '/', 0, 1, 1, 1)", (HOST,))
            conn.commit()
        return db


class DecryptTests(unittest.TestCase):
    def test_host_hash_is_stripped_and_old_values_are_untouched(self) -> None:
        cases = {
            "linux": lambda text: encrypt_cbc("linux", b"secret", text, b"v11"),
            "darwin": lambda text: encrypt_cbc("darwin", b"secret", text),
            "win32": lambda text: encrypt_gcm(WIN_KEY, text),
        }
        for platform, encrypt in cases.items():
            key = cookie_crypto.derive_key(platform, WIN_KEY if platform == "win32" else b"secret")
            for value in ("hello", "", "x" * 40):
                with self.subTest(platform=platform, value=value):
                    old = cookie_crypto.decrypt_chromium_value(platform, key, encrypt(value.encode()), HOST)
                    new = cookie_crypto.decrypt_chromium_value(
                        platform, key, encrypt(host_hash() + value.encode()), HOST
                    )
                    self.assertEqual((old, new), (value, value))

    def test_hash_of_another_host_is_refused(self) -> None:
        encrypted = encrypt_gcm(WIN_KEY, host_hash(".other.example") + b"hello")
        with self.assertRaises(cookie_crypto.UndecryptableCookie):
            cookie_crypto.decrypt_chromium_value("win32", WIN_KEY, encrypted, HOST)

    def test_linux_v10_uses_the_fixed_password_when_a_keyring_secret_exists(self) -> None:
        key = cookie_crypto.derive_key("linux", b"keyring secret")
        encrypted = encrypt_cbc("linux", b"peanuts", b"hello")
        self.assertEqual(cookie_crypto.decrypt_chromium_value("linux", key, encrypted, HOST), "hello")

    def test_app_bound_cookie_is_refused(self) -> None:
        with self.assertRaises(cookie_crypto.AppBoundCookie):
            cookie_crypto.decrypt_chromium_value("win32", WIN_KEY, APP_BOUND, HOST)

    def test_unreadable_values_are_refused(self) -> None:
        cases = {
            "wrong key": ("win32", encrypt_gcm(bytes(32), b"hello")),
            "truncated gcm": ("win32", b"v10short"),
            "not utf-8": ("win32", encrypt_gcm(WIN_KEY, b"\xff\xfe")),
            "unknown version": ("linux", b"v12whatever"),
            "partial block": ("darwin", b"v10" + b"x" * 15),
            "empty cbc": ("darwin", b"v10"),
        }
        for name, (platform, encrypted) in cases.items():
            key = WIN_KEY if platform == "win32" else cookie_crypto.derive_key(platform, b"secret")
            with self.subTest(name), self.assertRaises(cookie_crypto.UndecryptableCookie):
                cookie_crypto.decrypt_chromium_value(platform, key, encrypted, HOST)


class WindowsKeyTests(TempDirCase):
    def test_local_state_is_read_as_utf8(self) -> None:
        local_state = self.root / "Local State"
        encoded = base64.b64encode(b"DPAPI" + b"blob").decode()
        state = {"profile": "\ud504\ub85c\ud544 \u2713", "os_crypt": {"encrypted_key": encoded}}
        local_state.write_text(json.dumps(state, ensure_ascii=False), encoding="utf-8")
        with mock.patch.object(cookie_crypto, "dpapi_unprotect", side_effect=lambda blob: blob[::-1]):
            self.assertEqual(cookie_crypto.windows_oscrypt_key(local_state), b"bolb")

    if sys.platform == "win32":

        def test_dpapi_round_trip(self) -> None:
            buffer = ctypes.create_string_buffer(WIN_KEY, len(WIN_KEY))
            source = cookie_crypto.DataBlob(len(WIN_KEY), ctypes.cast(buffer, ctypes.POINTER(ctypes.c_char)))
            protected = cookie_crypto.DataBlob()
            self.assertTrue(
                ctypes.WinDLL("crypt32").CryptProtectData(
                    ctypes.byref(source), None, None, None, None, cookie_crypto.CRYPTPROTECT_UI_FORBIDDEN,
                    ctypes.byref(protected),
                )
            )
            blob = ctypes.string_at(protected.pbData, protected.cbData)
            local_free = ctypes.WinDLL("kernel32").LocalFree
            local_free.argtypes = [ctypes.c_void_p]
            local_free.restype = ctypes.c_void_p
            local_free(protected.pbData)
            self.assertEqual(cookie_crypto.dpapi_unprotect(blob), WIN_KEY)


class ExtractTests(TempDirCase):
    def test_protected_cookies_are_skipped_and_counted(self) -> None:
        self.chrome_db(
            "win32",
            {
                "good": encrypt_gcm(WIN_KEY, host_hash() + b"hello"),
                "bound": APP_BOUND,
                "bound2": APP_BOUND,
                "broken": encrypt_gcm(bytes(32), b"hello"),
            },
            {"unencrypted": "plain"},
        )
        result = script.extract_cookies("chrome", ["example.com"], "win32", lambda _name: WIN_KEY, self.root)
        self.assertEqual({c["name"]: c["value"] for c in result.cookies}, {"good": "hello", "unencrypted": "plain"})
        self.assertEqual((result.app_bound, result.undecryptable), (2, 1))

    def test_firefox_on_windows_is_read_from_roaming_appdata(self) -> None:
        env = {"APPDATA": str(self.root / "Roaming"), "LOCALAPPDATA": str(self.root / "Local")}
        base = cookie_paths.platform_base("win32", "firefox", env)
        self.assertEqual(base, self.root / "Roaming")
        self.assertEqual(cookie_paths.platform_base("win32", "chromium", env), self.root / "Local")
        self.firefox_db(base)
        result = script.extract_cookies("firefox", ["example.com"], "win32", base_override=base)
        self.assertEqual([c["value"] for c in result.cookies], ["fox"])

    def test_locked_database_on_windows_says_to_close_the_browser(self) -> None:
        db = self.firefox_db(self.root)
        with (
            mock.patch.object(shutil, "copyfile", side_effect=PermissionError(13, "in use")),
            self.assertRaisesRegex(script.CookieDatabaseLocked, r"Close the browser and try again\."),
        ):
            script.extract_firefox(db, ["example.com"], "win32")

    def test_cookie_file_is_written_without_fchmod(self) -> None:
        output = self.root / "out" / "cookies.json"
        with mock.patch.object(os, "fchmod", side_effect=AttributeError("fchmod"), create=True):
            script.write_cookie_file(output, [])
        self.assertEqual(json.loads(output.read_text(encoding="utf-8")), [])
        if os.name == "posix":
            self.assertEqual(output.stat().st_mode & 0o777, 0o600)


class MainTests(TempDirCase):
    def run_main(self, extraction: script.Extraction | Exception) -> tuple[int, str, Path]:
        output = self.root / "cookies.json"
        stderr = io.StringIO()
        with (
            mock.patch.object(script, "extract_cookies", side_effect=[extraction]),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(stderr),
        ):
            code = script.main(["--browser", "chrome", "--domain", "example.com", "--output", str(output)])
        return code, stderr.getvalue(), output

    def test_only_protected_cookies_exits_1_and_writes_nothing(self) -> None:
        code, stderr, output = self.run_main(script.Extraction([], app_bound=2, undecryptable=1))
        self.assertEqual(code, 1)
        self.assertIn("Skipped 2 cookies", stderr)
        self.assertIn("Skipped 1 cookies", stderr)
        self.assertFalse(output.exists())

    def test_readable_cookies_are_saved_when_others_are_skipped(self) -> None:
        cookie: script.CookieRecord = {
            "name": "good", "value": "hello", "domain": HOST, "path": "/",
            "expires": 0, "secure": True, "httpOnly": True, "sameSite": "Lax",
        }
        code, stderr, output = self.run_main(script.Extraction([cookie], app_bound=1))
        self.assertEqual(code, 0)
        self.assertIn("Skipped 1 cookies", stderr)
        self.assertEqual(json.loads(output.read_text(encoding="utf-8")), [cookie])

    def test_locked_database_exits_1(self) -> None:
        code, stderr, output = self.run_main(script.CookieDatabaseLocked("locked"))
        self.assertEqual((code, stderr.strip()), (1, "locked"))
        self.assertFalse(output.exists())


class InjectTests(unittest.TestCase):
    def test_node_error_text_is_read_as_utf8(self) -> None:
        failing = "process.stderr.write(Buffer.from([0xc3, 0xa9, 0xff])); process.exitCode = 1"
        with (
            mock.patch.object(script, "_CDP_SET_COOKIES_SCRIPT", failing),
            self.assertRaisesRegex(RuntimeError, "^\u00e9\ufffd$"),
        ):
            script.inject_cookies([], 9242)


if __name__ == "__main__":
    unittest.main()
