"""A minimal working request and reply for every provider and route pair."""

import base64
import json
import struct

import formats
from formats import JSON, dumps
from recorder import BOUNDARY, TOKEN, Case, Reply

CHAT, MESSAGES, COUNT = "/v1/chat/completions", "/v1/messages", "/v1/messages/count_tokens"
RESPONSES, INPUT_TOKENS, COMPACT = "/v1/responses", "/v1/responses/input_tokens", "/v1/responses/compact"
EMBEDDINGS, RERANK, MODERATIONS, OCR = "/v1/embeddings", "/v1/rerank", "/v1/moderations", "/v1/ocr"
SPEECH, TRANSCRIPTIONS = "/v1/audio/speech", "/v1/audio/transcriptions"
TRANSLATIONS, IMAGES, EDITS = "/v1/audio/translations", "/v1/images/generations", "/v1/images/edits"
INTERACTIONS = "/v1beta/interactions"
STREAMING = (CHAT, MESSAGES, RESPONSES, INTERACTIONS)
# Directory names in the corpus.
NAMES = {
    CHAT: "chat", MESSAGES: "messages", COUNT: "count_tokens", RESPONSES: "responses", INPUT_TOKENS: "input_tokens",
    COMPACT: "compact", EMBEDDINGS: "embeddings", RERANK: "rerank", MODERATIONS: "moderations", OCR: "ocr",
    SPEECH: "speech", TRANSCRIPTIONS: "transcriptions", TRANSLATIONS: "translations", IMAGES: "image_generations",
    EDITS: "image_edits", INTERACTIONS: "interactions",
}
ALIAS = "public-alias"

PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
)
_SAMPLES = bytes([128]) * 800
WAV = (
    b"RIFF" + struct.pack("<I", 36 + len(_SAMPLES)) + b"WAVEfmt "
    + struct.pack("<IHHIIHH", 16, 1, 1, 8000, 8000, 1, 8) + b"data" + struct.pack("<I", len(_SAMPLES)) + _SAMPLES
)


def multipart(parts):
    """Encode (name, value) and (name, (filename, bytes, media type)) pairs with a fixed boundary."""
    out = b""
    for name, value in parts:
        head = f'content-disposition: form-data; name="{name}"'
        if isinstance(value, tuple):
            filename, data, mime = value
            head += f'; filename="{filename}"\r\ncontent-type: {mime}'
        else:
            data = value.encode()
        out += f"--{BOUNDARY}\r\n{head}\r\n\r\n".encode() + data + b"\r\n"
    return out + f"--{BOUNDARY}--\r\n".encode()


MULTIPART = [("content-type", f"multipart/form-data; boundary={BOUNDARY}")]

KEY_ENV = {"vertex": "VERTEX_ACCESS_TOKEN", "openai_compatible_embeddings": "OPENAI_COMPATIBLE_API_KEY",
           "openai_compatible_responses": "OPENAI_COMPATIBLE_API_KEY"}
SETTINGS = {
    "azure": {"AZURE_OPENAI_RESOURCE": "golden-resource"},
    "azureai": {"AZURE_AI_RESOURCE": "golden-foundry"},
    "bedrock": {"BEDROCK_REGION": "us-east-1"},
    "bedrock_mantle": {"BEDROCK_MANTLE_REGION": "us-east-1"},
    "vertex": {"VERTEX_PROJECT": "golden-project", "VERTEX_LOCATION": "us-central1"},
    "openai_compatible": {"OPENAI_COMPATIBLE_HOST": "models.golden.example"},
    "openai_compatible_embeddings": {"OPENAI_COMPATIBLE_HOST": "models.golden.example"},
    "openai_compatible_responses": {"OPENAI_COMPATIBLE_HOST": "models.golden.example"},
    "anthropic_compatible": {"ANTHROPIC_COMPATIBLE_HOST": "claude.golden.example"},
}


def key_name(family):
    return KEY_ENV.get(family, f"{family.upper()}_API_KEY")


def provider_key(family):
    return "golden-key-" + key_name(family).lower().replace("_api_key", "").replace("_", "-")


