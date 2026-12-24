"""Run authenticated buffered and streaming Chat requests entirely in memory."""

import asyncio
import json
import os
from collections.abc import AsyncIterator, Callable

import httpx

SETTINGS = {
    "FORGEBENCH_GATEWAY_MODELS": '{"chat":"openai/gpt-4o-mini"}',
    "FORGEBENCH_GATEWAY_TOKEN": "offline-only-gateway-token",
    "OPENAI_API_KEY": "offline-only-provider-placeholder",
}
USAGE = {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7}


def reply(request: httpx.Request) -> httpx.Response:
    """Answer one OpenAI Chat Completions request as the provider would."""
    if request.headers.get("authorization") != f"Bearer {SETTINGS['OPENAI_API_KEY']}":
        return httpx.Response(401, json={"error": {"message": "Expected the provider key"}})
    body = json.loads(request.content)
    text = f"Echo from {body['model']}: {body['messages'][-1]['content']}"
    base = {"id": "chatcmpl-synthetic", "created": 0, "model": body["model"]}
    if not body.get("stream"):
        message = {"role": "assistant", "content": text}
        return httpx.Response(200, json={
            **base, "object": "chat.completion", "usage": USAGE,
            "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
        })
    base["object"] = "chat.completion.chunk"
    chunks = [
        {**base, "choices": [{"index": 0, "delta": {"content": part}, "finish_reason": None}]}
        for part in (text[:5], text[5:])
    ]
    chunks.append({**base, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
    chunks.append({**base, "choices": [], "usage": USAGE})
    return httpx.Response(200, headers={"content-type": "text/event-stream"}, content=sse(chunks))


async def sse(chunks: list[dict]) -> AsyncIterator[bytes]:
    for chunk in chunks:
        yield f"data: {json.dumps(chunk)}\n\n".encode()
    yield b"data: [DONE]\n\n"


async def main(*, mock_provider: Callable[[httpx.Request], httpx.Response] = reply) -> None:
    from .standalone import create_app

    chat = {"model": "chat", "messages": [{"role": "user", "content": "Say hello."}]}
    app = create_app(environ=SETTINGS, mock_provider=mock_provider)
    async with app.router.lifespan_context(app), httpx.AsyncClient(
        transport=httpx.ASGITransport(app=app), base_url="http://gateway",
    ) as client:
        denied = await client.post("/v1/chat/completions", json=chat)
        if denied.status_code != 401:
            raise RuntimeError("Expected a 401 for an unauthenticated request")
        print("Without a token", denied.status_code)

        client.headers["authorization"] = f"Bearer {SETTINGS['FORGEBENCH_GATEWAY_TOKEN']}"
        response = await client.post("/v1/chat/completions", json=chat)
        response.raise_for_status()
        buffered = response.json()["choices"][0]["message"]["content"]
        print("Buffered reply", buffered)

        text = ""
        done = False
        async with client.stream("POST", "/v1/chat/completions", json={**chat, "stream": True}) as stream:
            stream.raise_for_status()
            async for line in stream.aiter_lines():
                if line == "data: [DONE]":
                    done = True
                    break
                if line.startswith("data: "):
                    for choice in json.loads(line[6:])["choices"]:
                        text += choice["delta"].get("content") or ""
        if not done or not text or text != buffered:
            raise RuntimeError("Expected a complete stream matching the buffered reply")
        print("Streamed reply", text)


if __name__ == "__main__":
    # This process runs only the demo, so drop the caller's settings and keys.
    os.environ.clear()
    asyncio.run(main())
