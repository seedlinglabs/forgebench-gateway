"""Fernet over OpenSSL's libcrypto, only for tests in the build image.

real.py runs the same exchange with the real `cryptography` package on the host.
"""
import base64
import ctypes
import hmac
import os
import time

_ssl = ctypes.CDLL("libcrypto.so.3")
_ssl.EVP_CIPHER_CTX_new.restype = _ssl.EVP_aes_128_cbc.restype = ctypes.c_void_p


class InvalidToken(Exception):
    pass


def _aes(key, iv, data, encrypt):
    context = ctypes.c_void_p(_ssl.EVP_CIPHER_CTX_new())
    out, size, last = ctypes.create_string_buffer(len(data) + 32), ctypes.c_int(), ctypes.c_int()
    try:
        cipher = ctypes.c_void_p(_ssl.EVP_aes_128_cbc())
        good = (_ssl.EVP_CipherInit_ex(context, cipher, None, key, iv, int(encrypt)) == 1
                and _ssl.EVP_CipherUpdate(context, out, ctypes.byref(size), data, len(data)) == 1
                and _ssl.EVP_CipherFinal_ex(context, ctypes.byref(out, size.value), ctypes.byref(last)) == 1)
    finally:
        _ssl.EVP_CIPHER_CTX_free(context)
    if not good:
        raise InvalidToken
    return out.raw[:size.value + last.value]


class Fernet:
    def __init__(self, key):
        key = base64.urlsafe_b64decode(key)
        if len(key) != 32:
            raise ValueError("Fernet key must be 32 url-safe base64-encoded bytes.")
        self._sign, self._encrypt = key[:16], key[16:]

    def encrypt(self, data):
        iv = os.urandom(16)
        signed = b"\x80" + int(time.time()).to_bytes(8, "big") + iv + _aes(self._encrypt, iv, data, True)
        return base64.urlsafe_b64encode(signed + hmac.digest(self._sign, signed, "sha256"))

    def decrypt(self, token):
        try:
            data = base64.urlsafe_b64decode(token)
        except ValueError:
            raise InvalidToken from None
        if len(data) < 57 or data[0] != 0x80:
            raise InvalidToken
        if not hmac.compare_digest(hmac.digest(self._sign, data[:-32], "sha256"), data[-32:]):
            raise InvalidToken
        return _aes(self._encrypt, data[9:25], data[25:-32], False)
