"""Write random media calls and what the Python gateway does with them, one JSON object per line.

usage: oracle.py OUT SEED COUNT

It drives the real handlers with a fake `transport.send`, so everything from the raw client body to
the provider's bytes and back is Python's own.
"""

import asyncio
import base64
import json
import os
import random
import re
import struct
import sys

import httpx
from fastapi import HTTPException
from starlette.requests import Request

from forgebench_gateway import standalone_response
from forgebench_gateway.gateway_core.errors import GatewayError, standalone_error
from forgebench_gateway.providers import audio_upload, image_upload, native, transport
from forgebench_gateway.providers.request_json import strict_json

ops = {
    "image_generations": "/v1/images/generations", "image_edits": "/v1/images/edits", "speech": "/v1/audio/speech",
    "transcriptions": audio_upload.PATH, "translations": audio_upload.TRANSLATIONS,
}
PAIRS = [
    ("openai", "image_generations"), ("openai", "image_edits"), ("openai", "speech"), ("elevenlabs", "speech"),
    ("openai", "transcriptions"), ("groq", "transcriptions"), ("mistral", "transcriptions"),
    ("deepgram", "transcriptions"), ("openai", "translations"),
]
R = random.Random()
pick = R.choice


wild = True


def chance(p):
    """True with this probability, or a tenth of it for a request that should mostly pass."""
    return R.random() < (p if wild else p / 10)


# --- requests --------------------------------------------------------------------------------

TEXTS = [
    "hello", "", " ", "\x1f\x85", "a\0b", "Hello wörld 😀", "line\nbreak \"q\" \\ /", "\u2028", "x" * 129, "é" * 128,
    "-", "0", "true", "null",
]
IMAGE_MODELS = ["gpt-image-1", "gpt-image-1-mini", "gpt-image-1.5", "chatgpt-image-latest", "dall-e-2", "dall-e-3", "other", "gpt-image-", " "]
KEYS = ["k-1"] * 12 + ["", "a b", "ké", "k\x7f", " "]
ALIASES = ["alias"] * 12 + ["ünï code", "a" * 257, " ", "a\u200bb", "", "a\0", 'q"\\']
OPTIONS = {
    "background": ["auto", "transparent", "opaque", "red"], "moderation": ["auto", "low", "high"],
    "output_format": ["png", "jpeg", "webp", "gif"], "quality": ["auto", "low", "medium", "high", "standard", "hd", "x"],
    "size": ["auto", "1024x1024", "1536x1024", "1024x1536", "256x256", "512x512", "1792x1024", "1x1"],
    "response_format": ["url", "b64_json", "json"], "style": ["natural", "vivid", ""],
}
NUMBERS = ["0", "1", "2", "10", "11", "-1", "-0", "1.0", "1e0", "100", "101", "0.5", "4", "4.0", "4.5", "1e999".replace("999", "9"),
           "123456789012345678901234567890", "1.25", "1e-400", "0.10"]


class Raw(str):
    """JSON text that goes into the body as it is."""


def dumps(value):
    if isinstance(value, Raw):
        return str(value)
    if isinstance(value, dict):
        gap = pick(["", " ", "\n"])
        return "{" + ("," + gap).join(json.dumps(k, ensure_ascii=chance(.5)) + ":" + gap + dumps(v) for k, v in value.items()) + "}"
    if isinstance(value, list):
        return "[" + ",".join(map(dumps, value)) + "]"
    return json.dumps(value, ensure_ascii=chance(.5))


def odd():
    return pick([None, True, False, [], {}, "", "x", Raw(pick(NUMBERS)), ["a"], {"a": 1}])


def shuffled(value):
    items = list(value.items())
    if chance(.3):
        R.shuffle(items)
    return dict(items)


