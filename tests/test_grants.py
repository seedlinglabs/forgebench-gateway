"""Check permission changes against the running gateway with no network calls."""

import sqlite3
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import httpx

from forgebench_gateway.gateway_core import client_keys
from forgebench_gateway.embedding import ClientAccess, LeasedClientKeys, registration_digest
from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
from forgebench_gateway.standalone import create_app
from forgebench_gateway.standalone_demo import SETTINGS, reply

CHAT = "/v1/chat/completions"
REQUEST = {"model": "chat", "messages": [{"role": "user", "content": "Hello"}]}


class GrantTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.clock = self.enterContext(
            patch.object(client_keys, "time", return_value=100)
        )
        self.keys = LeasedClientKeys(max_age_seconds=7)
        self.sent = []
        settings = dict(SETTINGS)
        self.token = settings.pop("FORGEBENCH_GATEWAY_TOKEN")
        self.access = ClientAccess("reader", frozenset({"chat"}), frozenset({CHAT}))
        app = create_app(
            environ=settings,
            client_keys=self.keys,
            client_limits={"reader": MinuteLimiter(rpm=1)},
            mock_provider=self.provider,
        )
        await self.enterAsyncContext(app.router.lifespan_context(app))
        self.api = await self.enterAsyncContext(
            httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app),
                base_url="http://gateway",
                headers={"Authorization": "Bearer " + self.token},
            )
        )

    def provider(self, request):
        self.sent.append(request)
        return reply(request)

    def publish(self, token, revision, issued_at=100):
        return self.keys.publish(
            {registration_digest(token): self.access},
            revision=revision,
            issued_at=issued_at,
        )

    async def test_rotation_keeps_the_same_client_limit(self):
        self.publish(self.token, 1)
        self.assertEqual((await self.api.post(CHAT, json=REQUEST)).status_code, 200)
        self.publish("replacement", 2)
        self.assertEqual((await self.api.post(CHAT, json=REQUEST)).status_code, 401)
        self.api.headers["authorization"] = "Bearer replacement"
        limited = await self.api.post(CHAT, json=REQUEST)
        self.assertEqual(limited.status_code, 429)
        self.assertGreater(int(limited.headers["retry-after"]), 0)
        self.assertEqual(len(self.sent), 1)

    async def test_missing_and_stale_snapshots_block_dispatch(self):
        self.assertEqual((await self.api.post(CHAT, json=REQUEST)).status_code, 503)
        self.assertTrue(self.publish(self.token, 10))
        self.clock.return_value = 107
        self.assertFalse(self.publish(self.token, 10, issued_at=107))
        self.assertEqual((await self.api.post(CHAT, json=REQUEST)).status_code, 503)
        self.assertEqual(self.sent, [])

    async def test_revocation_during_upload_prevents_the_send(self):
        self.publish(self.token, 1)

        async def upload():
            yield b'{"model":"chat",'
            self.keys.publish({}, revision=2, issued_at=100)
            yield b'"messages":[{"role":"user","content":"Hello"}]}'

        response = await self.api.post(CHAT, content=upload())
        self.assertEqual(response.status_code, 401)
        self.assertEqual(self.sent, [])


class RegistryTest(unittest.TestCase):
    def setUp(self):
        self.path = Path(self.enterContext(TemporaryDirectory())) / "keys.db"
        self.writer = SQLiteClientKeys(self.path)
        self.reader = SQLiteClientKeys(self.path, create=False)
        self.access = ClientAccess("reader", frozenset({"chat"}))
        self.writer.register("key", self.access)
        self.digest = registration_digest("key")

    def test_same_thread_sees_committed_grant_changes(self):
        self.assertEqual(self.reader._lookup(self.digest), self.access)
        self.writer.block("key")
        self.assertIsNone(self.reader._lookup(self.digest))
        self.writer.unblock("key")
        self.assertEqual(self.reader._lookup(self.digest), self.access)
        self.writer.revoke("key")
        self.assertIsNone(self.reader._lookup(self.digest))

    def test_reader_rejects_insecure_file_and_follows_replacement(self):
        self.assertEqual(self.reader._lookup(self.digest), self.access)
        self.path.chmod(0o644)
        with self.assertRaises(sqlite3.OperationalError):
            self.reader._lookup(self.digest)
        self.path.chmod(0o600)
        self.assertEqual(self.reader._lookup(self.digest), self.access)
        replacement = self.path.with_suffix(".new")
        SQLiteClientKeys(replacement)
        replacement.replace(self.path)
        self.assertIsNone(self.reader._lookup(self.digest))
