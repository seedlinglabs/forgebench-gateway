"""A pytest plugin that collects provider exchanges from the hosted product's own tests.

It wraps the shared adapters and httpx.MockTransport while those tests run offline, and
writes one JSON line per call: what the adapter was asked, and what the mock answered.
Nothing here records behaviour. merge_harvest.py turns the lines into inputs, and the
recorder runs those through the gateway. Usage is in README.md.
"""

import base64
import functools
import importlib
import inspect
import json
import os
from contextvars import ContextVar

import httpx
import pytest

current = ContextVar("golden_capture", default=None)
node = ""
CHAT, EMBED = "/v1/chat/completions", "/v1/embeddings"
# Module, function, provider prefix, path. A None prefix is the function's first argument.
ADAPTERS = [
    ("anthropic_chat", "send_chat", "anthropic", CHAT), ("azure_chat", "send_chat", "azure", CHAT), ("bedrock_converse", "send_chat", "bedrock", CHAT),
    ("cohere", "send_chat", "cohere", CHAT), ("foundry_chat", "send_chat", "azureai", CHAT), ("gemini.chat", "send_chat", "gemini", CHAT),
    ("vertex_chat", "send_chat", "vertex", CHAT), ("vertex_express", "send_chat", "vertex_express", CHAT), ("audio_translation", "send_translation", "openai", "/v1/audio/translations"),
    ("azure_embeddings", "send_embeddings", "azure", EMBED), ("compatible_embeddings", "send_embeddings", None, EMBED), ("text_embeddings", "send_embeddings", None, EMBED),
    ("google_embeddings", "send_embeddings", None, EMBED), ("deepgram", "send_transcription", "deepgram", "/v1/audio/transcriptions"),
    ("mistral_transcription", "send_transcription", "mistral", "/v1/audio/transcriptions"), ("transcription", "send_transcription", None, "/v1/audio/transcriptions"),
    ("image_edits", "send_edits", "openai", "/v1/images/edits"), ("images", "send_images", "openai", "/v1/images/generations"), ("json_operations", "send_json", None, None),
    ("mistral_moderation", "send_moderation", "mistral", "/v1/moderations"), ("text_rerank", "send_rerank", None, "/v1/rerank"), ("speech", "send_speech", None, "/v1/audio/speech"),
    ("responses", "send_mantle", "bedrock_mantle", "/v1/responses"), ("responses", "send_openrouter", "openrouter", "/v1/responses"), ("responses", "send_xai", "xai", "/v1/responses"),
    ("responses", "send_responses", "openai", "/v1/responses"), ("gemini.interactions", "send_stateless", "gemini", "/v1beta/interactions"),
]


def _raw(data):
    try:
        return data.decode()
    except UnicodeDecodeError:
        return {"base64": base64.b64encode(data).decode()}