def images_body(alias, form):
    body = {"model": alias, "prompt": pick(TEXTS) if chance(.2) else "A red square"}
    for name, values in OPTIONS.items():
        if chance(.12 if form else .15):
            body[name] = pick(values[:-1]) if chance(.8) else values[-1]
    if chance(.3):
        body["n"] = pick(["1", "2", "007", "0", "11", "", "1234", "٣", "-1", "10"]) if form else Raw(pick(NUMBERS[:12]))
    if chance(.2):
        body["output_compression"] = pick(["0", "50", "100", "101", "x", ""]) if form else Raw(pick(NUMBERS))
        if chance(.7):
            body["output_format"] = pick(["jpeg", "webp"])
    if chance(.15):
        body["user"] = pick(TEXTS)
    if form and chance(.2):
        body["input_fidelity"] = pick(["low", "high", "mid", ""])
    if chance(.05):
        body["stream"] = "false" if form else pick([False, False, True, None, "x", 0])
    if chance(.04):
        body[pick(["unknown", "source", "partial_images"])] = "1"
    if not form and chance(.1):
        body[pick(list(body))] = odd()
    if chance(.04):
        body.pop(pick(list(body)))
    return shuffled(body)


VOICES = ["alloy", "Verse", " onyx ", "custom_ID-9", "bad/voice", "é", "", " ", "x" * 128, "x" * 129, "a" * 126 + "  ", "KAlloy"]


def speech_body(alias):
    body = {"model": alias, "input": pick(TEXTS) if chance(.5) else "Say it", "voice": pick(VOICES) if chance(.5) else "alloy"}
    if chance(.01):
        body["input"] = "é" * pick([39_999, 40_000, 40_001])
    if chance(.3):
        body["speed"] = Raw(pick(NUMBERS))
    if chance(.4):
        body["response_format"] = pick(["mp3", "pcm", "opus", "wav", "flac", "aac", "ogg", "MP3"])
    if chance(.05):
        body[pick(["instructions", "stream_format", "stream"])] = pick(["x", False, True, "sse"])
    if chance(.12):
        body[pick(list(body))] = odd()
    if chance(.04):
        body.pop(pick(list(body)))
    return shuffled(body)


def wav(seconds, rate=8000, claim=None):
    data = b"\x80" * int(seconds * rate)
    size = len(data) if claim is None else claim
    return (b"RIFF" + struct.pack("<I", (36 + size) & 0xFFFFFFFF) + b"WAVEfmt " + struct.pack("<IHHIIHH", 16, 1, 1, rate, rate, 1, 8)
            + b"data" + struct.pack("<I", size & 0xFFFFFFFF) + data)


def webm(ms, pad=0):
    def el(ident, body):
        return ident + bytes([0x40 | len(body) >> 8, len(body) & 255]) + body
    info = el(b"\x15\x49\xa9\x66", el(b"\x2a\xd7\xb1", b"\x0f\x42\x40") + el(b"\x44\x89", struct.pack(">f", ms)))
    return el(b"\x1aE\xdf\xa3", b"\x42\x86\x81\x01") + el(b"\x18\x53\x80\x67", info) + b"\0" * pad


def audio():
    kind = R.randrange(14) if wild else 13
    if kind < 5:
        data = wav(pick([0.01, 0.1, 0.0625, 1, 3]), pick([100, 1000, 8000]))
    elif kind == 5:
        data = wav(0.01, 100, claim=pick([0, 10, 60_000, 60_001, 59_999, 100_000, 2**32 - 1]))
    elif kind == 6:
        data = webm(pick([0.0, 120.0, 600_000.0, 600_001.0, 1e30, float("inf"), 5000.5]), pick([0, 100]))
    elif kind == 7:
        data = b"\xff\xfb\x90\x64" + b"\0" * 413 + (b"\xff\xfb\x90\x64" + b"\0" * 413) * R.randrange(5)
    elif kind == 8:
        data = pick([b"OggS", b"fLaC", b"ID3\x04", b"#!AMR\n", b"\0\0\0\x18ftypM4A ", b"\x1aE\xdf\xa3"]) + R.randbytes(R.randrange(200))
    elif kind == 9:
        data = pick([b"plain text", b"", b"\0", b"\xff\xe0", b"RIFF"])
    elif kind == 10:
        data = b"OggS" + b"\0" * pick([449_996, 450_000, 24_000_000 if chance(.002) else 1000])
    else:
        data = wav(0.2)
    if data and chance(.2):
        data = bytearray(data)
        for _ in range(R.randrange(1, 4)):
            data[R.randrange(min(len(data), 60))] = R.randrange(256)
        data = bytes(data)
    return data


