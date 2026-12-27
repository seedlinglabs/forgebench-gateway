"""Exactly one header may carry a client credential."""

import unittest
from itertools import product

from starlette.requests import Request

from forgebench_gateway.standalone_auth import _only_credential, _supplied_credential


class CredentialTest(unittest.TestCase):
    def test_matches_header_lookup(self):
        values = [b"Bearer key", b"bearer key", b"Bearer ", b"key", b"", b"Basic key", b"Bearer caf\xe9"]
        items = [(name, value) for name in (b"authorization", b"x-api-key") for value in values]
        for headers in [[], *([i] for i in items), *(list(pair) for pair in product(items, repeat=2))]:
            request = Request({"type": "http", "headers": [(b"host", b"x"), *headers]})
            expected = _supplied_credential(request) if len(headers) == 1 else ""
            self.assertEqual(_only_credential(request), expected, headers)


if __name__ == "__main__":
    unittest.main()
