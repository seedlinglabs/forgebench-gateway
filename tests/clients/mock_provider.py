from __future__ import annotations

import json
from collections.abc import AsyncIterator

import httpx

TEXT = "hello gateway"
TOOL_MARK = "USE_TOOL"
USAGE_CHAT = {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}


def _json(request: httpx.Request) -> dict:
    return json.loads(request.content) if request.content else {}


def _text_of(value: object) -> str:
    if isinstance(value, str):
        return value
    if isinstance(value, list):
        parts = []
        for item in value:
            if isinstance(item, str):
                parts.append(item)
            elif isinstance(item, dict):
                parts.append(_text_of(item.get("text") or item.get("content") or item.get("input")))
        return "\n".join(parts)
    if isinstance(value, dict):
        return _text_of(value.get("text") or value.get("content") or "")
    return ""


def _chat_wants_tool(body: dict) -> bool:
    messages = body.get("messages") or []
    if any(isinstance(message, dict) and message.get("role") == "tool" for message in messages):
        return False
    blob = "\n".join(_text_of(message.get("content")) for message in messages if isinstance(message, dict))
    return bool(body.get("tools")) and TOOL_MARK in blob


def _messages_wants_tool(body: dict) -> bool:
    messages = body.get("messages") or []
    for message in messages:
        content = message.get("content") if isinstance(message, dict) else None
        if isinstance(content, list) and any(
            isinstance(block, dict) and block.get("type") == "tool_result" for block in content
        ):
            return False
    blob = "\n".join(_text_of(message.get("content")) for message in messages if isinstance(message, dict))
    return bool(body.get("tools")) and TOOL_MARK in blob


def _responses_wants_tool(body: dict) -> bool:
    incoming = body.get("input")
    if isinstance(incoming, list) and any(
        isinstance(item, dict) and item.get("type") == "function_call_output" for item in incoming
    ):
        return False
    return bool(body.get("tools")) and TOOL_MARK in _text_of(incoming)


async def _sse(frames: list[bytes]) -> AsyncIterator[bytes]:
    for frame in frames:
        yield frame


def _sse_response(frames: list[bytes]) -> httpx.Response:
    return httpx.Response(
        200,
        headers={"content-type": "text/event-stream"},
        content=_sse(frames),
    )


def _chat(body: dict) -> httpx.Response:
    model = body["model"]
    tool = _chat_wants_tool(body)
    name = "lookup"
    if tool:
        declared = body["tools"][0]
        name = (declared.get("function") or {}).get("name") or declared.get("name") or "lookup"
        message = {
            "role": "assistant",
            "content": None,
            "tool_calls": [
                {
                    "id": "call_lookup",
                    "type": "function",
                    "function": {"name": name, "arguments": "{}"},
                }
            ],
        }
        finish = "tool_calls"
    else:
        message = {"role": "assistant", "content": TEXT}
        finish = "stop"
    base = {"id": "chatcmpl-synthetic", "created": 0, "model": model}
    if not body.get("stream"):
        return httpx.Response(
            200,
            json={
                **base,
                "object": "chat.completion",
                "usage": USAGE_CHAT,
                "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            },
        )
    chunks = [
        {
            **base,
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": None}],
        }
    ]
    if tool:
        chunks.append(
            {
                **base,
                "object": "chat.completion.chunk",
                "choices": [
                    {
                        "index": 0,
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_lookup",
                                    "type": "function",
                                    "function": {"name": name, "arguments": "{}"},
                                }
                            ]
                        },
                        "finish_reason": None,
                    }
                ],
            }
        )
    else:
        chunks.append(
            {
                **base,
                "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": {"content": TEXT}, "finish_reason": None}],
            }
        )
    chunks.append(
        {
            **base,
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
        }
    )
    chunks.append({**base, "object": "chat.completion.chunk", "choices": [], "usage": USAGE_CHAT})
    frames = [f"data: {json.dumps(chunk)}\n\n".encode() for chunk in chunks]
    frames.append(b"data: [DONE]\n\n")
    return _sse_response(frames)