NAMES = [
    "a.wav"] * 10 + ["a.mp3", "ä b.FLAC", "x.y.ogg", "a.txt", ".wav", "", "../a.wav", "a" * 249 + ".wav", "a" * 250 + ".wav",
    "é" * 126 + ".wav", "é" * 125 + ".wav", "a\t.wav", "Ⓐ.wav", "٣.webm", "a.wav ", "नमस्ते.m4a", "a.mpga", "e\u0301.wav", "一.mp4", "\u00ad.wav", "a"]
MIMES = ["audio/wav"] * 10 + [
    None, "", "AUDIO/X-WAV", "video/mp4", "video/ogg", "application/octet-stream", "audio/webm;codecs=opus", "audio/", "audio/a_b",
    "audio/" + "a" * 64, "audio/" + "a" * 65, "audio/é", "text/plain", " audio/wav", "audio/wav ;x", "audio/-a", "audio/_", "image/png"]


def audio_form(alias, op, family):
    fields = {"model": alias}
    if chance(.3):
        fields["language"] = pick(["en", "EN", "e", "eng", "engl", "", "en-US", "pt-BR-x1", "zh-Hant-TW-abcdefgh-abcdefgh-abcd", "zh-Hant-TW-abcdefgh-abcdefgh-abcde", "é1", "en-", "e1"])
    if chance(.25):
        fields["prompt"] = pick(TEXTS + ["é" * 4000, "é" * 4001])
    if chance(.4):
        fields["response_format"] = pick(["json", "verbose_json", "text", "srt", "", "JSON"])
    if chance(.3 if family == "mistral" else .03):
        fields["diarize"] = pick(["true", "false", "True", ""])
    if chance(.4 if family == "mistral" else .03):
        fields["timestamp_granularities"] = pick(["segment", "segment", "word", ""])
    if chance(.03):
        fields[pick(["unknown", "stream", "filename", "content_type"])] = "x"
    if chance(.03):
        fields.pop("model")
    parts = [(k, None, None, v.encode()) for k, v in fields.items()]
    parts.append(("file", pick(NAMES) if chance(.4) else "a.wav", pick(MIMES) if chance(.4) else "audio/wav", audio()))
    if chance(.03):
        parts.append(pick(parts))
    if chance(.02):
        parts.pop(R.randrange(len(parts)))
    if chance(.02):
        parts[-1] = ("model", "a.wav", None, b"x")
    return parts


PNG = b"\x89PNG\r\n\x1a\n" + b"\0" * 20
IMAGE_NAMES = [("a.png", "image/png")] * 8 + [
    ("a.jpg", "image/jpeg"), ("ä.JPEG", "image/jpeg"), ("a.webp", "image/webp"), ("a.png", "image/jpeg"), ("a.png", None),
    ("a.png", "IMAGE/PNG"), ("a.gif", "image/gif"), ("", "image/png"), ("a/b.png", "image/png"), (None, None)]


def image_form(alias):
    parts = [(k, None, None, v.encode()) for k, v in images_body(alias, True).items()]
    spelling = pick(["image", "image[]"])
    for _ in range(pick([1, 1, 1, 1, 2, 3, 0, 16, 17] if chance(.3) else [1, 1, 1, 2])):
        name, mime = pick(IMAGE_NAMES) if chance(.25) else ("a.png", "image/png")
        parts.append((pick(["image", "image[]"]) if chance(.02) else spelling, name, mime, b"" if chance(.02) else PNG + R.randbytes(3)))
    for _ in range(pick([0, 0, 0, 1, 1, 2] if chance(.4) else [0])):
        name, mime = pick(IMAGE_NAMES) if chance(.2) else ("m.png", "image/png")
        parts.append(("mask", name, mime, PNG))
    if chance(.05):
        parts.append(pick([("prompt", "a.png", "image/png", b"x"), ("other", "a.png", None, b"x"), ("n", None, None, b"1"), ("prompt", None, None, b"again")]))
    if chance(.3):
        R.shuffle(parts)
    return parts


