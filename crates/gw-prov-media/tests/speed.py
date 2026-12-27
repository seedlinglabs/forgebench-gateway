"""The calls of examples/speed.rs in Python: from the client's body to the provider's, and back."""

import asyncio
import json
import time

import httpx
from starlette.requests import Request

from forgebench_gateway import standalone_response
from forgebench_gateway.providers import audio_upload, image_upload, native, transport
from forgebench_gateway.providers.request_json import request_decoder

REPLY = None


async def send(url, **_):
    return REPLY


async def admit(call):
    async def finish(outcome):
        pass
    return finish


class Attempt:
    def observe(self):
        pass


async def measure(name, size, model, path, kind, raw, reply):
    global REPLY
    target = native.Target("openai", model, "k", timeout=5)
    decode = request_decoder(require_encodable=True)

    async def receive():
        return {"type": "http.request", "body": raw, "more_body": False}

    start, rounds = time.perf_counter(), 0
    while time.perf_counter() - start < 1:
        REPLY = httpx.Response(200, headers={"content-type": "audio/mpeg" if path.endswith("speech") else "application/json"}, content=reply)
        request = Request({"type": "http", "method": "POST", "path": path, "query_string": b"", "headers": [(b"content-type", kind.encode())]}, receive)
        if path == "/v1/images/edits":
            body = await image_upload.read_upload(request)
        elif path == audio_upload.PATH:
            body = await audio_upload.read_upload(request)
        else:
            body = decode(raw)
        result = await native.invoke(target, path, body, {}, None, admit)
        standalone_response.render(result, Attempt())
        rounds += 1
    print(f"{name} {size}: {(time.perf_counter() - start) * 1e6 / rounds:.1f} us")


async def main():
    transport.send = send
    small = json.dumps({"created": 1, "data": [{"b64_json": "aGVs"}]}).encode()
    for size in (66_000, 1_000_000):
        wav = b"RIFF" + (size + 36).to_bytes(4, "little") + b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\xbb\0\0\0\x77\x01\0\x02\0\x10\0data" + size.to_bytes(4, "little") + b"\x01" * size

        def form(name, file):
            return (b"--B\r\nContent-Disposition: form-data; name=model\r\n\r\nalias\r\n--B\r\nContent-Disposition: form-data; name=prompt\r\n\r\nhi\r\n"
                    b"--B\r\nContent-Disposition: form-data; name=" + name + b"; filename=" + file + b"\r\n\r\n" + wav + b"\r\n--B--\r\n")
        kind = "multipart/form-data; boundary=B"
        await measure("transcription request", size, "whisper-1", audio_upload.PATH, kind, form(b"file", b"a.wav\r\nContent-Type: audio/wav"), b'{"text":"a"}')
        await measure("image edit request", size, "gpt-image-1", "/v1/images/edits", kind, form(b"image", b"a.png\r\nContent-Type: image/png"), small)
        body = json.dumps({"model": "alias", "prompt": "word " * (size // 5)}).encode()
        await measure("image generation request", size, "gpt-image-1", "/v1/images/generations", "application/json", body, small)
        reply = json.dumps({"created": 1, "data": [{"b64_json": "aGVs" * (size // 4)}], "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}}).encode()
        await measure("request and image reply", size, "gpt-image-1", "/v1/images/generations", "application/json", b'{"model":"alias","prompt":"x"}', reply)
    body = json.dumps({"model": "alias", "voice": "alloy", "input": "word " * 7_999}).encode()
    await measure("speech request", len(body), "tts-1", "/v1/audio/speech", "application/json", body, b"x")


asyncio.run(main())