def environment(family, model, **extra):
    return {
        "FORGEBENCH_GATEWAY_MODELS": json.dumps({ALIAS: f"{family}/{model}"}), "FORGEBENCH_GATEWAY_TOKEN": TOKEN,
        key_name(family): provider_key(family), **SETTINGS.get(family, {}), **extra,
    }


USER = {"role": "user", "content": "Say hello."}
CHAT_BODY = {"model": ALIAS, "messages": [USER]}
MESSAGES_BODY = {"model": ALIAS, "max_tokens": 64, "messages": [USER]}
RESPONSES_BODY = {"model": ALIAS, "input": "Say hello."}


class Route:
    def __init__(self, family, path, model, body, reply, *, format=None, accounting="policy", env=None, multipart=False,
                 reply_headers=JSON):
        self.family, self.path, self.model, self.body = family, path, model, body
        self.format, self.accounting, self.extra = format, accounting, env or {}
        self.multipart, self.reply, self.reply_headers = multipart, reply, reply_headers

    @property
    def prefix(self):
        return f"{self.family}/{NAMES[self.path]}"

    def with_model(self, model, format=None):
        return Route(self.family, self.path, model, self.body, None if format else self.reply, format=format or self.format,
                     accounting=self.accounting, env=self.extra, multipart=self.multipart, reply_headers=self.reply_headers)

    def default_reply(self):
        body = self.reply if self.reply is not None else self.format.buffered(self.model)
        return Reply([body if isinstance(body, bytes) else dumps(body)], headers=list(self.reply_headers))

    def stream_reply(self, ending="clean"):
        chunks, end = self.format.stream(self.model, ending)
        return Reply(chunks, headers=list(self.format.headers), end=end)

    def case(self, name, body=None, replies=None, *, headers=(), accounting=None, env=None, policy=None, path=None,
             raw=None, note="", operations=None, **fields):
        """One case. ``fields`` are merged over the minimal body and None is a JSON null."""
        value = {**self.body, **fields} if body is None else body
        if raw is not None:
            content = raw
        elif self.multipart:
            content = multipart(value.items() if isinstance(value, dict) else value)
        else:
            content = dumps(value)
        base = list(MULTIPART if self.multipart else JSON)
        if replies is None:
            replies = [self.stream_reply() if isinstance(value, dict) and value.get("stream") is True and self.format
                       else self.default_reply()]
        return Case(f"{self.prefix}/{name}", environment(self.family, self.model, **self.extra, **(env or {})),
                    path or self.path, content, replies, headers=[*base, *headers],
                    accounting=accounting or self.accounting, policy=policy or {}, note=note,
                    operations=(COMPACT,) if operations is None and self.path == COMPACT else operations)


def _vectors(model):
    return {"object": "list", "model": model, "data": [{"object": "embedding", "index": 0, "embedding": [0.25, -0.5, 1]}],
            "usage": {"prompt_tokens": 3, "total_tokens": 3}}