def encode_form(parts):
    boundary = pick(["B", "----WebKitFormBoundary7MA4YWxk", "a b", "x" * 70])
    out = b"\r\n" if chance(.03) else b""
    for name, filename, mime, data in parts:
        out += b"--" + boundary.encode() + b'\r\nContent-Disposition: form-data; name="' + name.encode() + b'"'
        if filename is not None:
            out += b'; filename="' + filename.replace('"', '\\"').encode() + b'"'
        if mime is not None:
            out += b"\r\nContent-Type: " + mime.encode()
        out += b"\r\n\r\n" + data + b"\r\n"
    out += b"--" + boundary.encode() + b"--\r\n"
    kind = f'multipart/form-data; boundary="{boundary}"'
    if chance(.05):
        out = mutate(out)
    if chance(.03):
        kind = pick(["multipart/form-data", "application/json", "Multipart/Form-Data;boundary=B", "multipart/form-data; boundary=C", "multipart/form-data; charset=ascii; boundary=" + boundary, ""])
    return kind, out


def mutate(data):
    data = bytearray(data)
    for _ in range(R.randrange(1, 4)):
        at = R.randrange(len(data) + 1)
        how = R.randrange(4)
        if how == 0 and at < len(data):
            data[at] = R.randrange(256)
        elif how == 1:
            data[at:at] = R.randbytes(1)
        elif how == 2:
            del data[at:at + R.randrange(1, 20)]
        else:
            del data[at:]
    return bytes(data)


# --- replies ---------------------------------------------------------------------------------


def number():
    return Raw(pick(["0", "1", "2.5", "3", "0.1", "-1", "-0", "-0.0", "1e999", "1e3", "9007199254740993", "9007199254740992.0", "1" * 400, "1.10", "true", "null", '"1"'])) if chance(.3) else Raw(pick(["0", "1", "2.5", "4"]))


def usage():
    a, b = R.randrange(50), R.randrange(50)
    value = {"input_tokens": a, "output_tokens": b, "total_tokens": a + b}
    if chance(.5):
        value["input_tokens_details"] = {"text_tokens": a, "image_tokens": number() if chance(.3) else 0}
    if chance(.2):
        value["output_tokens_details"] = pick([None, {}, {"x": -1}, [], {"y": 2}])
    if chance(.3):
        value[pick(list(value))] = number()
    if chance(.1):
        value = odd()
    return value


def images_reply():
    item = {pick(["b64_json", "url"]): "aGVsbG8="}
    if chance(.1):
        item[pick(["b64_json", "url", "error", "revised_prompt"])] = pick(["", " ", None, "x"])
    body = {"created": 1700000000, "data": [item] * pick([1, 1, 2, 0]) if chance(.9) else odd()}
    if chance(.6):
        body["usage"] = usage()
    if chance(.2):
        body["model"] = pick(["m", None, {"a": [1]}])
    return body


def transcript_reply():
    body = {"text": pick(TEXTS), "language": pick(["en", None, "", " ", "x" * 65, 3]) if chance(.4) else "en", "duration": number(), "task": "transcribe"}
    if chance(.5):
        body["usage"] = pick([{"type": "duration", "seconds": number()}, {"prompt_audio_seconds": number(), "total_tokens": 3}, None, 3])
    if chance(.5):
        body["segments"] = [{"text": "a", "start": number(), "end": number(), "id": i} for i in range(R.randrange(3))]
        if chance(.1):
            body["segments"] = odd()
    if chance(.3):
        body["words"] = [{"word": "a", "start": 0, "end": 0.5}]
    return body