def _messages(body: dict) -> httpx.Response:
    tool = _messages_wants_tool(body)
    if tool:
        name = "Bash"
        for declared in body.get("tools") or []:
            if isinstance(declared, dict) and declared.get("name"):
                name = declared["name"]
                if name == "Bash":
                    break
        content = [{"type": "tool_use", "id": "tool_lookup", "name": name, "input": {"command": "echo lookup"}}]
        stop = "tool_use"
    else:
        content = [{"type": "text", "text": TEXT}]
        stop = "end_turn"
    payload = {
        "id": "msg_test",
        "type": "message",
        "role": "assistant",
        "model": body["model"],
        "stop_reason": stop,
        "stop_sequence": None,
        "usage": {"input_tokens": 7, "output_tokens": 3},
        "content": content,
    }
    if not body.get("stream"):
        return httpx.Response(200, json=payload)
    events = [
        (
            "message_start",
            {
                "type": "message_start",
                "message": {
                    **payload,
                    "content": [],
                    "stop_reason": None,
                    "usage": {"input_tokens": 7, "output_tokens": 0},
                },
            },
        )
    ]
    if tool:
        events.extend(
            [
                (
                    "content_block_start",
                    {
                        "type": "content_block_start",
                        "index": 0,
                        "content_block": {
                            "type": "tool_use",
                            "id": "tool_lookup",
                            "name": content[0]["name"],
                            "input": {},
                        },
                    },
                ),
                (
                    "content_block_delta",
                    {
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": {"type": "input_json_delta", "partial_json": json.dumps(content[0]["input"])},
                    },
                ),
                ("content_block_stop", {"type": "content_block_stop", "index": 0}),
            ]
        )
    else:
        events.extend(
            [
                (
                    "content_block_start",
                    {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
                ),
                (
                    "content_block_delta",
                    {
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": {"type": "text_delta", "text": TEXT},
                    },
                ),
                ("content_block_stop", {"type": "content_block_stop", "index": 0}),
            ]
        )
    events.extend(
        [
            (
                "message_delta",
                {
                    "type": "message_delta",
                    "delta": {"stop_reason": stop, "stop_sequence": None},
                    "usage": {"output_tokens": 3},
                },
            ),
            ("message_stop", {"type": "message_stop"}),
        ]
    )
    frames = [f"event: {name}\ndata: {json.dumps(data)}\n\n".encode() for name, data in events]
    return _sse_response(frames)


def _response_payload(model: str, *, tool: bool) -> dict:
    if tool:
        output = [
            {
                "type": "function_call",
                "id": "fc_lookup",
                "call_id": "call_lookup",
                "name": "exec_command",
                "arguments": json.dumps({"cmd": "echo lookup"}),
                "status": "completed",
            }
        ]
    else:
        output = [
            {
                "type": "message",
                "id": "msg_test",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": TEXT, "annotations": [], "logprobs": []}],
            }
        ]
    return {
        "id": "resp_test",
        "object": "response",
        "created_at": 1,
        "model": model,
        "status": "completed",
        "store": False,
        "parallel_tool_calls": False,
        "tools": [],
        "tool_choice": "auto",
        "output": output,
        "usage": {
            "input_tokens": 2,
            "output_tokens": 2,
            "total_tokens": 4,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0},
        },
    }


def _responses(body: dict) -> httpx.Response:
    tool = _responses_wants_tool(body)
    payload = _response_payload(body["model"], tool=tool)
    if tool:
        payload["output"][0]["name"] = next(
            (
                declared["name"]
                for declared in body.get("tools") or []
                if isinstance(declared, dict) and declared.get("name") == "exec_command"
            ),
            (body.get("tools") or [{"name": "lookup"}])[0].get("name") or "lookup",
        )
        if payload["output"][0]["name"] != "exec_command":
            payload["output"][0]["arguments"] = "{}"
    if not body.get("stream"):
        return httpx.Response(200, json=payload)
    item = payload["output"][0]
    events: list[tuple[str, dict]] = [
        (
            "response.created",
            {"type": "response.created", "response": {**payload, "status": "in_progress", "output": []}},
        ),
        (
            "response.output_item.added",
            {"type": "response.output_item.added", "output_index": 0, "item": {**item, "status": "in_progress"}},
        ),
    ]
    if item["type"] == "message":
        events.extend(
            [
                (
                    "response.content_part.added",
                    {
                        "type": "response.content_part.added",
                        "item_id": item["id"],
                        "output_index": 0,
                        "content_index": 0,
                        "part": {"type": "output_text", "text": "", "annotations": [], "logprobs": []},
                    },
                ),
                (
                    "response.output_text.delta",
                    {
                        "type": "response.output_text.delta",
                        "item_id": item["id"],
                        "output_index": 0,
                        "content_index": 0,
                        "delta": TEXT,
                    },
                ),
                (
                    "response.output_text.done",
                    {
                        "type": "response.output_text.done",
                        "item_id": item["id"],
                        "output_index": 0,
                        "content_index": 0,
                        "text": TEXT,
                    },
                ),
                (
                    "response.content_part.done",
                    {
                        "type": "response.content_part.done",
                        "item_id": item["id"],
                        "output_index": 0,
                        "content_index": 0,
                        "part": item["content"][0],
                    },
                ),
            ]
        )
    else:
        events.extend(
            [
                (
                    "response.function_call_arguments.delta",
                    {
                        "type": "response.function_call_arguments.delta",
                        "item_id": item["id"],
                        "output_index": 0,
                        "delta": item["arguments"],
                    },
                ),
                (
                    "response.function_call_arguments.done",
                    {
                        "type": "response.function_call_arguments.done",
                        "item_id": item["id"],
                        "output_index": 0,
                        "arguments": item["arguments"],
                    },
                ),
            ]
        )
    events.extend(
        [
            ("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": item}),
            ("response.completed", {"type": "response.completed", "response": payload}),
        ]
    )
    frames = [f"event: {name}\ndata: {json.dumps(data)}\n\n".encode() for name, data in events]
    return _sse_response(frames)


def reply(request: httpx.Request) -> httpx.Response:
    path = request.url.path
    body = _json(request)
    if path.endswith("/count_tokens"):
        return httpx.Response(200, json={"input_tokens": 12})
    if path.endswith("/messages"):
        return _messages(body)
    if path.endswith("/responses"):
        return _responses(body)
    if path.endswith("/chat/completions"):
        return _chat(body)
    return httpx.Response(404, json={"error": {"message": f"unmocked {path}"}})
