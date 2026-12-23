"""Pure key derivation + value decryption, with the OS-keyring read injected."""
from __future__ import annotations

import base64
import ctypes
import hashlib
import json
import subprocess
from ctypes import wintypes
from pathlib import Path
from typing import Final

from cookie_paths import UnsupportedPlatform

LINUX_FIXED_PASSWORD: Final = b"peanuts"
CRYPTPROTECT_UI_FORBIDDEN: Final = 0x1


class UndecryptableCookie(ValueError):
    """Raised when a cookie value cannot be decrypted; the value must not be used."""


class AppBoundCookie(UndecryptableCookie):
    """Raised for Chrome app-bound (v20) cookies, which only Chrome itself can decrypt."""


def derive_key(platform: str, secret: bytes) -> bytes:
    if platform == "win32":
        if len(secret) != 32:
            raise ValueError(f"win32 os_crypt key must be 32 bytes, got {len(secret)}")
        return secret
    if platform in ("darwin", "linux"):
        from cryptography.hazmat.primitives import hashes
        from cryptography.hazmat.primitives.kdf.pbkdf2 import PBKDF2HMAC

        iterations = 1003 if platform == "darwin" else 1
        return PBKDF2HMAC(algorithm=hashes.SHA1(), length=16, salt=b"saltysalt", iterations=iterations).derive(secret)
    raise UnsupportedPlatform(f"unsupported platform for key derivation: {platform!r}")


def decrypt_chromium_value(platform: str, key: bytes, encrypted: bytes, host_key: str) -> str:
    if not encrypted:
        return ""
    prefix = encrypted[:3]
    if prefix == b"v20":
        raise AppBoundCookie("cookie is protected by Chrome app-bound encryption")
    if prefix in (b"v10", b"v11"):
        plaintext = _decrypt_versioned(platform, key, encrypted)
    elif prefix[:1] == b"v" and prefix[1:].isdigit():
        raise UndecryptableCookie(f"unsupported cookie encryption version {prefix.decode()}")
    else:
        plaintext = encrypted
    # Newer Chromium stores SHA-256(host_key) in front of the value.
    plaintext = plaintext.removeprefix(hashlib.sha256(host_key.encode()).digest())
    try:
        return plaintext.decode("utf-8")
    except UnicodeDecodeError as error:
        raise UndecryptableCookie("decrypted cookie is not valid UTF-8") from error


def _decrypt_versioned(platform: str, key: bytes, encrypted: bytes) -> bytes:
    from cryptography.exceptions import InvalidTag
    from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
    from cryptography.hazmat.primitives.padding import PKCS7

    try:
        if platform == "win32":
            nonce, ciphertext, tag = encrypted[3:15], encrypted[15:-16], encrypted[-16:]
            decryptor = Cipher(algorithms.AES(key), modes.GCM(nonce, tag)).decryptor()
            return decryptor.update(ciphertext) + decryptor.finalize()
        if platform == "linux" and encrypted[:3] == b"v10":
            # On Linux only v11 uses the keyring; v10 always uses this fixed password.
            key = derive_key(platform, LINUX_FIXED_PASSWORD)
        decryptor = Cipher(algorithms.AES128(key), modes.CBC(b" " * 16)).decryptor()
        padded = decryptor.update(encrypted[3:]) + decryptor.finalize()
        unpadder = PKCS7(128).unpadder()
        return unpadder.update(padded) + unpadder.finalize()
    except (InvalidTag, ValueError) as error:
        raise UndecryptableCookie("cookie does not decrypt with this profile's key") from error


def macos_keyring_secret(safe_storage: str) -> bytes:
    result = subprocess.run(
        ["security", "find-generic-password", "-s", safe_storage, "-w"],
        capture_output=True, text=True, timeout=30,
    )
    if result.returncode != 0:
        raise RuntimeError(f"cannot read {safe_storage} from Keychain: {result.stderr.strip()}")
    return result.stdout.strip().encode()


def linux_keyring_secret(safe_storage: str) -> bytes:
    try:
        import secretstorage
    except ImportError:
        return LINUX_FIXED_PASSWORD
    conn = secretstorage.dbus_init()
    for item in secretstorage.get_default_collection(conn).get_all_items():
        if item.get_label() == safe_storage:
            return item.get_secret()
    return LINUX_FIXED_PASSWORD


class DataBlob(ctypes.Structure):
    _fields_ = [("cbData", wintypes.DWORD), ("pbData", ctypes.POINTER(ctypes.c_char))]


def dpapi_unprotect(blob: bytes) -> bytes:
    crypt32 = ctypes.WinDLL("crypt32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32")
    crypt32.CryptUnprotectData.argtypes = [
        ctypes.POINTER(DataBlob), ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p,
        wintypes.DWORD, ctypes.POINTER(DataBlob),
    ]
    crypt32.CryptUnprotectData.restype = wintypes.BOOL
    kernel32.LocalFree.argtypes = [ctypes.c_void_p]
    kernel32.LocalFree.restype = ctypes.c_void_p

    buffer = ctypes.create_string_buffer(blob, len(blob))
    source = DataBlob(len(blob), ctypes.cast(buffer, ctypes.POINTER(ctypes.c_char)))
    result = DataBlob()
    if not crypt32.CryptUnprotectData(
        ctypes.byref(source), None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, ctypes.byref(result)
    ):
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        return ctypes.string_at(result.pbData, result.cbData)
    finally:
        kernel32.LocalFree(result.pbData)


def windows_oscrypt_key(local_state_path: Path) -> bytes:
    state = json.loads(local_state_path.read_text(encoding="utf-8"))
    blob = base64.b64decode(state["os_crypt"]["encrypted_key"])[5:]
    return dpapi_unprotect(blob)