def deepgram_reply():
    def word():
        value = {"word": pick(TEXTS), "start": number(), "end": Raw("5") if chance(.7) else number(), "confidence": 0.9}
        if speakers:
            value["speaker"] = Raw(pick(["0", "1", "1", "1.0", "true", "-1", "2.5", "-0", '"a"', "null", "9007199254740993", "9007199254740992.0"])) if chance(.15) else R.randrange(3)
        if chance(.5):
            value["punctuated_word"] = pick(TEXTS + [None, 3]) if chance(.1) else "Word."
        if chance(.02):
            value.pop(pick(list(value)))
        return value
    speakers = chance(.6)
    alternative = {"transcript": "hello there", "confidence": 1, "words": [word() for _ in range(R.randrange(5))]}
    if chance(.2):
        alternative["paragraphs"] = pick([{"transcript": "\nSpeaker 0: hi\n", "paragraphs": []}, {"transcript": None}, None, []])
    if chance(.1):
        alternative.pop("words")
    channel = {"alternatives": [alternative]}
    if chance(.4):
        channel["detected_language"] = pick(["de", "", None, 0, Raw("0.0"), 1, [], ["x"], {}, False, True])
    body = {"metadata": {"duration": number()}, "results": {"channels": [channel]}}
    if chance(.03):
        body[pick(["error", "err_code"])] = None
    return body


def spoil(value):
    """Replace, drop or add something at a random place."""
    here = value
    while isinstance(here, (dict, list)) and here:
        key = pick(list(here)) if isinstance(here, dict) else R.randrange(len(here))
        if chance(.4) or not isinstance(here[key], (dict, list)) or not here[key]:
            how = R.randrange(3)
            if how == 0:
                here[key] = odd()
            elif how == 1:
                del here[key]
            elif isinstance(here, dict):
                here[pick(["error", "extra", "text"])] = odd()
            return
        here = here[key]


def reply(op, family):
    global wild
    wild = True
    status = 200 if chance(.95) else pick([201, 202, 206])
    if op == "speech":
        mimes = ["audio/mpeg", "audio/wav; rate=1", "application/octet-stream", "Audio/PCM", "application/json", "text/html", "", "audio/", " audio/ogg ", "audio/x-new",
                 "audio/x\"><script>", "audio/a b", "audio/mpeg, text/html", "audio/a/b", "audio/vnd.x+y"]
        headers = [["content-type", pick(mimes)] for _ in range(pick([1, 1, 1, 1, 1, 0, 2]))]
        return status, headers, pick([b"ID3 audio", b"\0", b"", b"{}"]) if chance(.3) else b"ID3 audio"
    body = {"deepgram": deepgram_reply}.get(family, images_reply if op.startswith("image") else transcript_reply)()
    if chance(.15):
        spoil(body)
    raw = dumps(body)
    if chance(.05) and raw.startswith("{") and len(raw) > 2:  # Repeat a member.
        raw = "{" + pick(['"text":1', '"data":[]', '"usage":{"a":1,"a":2}', '"language":"x"', '"results":{}', '"duration":1e999']) + "," + raw[1:]
    if chance(.03):
        raw = raw.replace('"en"', pick(["NaN", "Infinity", '"\\ud800"', '"\\ud83d\\ude00"']), 1)
    raw = raw.encode("utf-8", "surrogatepass")
    if chance(.05):
        raw = mutate(raw)
    if chance(.01):
        raw = pick([b"\xef\xbb\xbf" + raw, b"", b"[]", b"null", b"3", b"[" * 600 + b"]" * 600])
    return status, [["content-type", "application/json"]], raw


# --- running Python ----------------------------------------------------------------------------

send_state = {}


async def fake_send(url, *, headers, content, timeout, secrets=(), **_):
    status, reply_headers, body = send_state["reply"]
    send_state["sent"] = (url, headers, content)
    return httpx.Response(status, headers=reply_headers, content=body)