def _plain(value):
    if isinstance(value, bytes):
        return {"base64": base64.b64encode(value).decode()}
    if isinstance(value, dict):
        return {k: _plain(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_plain(v) for v in value]
    return value


def _begin(family, path, model, body, headers=None):
    if current.get() is not None:
        return None  # An outer adapter already owns this call.
    try:
        kept = [[k, headers[k]] for k in ("anthropic-version", "anthropic-beta") if headers and k in headers]
        entry = {"family": family, "path": path, "model": model, "body": json.loads(json.dumps(_plain(body))), "headers": kept, "exchanges": [], "node": node}
    except (TypeError, ValueError, RecursionError):
        return None
    return current.set(entry)


def _wrap(module, name, family, path):
    original = getattr(module, name)

    @functools.wraps(original)
    async def wrapped(*args, **kwargs):
        rest = list(args)
        who = rest.pop(0) if family is None and rest else kwargs.get("family", family)
        where = (rest.pop(0) if rest and isinstance(rest[0], str) else kwargs.get("path")) if path is None else path
        body = rest[0] if rest else kwargs.get("body")
        token = _begin(who, where, kwargs.get("model"), body)
        entry = current.get()
        if token is not None:
            entries.append(entry)
        try:
            return await original(*args, **kwargs)
        finally:
            if token is not None:
                current.reset(token)

    setattr(module, name, wrapped)
    # Later imports and handler tables hold references to the original.
    replaced[original] = wrapped


entries, replaced = [], {}


def _wrap_sender(owner, name, read):
    """Wrap a method. ``read`` gets its arguments and returns what _begin needs."""
    original = getattr(owner, name)

    @functools.wraps(original)
    async def wrapped(self, *args, **kwargs):
        try:
            token = _begin(*read(*args, **kwargs))
        except (TypeError, KeyError, AttributeError):
            token = None
        if token is not None:
            entries.append(current.get())
        try:
            return await original(self, *args, **kwargs)
        finally:
            if token is not None:
                current.reset(token)

    setattr(owner, name, wrapped)


def _chat_call(payload, family, upstream, *args, **kwargs):
    return family.name, CHAT, upstream if isinstance(upstream, str) else upstream["model"], payload


def _messages_call(path, upstream, *, stream=False, client_headers=None, **kwargs):
    return "anthropic", path, upstream["model"], {**upstream, **({"stream": True} if stream else {})}, client_headers


def _wrap_invoke(native):
    for name in ("invoke",):
        original = getattr(native, name)

        @functools.wraps(original)
        async def wrapped(target, path, body, headers=None, *args, __original=original, **kwargs):
            token = None if target.replicas else _begin(target.family, path, target.model, body, headers)
            if token is not None:
                entries.append(current.get())
            try:
                return await __original(target, path, body, headers, *args, **kwargs)
            finally:
                if token is not None:
                    current.reset(token)

        setattr(native, name, wrapped)


def _watch_transport():
    original = httpx.MockTransport.handle_async_request

    async def handle(self, request):
        entry = current.get()
        try:
            response = await original(self, request)
        except httpx.TransportError as error:
            if entry is not None:
                kind = {"ConnectError": "connect", "ConnectTimeout": "connect_timeout", "ReadTimeout": "read_timeout", "WriteError": "write"}
                entry["exchanges"].append({"fail": kind.get(type(error).__name__, "read"), "status": 0, "headers": [], "chunks": [], "end": "clean"})
            raise
        if entry is None:
            return response
        seen = {"status": response.status_code, "headers": [[k.decode().lower(), v.decode("latin-1")] for k, v in response.headers.raw], "chunks": [], "end": "clean"}
        entry["exchanges"].append(seen)
        if hasattr(response, "_content"):
            seen["chunks"] = [_raw(response.content)] if response.content else []
            return response
        source = response.stream

        class Tee(httpx.AsyncByteStream):
            async def __aiter__(self):
                seen["end"] = "cut"
                async for chunk in source:
                    seen["chunks"].append(_raw(chunk))
                    yield chunk
                seen["end"] = "clean"

            async def aclose(self):
                await source.aclose()

        response.stream = Tee()
        return response

    httpx.MockTransport.handle_async_request = handle


def pytest_collectstart(collector):
    if replaced:
        return
    replaced[None] = None
    for module, name, family, path in ADAPTERS:
        try:
            loaded = importlib.import_module(f"app.providers.{module}")
        except ImportError:
            continue
        if inspect.iscoroutinefunction(getattr(loaded, name, None)):
            _wrap(loaded, name, family, path)
    for name in ("send_chat", "send_stream"):
        _wrap_sender(importlib.import_module("app.providers.openai_chat").OpenAIChatSender, name, _chat_call)
    _wrap_sender(importlib.import_module("app.providers.anthropic_messages").AnthropicMessagesSender, "send_messages", _messages_call)
    _wrap_invoke(importlib.import_module("app.providers.native"))
    _watch_transport()


@pytest.hookimpl(tryfirst=True)
def pytest_runtest_setup(item):
    global node
    node = item.nodeid


@pytest.hookimpl(trylast=True)
def pytest_runtest_teardown(item):
    # Write after each test, so that a run cut short still counts.
    with open(os.environ["HARVEST_OUT"], "a") as out:
        for entry in entries:
            out.write(json.dumps(entry) + "\n")
    entries.clear()
