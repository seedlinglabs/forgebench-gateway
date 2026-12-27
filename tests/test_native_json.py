"""The optional C codec must agree with msgspec or leave the value to it."""

import importlib.util
import json
import os
import random
import unittest
from unittest.mock import patch

from forgebench_gateway.providers.request_json import encode_request, request_decoder

TEXT = [
    "a", '"', "\\", "/", "\n", "\x00", "\x1f", "\x7f", "\u00e9", "\u0100", "\u6f22", "\uffff", "\U0001f600",
    "x" * 15, "y" * 16, "z" * 17,
]


def outcome(call, value):
    try:
        return repr(call(value))
    except (ValueError, RecursionError) as exc:
        return type(exc), str(exc)


@unittest.skipUnless(
    all(importlib.util.find_spec(name) for name in ("forgebench_gateway_accel", "msgspec")), "optional packages",
)
class NativeJsonTest(unittest.TestCase):
    def check(self, call, value):
        results = []
        for name in ("msgspec", "native"):
            with patch.dict(os.environ, FORGEBENCH_GATEWAY_JSON_DECODER=name):
                results.append(outcome(call(), value))
        self.assertEqual(*results)

    def decode(self, raw):
        self.check(lambda: request_decoder(require_encodable=True), raw)

    def encode(self, value):
        self.check(lambda: encode_request, value)

    def test_random_values_and_damaged_input(self):
        rng = random.Random(1)

        def text():
            return "".join(rng.choices(rng.sample(TEXT, 3), k=rng.choice((0, 1, 5, 40))))

        def value(depth):
            kind = rng.random()
            if depth == 0 or kind < 0.5:
                return text()
            if kind < 0.7:
                return rng.choice((None, True, 0, -1, 2**63, 2**64, -(2**63), 0.5, -0.0, 1e16, 1e-5, 1e300))
            if kind < 0.85:
                return [value(depth - 1) for _ in range(rng.randrange(4))]
            return {text(): value(depth - 1) for _ in range(rng.randrange(4))}

        for _ in range(300):
            item = {"a": value(4)}
            self.encode(item)
            for ascii_only in (False, True):
                raw = json.dumps(item, ensure_ascii=ascii_only).encode()
                self.decode(raw)
                for _ in range(10):
                    self.decode(raw[:rng.randrange(len(raw))])
                    at = rng.randrange(len(raw))
                    self.decode(raw[:at] + bytes([rng.choice(b'"\\{}[],:u0dD8 \x00\xff\x80e.-')]) + raw[at + 1:])

    def test_values_left_to_the_other_codec(self):
        cycle = []
        cycle.append(cycle)
        for value in (cycle, "\ud800", "a" * 40 + "\udfff", float("nan"), [1] * 300_000):
            self.encode({"a": value})
        for raw in (
            b"", b"-", b"01", b"-0", b"1e400", b"NaN", b"1" * 5000, b'"\\ud83d"', b'"\\udc00"', b'"\\ud83d\\u0041"',
            b'{"a":1,"\\u0061":2,"b":3,"a":4}', b"[" * 97 + b"]" * 97, b"[" * 100_000, b'{"a":' * 100_000,
            b'"' + b"\\" * 99_999, b"[1,]", b'{"a":1,}', b"\xef\xbb\xbf1", b"1 1",
        ):
            with self.subTest(raw=raw[:30]):
                self.decode(raw)