transport.send = fake_send


class Attempt:
    def observe(self):
        pass


def b64(data):
    return base64.b64encode(data).decode()


def odd_json(raw):
    """True for replies that json.loads takes and the native parser refuses by an exception."""
    def constant(_):
        raise ValueError
    try:
        value = json.loads(raw)
    except (ValueError, RecursionError):
        return False
    try:
        json.dumps(json.loads(raw.decode("utf-8"), parse_constant=constant), ensure_ascii=False).encode()
    except (ValueError, RecursionError):
        return True
    depth = level = 0
    for c in re.sub(rb'"(?:\\.|[^"\\])*"', b"", raw):
        level += (c in b"[{") - (c in b"]}")
        depth = max(depth, level)
    return depth > 512


async def run(case, raw):
    """One case through read_upload or the JSON parser, invoke and render."""
    async def receive():
        return {"type": "http.request", "body": raw, "more_body": False}

    path = ops[case["op"]]
    scope = {"type": "http", "method": "POST", "path": path, "query_string": b"",
             "headers": [(b"content-type", case["content_type"].encode("latin-1"))]}
    request = Request(scope, receive)
    os.environ["VOICE_MAX_UPLOAD_BYTES"] = str(case["max_bytes"])
    os.environ["VOICE_MAX_AUDIO_SECONDS"] = str(case["max_seconds"])
    try:
        if case["op"] == "image_edits":
            body = await image_upload.read_upload(request)
        elif case["op"] in ("transcriptions", "translations"):
            body = await audio_upload.read_upload(request)
        else:
            try:
                body = strict_json(raw)
            except (ValueError, RecursionError):
                raise HTTPException(400, "Expected JSON") from None
        if not isinstance(body, dict) or not isinstance(body.get("model"), str):
            raise HTTPException(400, "Expected a model")
    except HTTPException as exc:
        return {"upload": [exc.status_code, exc.detail]}
    out = {}
    target = native.Target(case["family"], case["model"], case["key"], timeout=5)

    async def admit(call):
        out["units"] = [call.unit, str(call.estimated_quantity)]
        out["call"] = [call.path == path, call.model, call.provider, call.upstream_model]

        async def finish(outcome):
            actual = outcome.actual_quantity
            exact = call.unit == "characters" and outcome.state == "complete" and actual == call.estimated_quantity
            out["outcome"] = [outcome.state, outcome.status, str(actual) if exact else None]
        return finish

    send_state.pop("sent", None)
    try:
        result = await native.invoke(target, path, body, {}, None, admit if case["metered"] else None)
        response = standalone_response.render(result, Attempt())
        out["reply"] = [response.status_code, response.headers["content-type"], b64(response.body)]
    except GatewayError as exc:
        content, headers = standalone_error(exc)
        out["error"] = [exc.status_code or 502, content["error"]["message"], headers]
    if "sent" in send_state:
        url, headers, content = send_state["sent"]
        boundary = re.search("boundary=([0-9a-f]{32})$", headers["content-type"])
        if boundary:
            content = content.replace(boundary[1].encode(), b"BOUNDARY")
            headers = {**headers, "content-type": "multipart/form-data; boundary=BOUNDARY"}
        out["sent"] = {"url": url, "headers": headers, "body": b64(content)}
    return out


def model_for(op, family):
    if op.startswith("image"):
        return pick(IMAGE_MODELS) if chance(.5) else "gpt-image-1"
    if op == "speech":
        return "tts-1" if family == "openai" else "eleven_multilingual_v2"
    if chance(.08):
        return pick(["m 1/é+&=~", "a" * 257, "m\u200b", "m\0", " "])
    return {"openai": pick(["whisper-1", "gpt-4o-transcribe"]), "groq": "whisper-large-v3", "mistral": "voxtral-mini-latest", "deepgram": "nova-3"}[family]