def build():
    f = formats
    routes = []

    def add(*args, **kwargs):
        routes.append(Route(*args, **kwargs))

    chat = {
        "openai": ("gpt-4o-mini", f.OpenAIChat), "openrouter": ("anthropic/claude-sonnet-4.5", f.OpenAIChat),
        "vultr": ("kimi-k2-instruct", f.OpenAIChat), "xai": ("grok-4.5", f.OpenAIChat),
        "groq": ("llama-3.3-70b-versatile", f.OpenAIChat), "deepseek": ("deepseek-v4-flash", f.OpenAIChat),
        "mistral": ("mistral-large-2512", f.OpenAIChat), "moonshot": ("kimi-k3", f.OpenAIChat),
        "minimax": ("MiniMax-M3", f.OpenAIChat), "zai": ("glm-5.3", f.OpenAIChat),
        "nvidia": ("moonshotai/kimi-k3.1-pro", f.OpenAIChat),
        "together_ai": ("meta-llama/Llama-3.3-70B-Instruct-Turbo", f.OpenAIChat), "sarvam": ("sarvam-105b", f.OpenAIChat),
        "openai_compatible": ("local-model", f.OpenAIChat), "azure": ("gpt-prod", f.OpenAIChat),
        "azureai": ("Llama-3.3-70B-Instruct", f.OpenAIChat), "anthropic": ("claude-sonnet-4-5", f.Anthropic),
        "gemini": ("gemini-2.5-flash", f.Gemini), "vertex": ("gemini-2.5-flash", f.Gemini),
        "vertex_express": ("gemini-2.5-flash", f.Gemini),
        "bedrock": ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", f.Bedrock), "cohere": ("command-a-03-2025", f.Cohere),
    }
    for family, (model, format) in chat.items():
        add(family, CHAT, model, CHAT_BODY, None, format=format)
    add("anthropic", MESSAGES, "claude-sonnet-4-5", MESSAGES_BODY, None, format=f.Anthropic)
    add("anthropic_compatible", MESSAGES, "local-claude", MESSAGES_BODY, None, format=f.Anthropic)
    add("anthropic", COUNT, "claude-sonnet-4-5", {"model": ALIAS, "messages": [USER]}, {"input_tokens": 11}, accounting="none")

    for family, model in (("openai", "gpt-4o-mini"), ("openrouter", "openai/gpt-4o-mini"), ("xai", "grok-4.5"),
                          ("bedrock_mantle", "openai.gpt-5.4")):
        add(family, RESPONSES, model, RESPONSES_BODY, None, format=f.Responses)
    add("azure", RESPONSES, "gpt-prod", {**RESPONSES_BODY, "store": False}, None, format=f.Responses,
        env={"FORGEBENCH_GATEWAY_AZURE_RESPONSES_API_VERSION": "v1"})
    add("openai_compatible_responses", RESPONSES, "local-model", {**RESPONSES_BODY, "store": False}, None, format=f.Responses)
    add("openai", INPUT_TOKENS, "gpt-4o-mini", RESPONSES_BODY, {"object": "response.input_tokens", "input_tokens": 11},
        accounting="none")
    add("openai", COMPACT, "gpt-5.4", {"model": ALIAS, "input": [{"role": "user", "content": "Say hello."}]}, {
        "id": "resp_up1", "object": "response.compaction", "created_at": 1700000000, "usage": f.Responses.USAGE,
        "output": [{"type": "message", "id": "msg_up1", "status": "completed", "role": "user",
                    "content": [{"type": "input_text", "text": "Say hello."}]},
                   {"type": "compaction", "id": "cmp_up1", "encrypted_content": "opaque-golden-window"}]})
    add("gemini", INTERACTIONS, "gemini-omni-flash-preview", RESPONSES_BODY, None, format=f.Interactions, accounting="none")

    text = {"model": ALIAS, "input": "hello world"}
    for family, model in (
        ("openai", "text-embedding-3-small"), ("mistral", "mistral-embed"), ("openrouter", "openai/text-embedding-3-small"),
        ("azure", "embed-prod"), ("voyage", "voyage-3.5"), ("deepinfra", "BAAI/bge-m3"),
        ("fireworks_ai", "nomic-ai/nomic-embed-text-v1.5"), ("jina_ai", "jina-embeddings-v3"),
        ("together_ai", "BAAI/bge-base-en-v1.5"), ("openai_compatible_embeddings", "local-embed"),
    ):
        add(family, EMBEDDINGS, model, text, _vectors(model))
    add("cohere", EMBEDDINGS, "embed-v4.0", text, {
        "id": "emb-up1", "embeddings": {"float": [[0.25, -0.5, 1]]}, "texts": ["hello world"],
        "meta": {"api_version": {"version": "2"}, "billed_units": {"input_tokens": 3}}})
    add("gemini", EMBEDDINGS, "gemini-embedding-001", text, {
        "embedding": {"values": [0.25, -0.5, 1]}, "usageMetadata": {"promptTokenCount": 3, "totalTokenCount": 3}})
    add("vertex", EMBEDDINGS, "text-embedding-005", text, {
        "predictions": [{"embeddings": {"values": [0.25, -0.5, 1], "statistics": {"token_count": 3.0, "truncated": False}}}]})

    query = {"model": ALIAS, "query": "greeting", "documents": ["hello", "goodbye"]}
    rows = [{"index": 0, "relevance_score": 0.98}, {"index": 1, "relevance_score": 0.02}]
    add("cohere", RERANK, "rerank-v3.5", query, {
        "id": "rr-up1", "results": rows, "meta": {"api_version": {"version": "2"}, "billed_units": {"search_units": 1}}},
        accounting="hooks")
    for family, model, field in (("voyage", "rerank-2.5", "data"), ("jina_ai", "jina-reranker-v2-base-multilingual", "results"),
                                 ("fireworks_ai", "qwen3-reranker-8b", "data")):
        add(family, RERANK, model, query, {"object": "list", "model": model, field: rows, "usage": {
            "total_tokens": 9, "prompt_tokens": 9}}, accounting="hooks")
    flags = {"hate": False, "violence": False}
    verdict = {"flagged": False, "categories": flags, "category_scores": {"hate": 0.001, "violence": 0.0002}}
    add("openai", MODERATIONS, "omni-moderation-latest", text, {
        "id": "modr-up1", "model": "omni-moderation-latest", "results": [verdict]}, accounting="hooks")
    add("mistral", MODERATIONS, "mistral-moderation-latest", text, {
        "id": "modr-up1", "model": "mistral-moderation-latest", "results": [{k: v for k, v in verdict.items() if k != "flagged"}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 0, "total_tokens": 3}}, accounting="hooks")
    image_url = "data:image/png;base64," + base64.b64encode(PNG).decode()
    add("mistral", OCR, "mistral-ocr-latest", {"model": ALIAS, "document": {"type": "image_url", "image_url": image_url}}, {
        "pages": [{"index": 0, "markdown": "# Hello", "images": [], "dimensions": {"dpi": 200, "height": 1, "width": 1}}],
        "model": "mistral-ocr-latest", "usage_info": {"pages_processed": 1, "doc_size_bytes": 70}}, accounting="hooks")

    for family, model in (("openai", "tts-1"), ("elevenlabs", "eleven_multilingual_v2")):
        add(family, SPEECH, model, {"model": ALIAS, "input": "Hello wörld", "voice": "alloy"}, b"ID3\x04\x00golden-audio\xff\xfb",
            reply_headers=[("content-type", "audio/mpeg")])
    upload = {"model": ALIAS, "file": ("hello.wav", WAV, "audio/wav")}
    spoken = {"text": "hello", "language": "en", "duration": 0.1}
    heard = {**spoken, "usage": {"type": "duration", "seconds": 1}}
    add("openai", TRANSCRIPTIONS, "whisper-1", upload, heard, multipart=True, accounting="hooks")
    add("groq", TRANSCRIPTIONS, "whisper-large-v3", upload, {"text": "hello", "x_groq": {"id": "req_up1"}}, multipart=True,
        accounting="hooks")
    add("mistral", TRANSCRIPTIONS, "voxtral-mini-latest", upload, {
        "model": "voxtral-mini-latest", "text": "hello", "language": "en", "segments": [],
        "usage": {"prompt_audio_seconds": 1, "prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}},
        multipart=True, accounting="hooks")
    add("deepgram", TRANSCRIPTIONS, "nova-3", upload, {
        "metadata": {"duration": 0.1}, "results": {"channels": [{"detected_language": "en", "alternatives": [
            {"transcript": "hello", "confidence": 0.99, "words": [{"word": "hello", "start": 0.0, "end": 0.1}]}]}]}},
        multipart=True, accounting="hooks")
    add("openai", TRANSLATIONS, "whisper-1", upload, {**heard, "language": "english", "task": "translate"}, multipart=True,
        accounting="hooks")
    pictures = {"created": 1700000000, "data": [{"b64_json": "aGVsbG8="}], "usage": {
        "input_tokens": 5, "output_tokens": 9, "total_tokens": 14, "input_tokens_details": {"text_tokens": 5, "image_tokens": 0}}}
    add("openai", IMAGES, "gpt-image-1", {"model": ALIAS, "prompt": "A red square"}, pictures, accounting="hooks")
    add("openai", EDITS, "gpt-image-1", {"model": ALIAS, "prompt": "Make it blue", "image": ("in.png", PNG, "image/png")},
        pictures, multipart=True, accounting="hooks")
    return {(r.family, r.path): r for r in routes}


ROUTES = build()