def new_case():
    global wild
    wild = R.random() < .4
    family, op = pick(PAIRS)
    alias = pick(ALIASES) if chance(.2) else "alias"
    case = {"family": family, "op": op, "model": model_for(op, family), "key": pick(KEYS) if chance(.1) else "k-1",
            "metered": R.random() < .8, "max_seconds": pick([600, 600, 600, 1, 0, 3600]) if wild else 600, "max_bytes": 26_214_400,
            "content_type": "application/json"}
    if op == "image_edits":
        case["content_type"], raw = encode_form(image_form(alias))
    elif op in ("transcriptions", "translations"):
        case["content_type"], raw = encode_form(audio_form(alias, op, family))
        if op == "translations" and R.random() < .9:
            case["model"] = "whisper-1"
        if chance(.03):
            case["max_bytes"] = len(raw) + pick([-1, 0, 1])
    else:
        raw = dumps(speech_body(alias) if op == "speech" else images_body(alias, False)).encode()
    return case, raw


def large_cases():
    """Files around the limits. The marker stands for that many bytes, so the file of cases stays small."""
    def case(op, model, parts, **more):
        kind, raw = "multipart/form-data; boundary=B", b""
        for name, filename, mime, data in parts:
            raw += b"--B\r\nContent-Disposition: form-data; name=" + name.encode()
            raw += b"" if filename is None else f"; filename={filename}\r\nContent-Type: {mime}".encode()
            raw += b"\r\n\r\n" + data + b"\r\n"
        return {"family": "openai", "op": op, "model": model, "key": "k-1", "metered": False, "max_seconds": 600,
                "max_bytes": 26_214_400, "content_type": kind, **more}, raw + b"--B--\r\n"
    base = [("model", None, None, b"alias"), ("prompt", None, None, b"x")]
    mb = 1 << 20
    for model, size in [("dall-e-2", 4 * mb - 1), ("dall-e-2", 4 * mb), ("gpt-image-1", 50 * mb - 1), ("gpt-image-1", 50 * mb), ("gpt-image-1", 64 * mb)]:
        yield *case("image_edits", model, base + [("image", "a.png", "image/png", b"@PAD@")]), size
    for size in (4 * mb - 1, 4 * mb):
        yield *case("image_edits", "gpt-image-1", base + [("mask", "a.png", "image/png", b"@PAD@"), ("image", "a.png", "image/png", b"x")]), size
    for size in (mb, mb + 1):
        yield *case("image_edits", "gpt-image-1", base + [("user", None, None, b"@PAD@"), ("image", "a.png", "image/png", b"x")]), size
    for size in (25 * mb, 25 * mb + 1):
        for op in ("transcriptions", "translations"):
            for limit in (26_214_400, 30_000_000):
                yield *case(op, "whisper-1", [base[0], ("file", "a.wav", "audio/wav", b"@PAD@")], max_bytes=limit), size
    for size in (23_999_996, 24_000_000):  # 600 s at the densest lossy rate.
        yield *case("transcriptions", "whisper-1", [base[0], ("file", "a.ogg", "audio/ogg", b"OggS@PAD@")], metered=True), size


async def main(path, seed, count):
    R.seed(seed)
    with open(path, "w") as out:
        async def one(case, raw, pad=0):
            send_state["reply"] = status, headers, body = reply(case["op"], case["family"])
            result = await run(case, raw.replace(b"@PAD@", b"x" * pad))
            if pad and "sent" in result:
                result["sent"]["body"] = b64(base64.b64decode(result["sent"]["body"]).replace(b"x" * pad, b"@PAD@"))
            case.update(body=b64(raw), pad=pad, provider=[status, headers, b64(body)], odd_reply=odd_json(body), python=result)
            out.write(json.dumps(case) + "\n")
        for case, raw, pad in large_cases():
            await one(case, raw, pad)
        for _ in range(count):
            await one(*new_case())


asyncio.run(main(sys.argv[1], int(sys.argv[2]), int(sys.argv[3])))
