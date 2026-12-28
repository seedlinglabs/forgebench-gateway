"""Every golden case, in stages. Each stage yields Case objects with unique IDs.

minimal    one buffered and one streamed call for each pair
fields     each allowed field alone, with ordinary and edge values
history    conversations: tools, images, replayed SDK objects
pairs      two fields at once, chosen by a fixed random source
replies    provider answers: every status, odd bodies, lost connections
endings    every streaming format with every ending
models     each model that Python knows by name
refusals   what the gateway rejects before any provider is involved
bridges    Google v1beta and Messages requests that are served through Chat
policies   settings that change one request: tool rules, pools, replicas, limits, headers
hosted     inputs collected from the hosted product's tests (hosted_inputs.json)
"""

import base64
import json
import random
from itertools import combinations
from pathlib import Path

import formats
import routes
from formats import JSON, SSE, TOOL, dumps, sse
from recorder import CLIENT_KEY, TOKEN, Case, Reply
from routes import (
    ALIAS, CHAT, COMPACT, COUNT, EDITS, EMBEDDINGS, IMAGES, INPUT_TOKENS, INTERACTIONS, MESSAGES, MODERATIONS, OCR, PNG,
    RERANK, RESPONSES, ROUTES, SPEECH, STREAMING, TRANSCRIPTIONS, TRANSLATIONS, USER, WAV,
)

SEED = 20261228
SCHEMA = {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"], "additionalProperties": False}
FUNCTION = {"type": "function", "function": {"name": TOOL, "description": "Weather by city", "parameters": SCHEMA}}
CLOCK = {"type": "function", "function": {"name": "clock"}}


def function(parameters, **extra):
    return {"type": "function", "function": {"name": TOOL, "parameters": parameters, **extra}}


def minimal():
    for (_, path), route in ROUTES.items():
        yield route.case("buffered/minimal")
        if path in STREAMING:
            yield route.case("stream/clean", stream=True)
        else:
            fields = {"stream": "true"} if route.multipart else {"stream": True}
            yield route.case("stream/refused", note="This route cannot stream.", **fields)


# --- fields ---------------------------------------------------------------------------------------

NESTED_SCHEMA = {"type": "object", "$defs": {"unit": {"type": "string", "enum": ["c", "f"]}}, "properties": {
    "unit": {"$ref": "#/$defs/unit"}, "tags": {"type": "array", "items": {"type": "string", "pattern": "^[a-z]+$"}},
    "when": {"anyOf": [{"type": "string", "format": "date-time"}, {"type": "null"}]}, "count": {"type": ["integer", "null"]},
    "broken": {"type": "string", "pattern": "([a-z"}}, "required": ["unit"]}

CHAT_FIELDS = {
    "temperature": {"temperature": 0.7}, "temperature-zero": {"temperature": 0}, "temperature-one": {"temperature": 1},
    "temperature-float-one": {"temperature": 1.0}, "temperature-two": {"temperature": 2}, "temperature-high": {"temperature": 2.5},
    "temperature-bool": {"temperature": True}, "temperature-string": {"temperature": "0.5"}, "temperature-null": {"temperature": None},
    "top-p": {"top_p": 0.9}, "top-p-one": {"top_p": 1}, "top-k": {"top_k": 40},
    "n-one": {"n": 1}, "n-two": {"n": 2}, "n-zero": {"n": 0}, "n-float": {"n": 1.0},
    "stop-string": {"stop": "END"}, "stop-list": {"stop": ["END", "STOP"]}, "stop-five": {"stop": ["1", "2", "3", "4", "5"]},
    "stop-empty": {"stop": []}, "stop-blank": {"stop": " "}, "stop-null": {"stop": None},
    "max-tokens": {"max_tokens": 64}, "max-tokens-zero": {"max_tokens": 0}, "max-tokens-null": {"max_tokens": None},
    "max-tokens-string": {"max_tokens": "64"}, "max-completion-tokens": {"max_completion_tokens": 64},
    "both-limits": {"max_tokens": 64, "max_completion_tokens": 32}, "max-output-tokens": {"max_output_tokens": 64},
    "presence-penalty": {"presence_penalty": 0.5}, "frequency-penalty": {"frequency_penalty": -0.5},
    "logit-bias": {"logit_bias": {"50256": -100}}, "logprobs": {"logprobs": True}, "top-logprobs": {"logprobs": True, "top_logprobs": 3},
    "seed": {"seed": 42}, "seed-negative": {"seed": -1}, "seed-float": {"seed": 1.5},
    "user": {"user": "end-user-1"}, "metadata": {"metadata": {"team": "a"}}, "metadata-empty": {"metadata": {}},
    "store-false": {"store": False}, "store-true": {"store": True}, "service-tier-default": {"service_tier": "default"},
    "service-tier-flex": {"service_tier": "flex"}, "prompt-cache-key": {"prompt_cache_key": "k1"},
    "prompt-cache-retention": {"prompt_cache_retention": "24h"}, "safety-identifier": {"safety_identifier": "s1"},
    "verbosity-low": {"verbosity": "low"}, "verbosity-medium": {"verbosity": "medium"},
    "effort-none": {"reasoning_effort": "none"}, "effort-minimal": {"reasoning_effort": "minimal"},
    "effort-low": {"reasoning_effort": "low"}, "effort-medium": {"reasoning_effort": "medium"},
    "effort-high": {"reasoning_effort": "high"}, "effort-xhigh": {"reasoning_effort": "xhigh"},
    "effort-max": {"reasoning_effort": "max"}, "effort-object": {"reasoning_effort": {"effort": "high"}},
    "modalities-text": {"modalities": ["text"]}, "modalities-audio": {"modalities": ["text", "audio"], "audio": {"voice": "alloy", "format": "wav"}},
    "web-search": {"web_search_options": {"search_context_size": "low"}}, "prediction": {"prediction": {"type": "content", "content": "x"}},
    "functions": {"functions": [{"name": "f"}], "function_call": "auto"}, "thinking": {"thinking": {"type": "enabled", "budget_tokens": 1024}},
    "format-text": {"response_format": {"type": "text"}}, "format-json": {"response_format": {"type": "json_object"}},
    "format-schema": {"response_format": {"type": "json_schema", "json_schema": {"name": "place", "schema": SCHEMA}}},
    "format-schema-strict": {"response_format": {"type": "json_schema", "json_schema": {"name": "place", "strict": True, "schema": SCHEMA}}},
    "format-schema-open": {"response_format": {"type": "json_schema", "json_schema": {"name": "place", "schema": {"type": "object"}}}},
    "format-unknown": {"response_format": {"type": "xml"}}, "format-null": {"response_format": None},
    "stream-false": {"stream": False}, "stream-null": {"stream": None}, "stream-string": {"stream": "true"},
    "stream-options-unstreamed": {"stream_options": {"include_usage": True}},
    "tools": {"tools": [FUNCTION]}, "tools-two": {"tools": [FUNCTION, CLOCK]}, "tools-empty": {"tools": []}, "tools-null": {"tools": None},
    "tools-repeated": {"tools": [FUNCTION, FUNCTION]}, "tools-custom": {"tools": [{"type": "custom", "custom": {"name": "x"}}]},
    "tools-strict": {"tools": [function(SCHEMA, strict=True)]}, "tools-strict-false": {"tools": [function(SCHEMA, strict=False)]},
    "tools-no-parameters": {"tools": [CLOCK]}, "tools-empty-parameters": {"tools": [function({})]},
    "tools-nested-schema": {"tools": [function(NESTED_SCHEMA)]},
    "tools-combinator": {"tools": [function({"type": "object", "anyOf": [{"required": ["a"]}, {"required": ["b"]}]})]},
    "tools-array-root": {"tools": [function({"type": "array", "items": {"type": "string"}})]},
    "tools-cache-control": {"tools": [{**FUNCTION, "cache_control": {"type": "ephemeral"}}]},
    "tools-bad-name": {"tools": [{"type": "function", "function": {"name": "has space"}}]},
    "tools-unicode": {"tools": [function({"type": "object", "properties": {"größe": {"type": "number", "description": "\U0001f4cf"}}})]},
    "tool-choice-auto": {"tools": [FUNCTION], "tool_choice": "auto"}, "tool-choice-none": {"tools": [FUNCTION], "tool_choice": "none"},
    "tool-choice-required": {"tools": [FUNCTION], "tool_choice": "required"},
    "tool-choice-named": {"tools": [FUNCTION], "tool_choice": {"type": "function", "function": {"name": TOOL}}},
    "tool-choice-undeclared": {"tools": [FUNCTION], "tool_choice": {"type": "function", "function": {"name": "other"}}},
    "tool-choice-alone": {"tool_choice": "auto"}, "tool-choice-required-alone": {"tool_choice": "required"},
    "parallel-true": {"tools": [FUNCTION], "parallel_tool_calls": True}, "parallel-false": {"tools": [FUNCTION], "parallel_tool_calls": False},
    "parallel-false-two": {"tools": [FUNCTION, CLOCK], "parallel_tool_calls": False}, "parallel-alone": {"parallel_tool_calls": True},
    "source": {"source": "app"}, "trace-id": {"trace_id": "t1"}, "source-number": {"source": 1}, "unknown": {"golden_unknown": 1},
}

STREAM_FIELDS = {
    "usage-true": {"stream_options": {"include_usage": True}}, "usage-false": {"stream_options": {"include_usage": False}},
    "options-empty": {"stream_options": {}}, "options-null": {"stream_options": None}, "options-list": {"stream_options": []},
    "obfuscation": {"stream_options": {"include_obfuscation": False}}, "options-unknown": {"stream_options": {"x": True}},
    "usage-string": {"stream_options": {"include_usage": "yes"}},
}

MESSAGE_TOOL = {"name": TOOL, "description": "Weather", "input_schema": SCHEMA}
MESSAGES_FIELDS = {
    "no-limit": {"max_tokens": None}, "temperature": {"temperature": 0.5}, "temperature-high": {"temperature": 1.5}, "top-p": {"top_p": 0.9},
    "top-k": {"top_k": 40}, "stop-sequences": {"stop_sequences": ["END"]}, "metadata": {"metadata": {"user_id": "u1"}},
    "system": {"system": "Be brief."}, "system-blocks": {"system": [{"type": "text", "text": "Be brief.", "cache_control": {"type": "ephemeral"}}]},
    "system-one-hour": {"system": [{"type": "text", "text": "Be brief.", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]},
    "cache-control": {"cache_control": {"type": "ephemeral"}}, "tools": {"tools": [MESSAGE_TOOL]}, "tools-empty": {"tools": []},
    "tools-cached": {"tools": [{**MESSAGE_TOOL, "cache_control": {"type": "ephemeral"}}]}, "tools-strict": {"tools": [{**MESSAGE_TOOL, "strict": True}]},
    "tool-choice-any": {"tools": [MESSAGE_TOOL], "tool_choice": {"type": "any"}},
    "tool-choice-named": {"tools": [MESSAGE_TOOL], "tool_choice": {"type": "tool", "name": TOOL, "disable_parallel_tool_use": True}},
    "server-tool": {"tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 2}]},
    "search-tool": {"tools": [MESSAGE_TOOL, {"type": "tool_search_tool_regex_20251119", "name": "tool_search_tool_regex"}]},
    "advisor-tool": {"tools": [{"type": "advisor_20260301", "name": "advisor", "model": "claude-opus-5"}]},
    "computer-tool": {"tools": [{"type": "bash_20250124", "name": "bash"}]},
    "thinking": {"max_tokens": 2048, "thinking": {"type": "enabled", "budget_tokens": 1024}}, "thinking-adaptive": {"thinking": {"type": "adaptive"}},
    "thinking-disabled": {"thinking": {"type": "disabled"}}, "output-config-effort": {"output_config": {"effort": "low"}},
    "output-config-format": {"output_config": {"format": {"type": "json_schema", "schema": SCHEMA}}},
    "output-format": {"output_format": {"type": "json_schema", "schema": SCHEMA}},
    "context-management": {"context_management": {"edits": [{"type": "clear_tool_uses_20250919"}]}},
    "context-compact": {"context_management": {"edits": [{"type": "compact_20260112"}, {"type": "clear_thinking_20251015"}]}},
    "service-tier": {"service_tier": "auto"}, "service-tier-standard": {"service_tier": "standard_only"}, "container": {"container": "c1"},
    "mcp-servers": {"mcp_servers": [{"type": "url", "url": "https://mcp.golden.example", "name": "m"}]}, "speed": {"speed": "fast"},
    "inference-geo": {"inference_geo": "us"}, "stream-false": {"stream": False}, "stream-null": {"stream": None}, "unknown": {"golden_unknown": 1},
    "messages-empty": {"messages": []}, "messages-string": {"messages": "hi"},
    "user-blocks": {"messages": [{"role": "user", "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "ß\u2028"}]}]},
    "user-image": {"messages": [{"role": "user", "content": [{"type": "image", "source": {
        "type": "base64", "media_type": "image/png", "data": base64.b64encode(PNG).decode()}}, {"type": "text", "text": "What?"}]}]},
    "user-image-url": {"messages": [{"role": "user", "content": [{"type": "image", "source": {"type": "url", "url": "https://img.golden.example/a.png"}}]}]},
    "user-pdf-url": {"messages": [{"role": "user", "content": [{"type": "document", "source": {"type": "url", "url": "https://img.golden.example/a.pdf"}}]}]},
    "tool-round": {"tools": [MESSAGE_TOOL], "messages": [USER, {"role": "assistant", "content": [
        {"type": "text", "text": "Looking."}, {"type": "tool_use", "id": "toolu_1", "name": TOOL, "input": {"city": "Zürich"}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "12 degrees"}]}]},
    "tool-error-result": {"tools": [MESSAGE_TOOL], "messages": [USER, {"role": "assistant", "content": [
        {"type": "tool_use", "id": "toolu_1", "name": TOOL, "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "is_error": True, "content": [{"type": "text", "text": "no"}]}]}]},
    "thinking-history": {"thinking": {"type": "adaptive"}, "messages": [USER, {"role": "assistant", "content": [
        {"type": "thinking", "thinking": "hm", "signature": "c2ln"}, {"type": "redacted_thinking", "data": "eA=="}, {"type": "text", "text": "Hi"}]}, USER]},
    "mid-system": {"messages": [USER, {"role": "assistant", "content": "Hi"}, {"role": "system", "content": "Now in French."}, USER]},
    "turn-output-config": {"messages": [{**USER, "output_config": {"effort": "low"}}]}, "prefill": {"messages": [USER, {"role": "assistant", "content": "The answer is"}]},
}

RESPONSE_TOOL = {"type": "function", "name": TOOL, "description": "Weather", "parameters": SCHEMA, "strict": True}
REASONING_ITEM = {"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "thought"}], "encrypted_content": "opaque-golden-reasoning"}
RESPONSES_FIELDS = {
    "instructions": {"instructions": "Be brief."}, "max-output-tokens": {"max_output_tokens": 64}, "max-output-zero": {"max_output_tokens": 0},
    "max-tokens": {"max_tokens": 64}, "temperature": {"temperature": 0.5}, "temperature-one": {"temperature": 1.0}, "top-p": {"top_p": 0.9},
    "store-false": {"store": False}, "store-true": {"store": True}, "store-null": {"store": None}, "background": {"background": True},
    "background-false": {"background": False}, "previous": {"previous_response_id": "resp_1"}, "conversation": {"conversation": "conv_1"},
    "include-reasoning": {"include": ["reasoning.encrypted_content"]}, "include-empty": {"include": []}, "metadata": {"metadata": {"a": "b"}},
    "reasoning-low": {"reasoning": {"effort": "low"}}, "reasoning-summary": {"reasoning": {"effort": "high", "summary": "auto"}},
    "reasoning-null": {"reasoning": None}, "text-plain": {"text": {"format": {"type": "text"}}}, "text-verbosity": {"text": {"verbosity": "low"}},
    "text-schema": {"text": {"format": {"type": "json_schema", "name": "place", "strict": True, "schema": SCHEMA}}},
    "text-json": {"text": {"format": {"type": "json_object"}}}, "truncation-auto": {"truncation": "auto"}, "truncation-disabled": {"truncation": "disabled"},
    "user": {"user": "u1"}, "safety-identifier": {"safety_identifier": "s1"}, "prompt-cache-key": {"prompt_cache_key": "k1"},
    "service-tier-default": {"service_tier": "default"}, "service-tier-flex": {"service_tier": "flex"}, "max-tool-calls": {"max_tool_calls": 2},
    "top-logprobs": {"top_logprobs": 2}, "tools": {"tools": [RESPONSE_TOOL]}, "tools-empty": {"tools": []},
    "tools-nested": {"tools": [{**RESPONSE_TOOL, "strict": False, "parameters": NESTED_SCHEMA}]}, "tools-search": {"tools": [{"type": "web_search"}]},
    "tools-mcp": {"tools": [{"type": "mcp", "server_label": "m", "server_url": "https://mcp.golden.example"}]},
    "tool-choice-required": {"tools": [RESPONSE_TOOL], "tool_choice": "required"}, "tool-choice-alone": {"tool_choice": "auto"},
    "tool-choice-named": {"tools": [RESPONSE_TOOL], "tool_choice": {"type": "function", "name": TOOL}},
    "tool-choice-allowed": {"tools": [RESPONSE_TOOL], "tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": TOOL}]}},
    "parallel-false": {"tools": [RESPONSE_TOOL], "parallel_tool_calls": False}, "stream-null": {"stream": None}, "unknown": {"golden_unknown": 1},
    "stream-options-unstreamed": {"stream_options": {"include_obfuscation": False}},
    "input-empty": {"input": ""}, "input-list-empty": {"input": []}, "input-missing": {"input": None}, "input-number": {"input": 5},
    "input-messages": {"input": [{"role": "developer", "content": "Be brief."}, {"role": "user", "content": [{"type": "input_text", "text": "Hi"}]}]},
    "input-typed": {"input": [{"type": "message", "role": "user", "content": "Hi"}]},
    "input-image": {"input": [{"role": "user", "content": [{"type": "input_image", "image_url": "https://img.golden.example/a.png"}]}]},
    "input-file": {"input": [{"role": "user", "content": [{"type": "input_file", "file_id": "file-1"}]}]},
    "input-assistant": {"input": [{"role": "user", "content": "Hi"}, {"role": "assistant", "content": [{"type": "output_text", "text": "Hello"}]}, {"role": "user", "content": "Bye"}]},
    "input-tool-round": {"tools": [RESPONSE_TOOL], "input": [{"role": "user", "content": "Hi"},
        {"type": "function_call", "call_id": "call_1", "name": TOOL, "arguments": "{\"city\":\"Bern\"}"},
        {"type": "function_call_output", "call_id": "call_1", "output": "12"}]},
    "input-tool-parts": {"tools": [RESPONSE_TOOL], "input": [{"role": "user", "content": "Hi"},
        {"type": "function_call", "call_id": "call_1", "name": TOOL, "arguments": "{}"},
        {"type": "function_call_output", "call_id": "call_1", "output": [{"type": "input_text", "text": "12"}]}]},
    "input-sdk-output": {"input": [{"role": "user", "content": "Hi"}, {**formats.Responses.message("Hello"), "phase": None}, {"role": "user", "content": "Bye"}]},
    "input-sdk-call": {"tools": [RESPONSE_TOOL], "input": [{"role": "user", "content": "Hi"},
        {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": TOOL, "arguments": "{}", "status": "completed", "parsed_arguments": {}},
        {"type": "function_call_output", "call_id": "call_1", "output": "12"}]},
    "input-reasoning": {"include": ["reasoning.encrypted_content"], "input": [{"role": "user", "content": "Hi"}, REASONING_ITEM, formats.Responses.message("Hello"), {"role": "user", "content": "Bye"}]},
    "input-reasoning-stored": {"input": [{"role": "user", "content": "Hi"}, {k: v for k, v in REASONING_ITEM.items() if k != "encrypted_content"}]},
    "input-refusal": {"input": [{"role": "user", "content": "Hi"}, {"role": "assistant", "content": [{"type": "refusal", "refusal": "No"}]}, {"role": "user", "content": "Why"}]},
    "input-item-reference": {"input": [{"type": "item_reference", "id": "msg_1"}]},
    "input-compacted": {"input": [{"type": "message", "id": "msg_1", "status": "completed", "role": "user", "content": [{"type": "input_text", "text": "Hi"}]},
        {"type": "compaction", "id": "cmp_1", "encrypted_content": "opaque-golden-window"}, {"role": "user", "content": "Next"}]},
}

EMBEDDING_FIELDS = {
    "list": {"input": ["hello", "wörld"]}, "tokens": {"input": [1, 2, 3]}, "token-lists": {"input": [[1, 2], [3]]}, "input-empty": {"input": ""},
    "input-list-empty": {"input": []}, "input-blank-item": {"input": ["a", " "]}, "input-number": {"input": 7}, "format-float": {"encoding_format": "float"},
    "format-base64": {"encoding_format": "base64"}, "format-hex": {"encoding_format": "hex"}, "dimensions": {"dimensions": 3},
    "dimensions-zero": {"dimensions": 0}, "dimensions-string": {"dimensions": "3"}, "output-dimension": {"output_dimension": 3}, "user": {"user": "u1"},
    "user-null": {"user": None}, "input-type-query": {"input_type": "query"}, "input-type-search": {"input_type": "search_query"},
    "task-type": {"task_type": "RETRIEVAL_DOCUMENT", "title": "Greeting"}, "title-alone": {"title": "Greeting"}, "truncate": {"truncate": "END"},
    "truncation": {"truncation": True}, "output-dtype": {"output_dtype": "int8"}, "embedding-types": {"embedding_types": ["int8"]},
    "embedding-types-two": {"embedding_types": ["int8", "float"]}, "task": {"task": "text-matching"}, "normalized": {"normalized": True}, "unknown": {"golden_unknown": 1},
}
RERANK_FIELDS = {
    "top-n": {"top_n": 1}, "top-n-zero": {"top_n": 0}, "top-n-high": {"top_n": 5}, "return-documents": {"return_documents": True},
    "return-documents-false": {"return_documents": False}, "documents-objects": {"documents": [{"text": "hello"}, {"text": "bye"}]},
    "documents-empty": {"documents": []}, "documents-unicode": {"documents": ["héllo", "再见"]}, "query-empty": {"query": ""}, "rank-fields": {"rank_fields": ["text"]},
    "max-tokens-per-doc": {"max_tokens_per_doc": 100}, "max-chunks": {"max_chunks_per_doc": 2}, "unknown": {"golden_unknown": 1},
}
SPEECH_FIELDS = {
    **{f"format-{f}": {"response_format": f} for f in ("mp3", "opus", "pcm", "wav", "flac", "aac", "ogg")}, "speed": {"speed": 1.25}, "speed-high": {"speed": 9},
    "speed-integer": {"speed": 2}, "speed-null": {"speed": None}, "voice-unknown": {"voice": "customVoice01"}, "voice-odd": {"voice": "a/b"}, "voice-missing": {"voice": None},
    "voice-upper": {"voice": " Coral "}, "instructions": {"instructions": "Whisper"}, "input-empty": {"input": ""}, "input-long": {"input": "wörd " * 1000},
    "input-emoji": {"input": "\U0001f600\U0001f600"}, "stream-format": {"stream_format": "sse"}, "unknown": {"golden_unknown": 1},
}
TRANSCRIPTION_FIELDS = {
    **{f"format-{f}": {"response_format": f} for f in ("json", "verbose_json", "text", "srt")}, "language": {"language": "en"}, "language-long": {"language": "en-US"},
    "prompt": {"prompt": "Names: Zoë"}, "temperature": {"temperature": "0.2"}, "diarize": {"diarize": "true", "timestamp_granularities": "segment"},
    "diarize-alone": {"diarize": "true"}, "file-mp3-name": {"file": ("a b.mp3", WAV, "audio/mpeg")}, "file-odd-name": {"file": ("a;b.wav", WAV, "audio/wav")},
    "file-unicode-name": {"file": ("größe.wav", WAV, "audio/wav")}, "file-text": {"file": ("a.txt", b"hello", "text/plain")}, "file-empty": {"file": ("a.wav", b"", "audio/wav")},
    "file-broken": {"file": ("a.wav", b"RIFF1234", "audio/wav")}, "codec-type": {"file": ("a.webm", WAV, "audio/webm;codecs=opus")},
    "language-empty": {"language": ""}, "unknown": {"golden_unknown": "1"},
}
IMAGE_FIELDS = {
    "n": {"n": 2}, "n-high": {"n": 11}, "size": {"size": "1024x1536"}, "size-odd": {"size": "10x10"}, "quality": {"quality": "low"}, "quality-hd": {"quality": "hd"},
    "background": {"background": "transparent"}, "jpeg-transparent": {"background": "transparent", "output_format": "jpeg"}, "format-webp": {"output_format": "webp", "output_compression": 80},
    "compression-alone": {"output_compression": 80}, "moderation": {"moderation": "low"}, "user": {"user": "u1"}, "response-format": {"response_format": "url"},
    "style": {"style": "vivid"}, "partial-images": {"partial_images": 2}, "prompt-empty": {"prompt": " "}, "prompt-unicode": {"prompt": "Ein größeres \U0001f7e5"},
    "input-fidelity": {"input_fidelity": "high"}, "unknown": {"golden_unknown": 1},
}
MODERATION_FIELDS = {
    "list": {"input": ["hello"]}, "input-empty": {"input": ""}, "input-list-empty": {"input": []}, "unicode": {"input": "héllo \U0001f600"},
    "parts": {"input": [{"type": "text", "text": "hello"}]}, "unknown": {"golden_unknown": 1},
}
_PDF = b"%PDF-1.4\n1 0 obj<</Type/Page>>endobj\n%%EOF"
OCR_FIELDS = {
    "pdf-url": {"document": {"type": "document_url", "document_url": "https://img.golden.example/a.pdf"}, "pages": [0, 2]},
    "pdf-url-no-pages": {"document": {"type": "document_url", "document_url": "https://img.golden.example/a.pdf"}},
    "pdf-data": {"document": {"type": "document_url", "document_url": "data:application/pdf;base64," + base64.b64encode(_PDF).decode()}},
    "image-http": {"document": {"type": "image_url", "image_url": "http://img.golden.example/a.png"}}, "image-https": {"document": {"type": "image_url", "image_url": "https://img.golden.example/a.png"}},
    "pages": {"pages": [0]}, "pages-string": {"pages": "0-2"}, "image-base64": {"include_image_base64": True}, "image-limit": {"image_limit": 2}, "image-min-size": {"image_min_size": 0},
    "document-extra": {"document": {"type": "image_url", "image_url": "https://img.golden.example/a.png", "x": 1}}, "unknown": {"golden_unknown": 1},
}
INTERACTION_FIELDS = {
    "system": {"system_instruction": "Be brief."}, "generation-config": {"generation_config": {"temperature": 0.5}}, "generation-empty": {"generation_config": {}},
    "response-format": {"response_format": {"type": "text"}}, "modalities": {"response_modalities": ["text"]}, "store": {"store": True}, "store-false": {"store": False},
    "tools": {"tools": [{"type": "google_search"}]}, "background": {"background": True}, "previous": {"previous_interaction_id": "int-1"}, "input-list": {"input": [{"type": "text", "text": "hi"}]},
    "unknown": {"golden_unknown": 1},
}
COUNT_FIELDS = {k: v for k, v in MESSAGES_FIELDS.items() if k in (
    "system", "system-blocks", "tools", "tool-choice-any", "thinking-adaptive", "user-image", "tool-round", "messages-empty", "unknown", "temperature", "output-config-format")}
INPUT_TOKEN_FIELDS = {k: RESPONSES_FIELDS[k] for k in (
    "instructions", "truncation-auto", "tools", "input-messages", "input-assistant", "input-tool-round", "input-typed", "input-image", "temperature", "store-false", "unknown", "input-empty")}
COMPACT_FIELDS = {
    "instructions": {"instructions": "Keep names."}, "tier-default": {"service_tier": "default"}, "tier-flex": {"service_tier": "flex"}, "input-string": {"input": "Say hello."},
    **{k: RESPONSES_FIELDS[k] for k in ("input-assistant", "input-compacted", "input-tool-round", "input-reasoning", "store-false", "tools", "max-output-tokens", "unknown", "input-list-empty")},
}
FIELDS = {
    CHAT: CHAT_FIELDS, MESSAGES: MESSAGES_FIELDS, RESPONSES: RESPONSES_FIELDS, EMBEDDINGS: EMBEDDING_FIELDS, RERANK: RERANK_FIELDS, SPEECH: SPEECH_FIELDS,
    TRANSCRIPTIONS: TRANSCRIPTION_FIELDS, TRANSLATIONS: TRANSCRIPTION_FIELDS, IMAGES: IMAGE_FIELDS, EDITS: IMAGE_FIELDS, MODERATIONS: MODERATION_FIELDS, OCR: OCR_FIELDS,
    INTERACTIONS: INTERACTION_FIELDS, COUNT: COUNT_FIELDS, INPUT_TOKENS: INPUT_TOKEN_FIELDS, COMPACT: COMPACT_FIELDS,
}
# Text prices cannot cover these, so a priced policy would refuse them before the provider is asked.
_UNPRICED = ("image", "pdf", "audio", "server-tool")


def _dropped(fields):
    """A null means JSON null, except for members whose absence is the interesting case."""
    return {k: v for k, v in fields.items() if not (v is None and k in ("max_tokens", "input", "voice"))}


def _reply_for(route, fields):
    """Match the number of rows the request asks for."""
    if route.path == EMBEDDINGS and isinstance(fields.get("input"), list) and route.reply:
        value = fields["input"]
        count = 1 if value and all(type(v) is int for v in value) else len(value)
        reply = json.loads(json.dumps(route.reply))
        for key in ("data", "predictions"):
            if key in reply:
                reply[key] = [{**reply[key][0], **({"index": i} if key == "data" else {})} for i in range(count)]
        if "embeddings" in reply:
            reply["embeddings"]["float"] *= count
        if "embedding" in reply:
            reply["embeddings"] = [reply.pop("embedding")] * count
        return [Reply([dumps(reply)])]
    if route.path == RERANK and fields.get("top_n") == 1:
        reply = json.loads(json.dumps(route.reply))
        for key in ("data", "results"):
            if key in reply:
                reply[key] = reply[key][:1]
        return [Reply([dumps(reply)])]
    return None


def _field_case(route, name, fields, prefix="field"):
    missing = [k for k, v in fields.items() if v is None and k not in _dropped(fields)]
    body = {**{k: v for k, v in route.body.items() if k not in missing}, **_dropped(fields)}
    accounting = "hooks" if route.accounting == "policy" and any(w in name for w in _UNPRICED) and route.path in (CHAT, MESSAGES, RESPONSES) else None
    if route.multipart:
        body = {k: v if isinstance(v, (str, tuple)) else json.dumps(v) if v is not None else "null" for k, v in body.items()}
    return route.case(f"{prefix}/{name}", body, _reply_for(route, fields), accounting=accounting)


def fields():
    for (_, path), route in ROUTES.items():
        for name, value in FIELDS[path].items():
            yield _field_case(route, name, value)
        if path == CHAT:
            for name, value in STREAM_FIELDS.items():
                yield route.case(f"stream-field/{name}", stream=True, **value)
        if path in (MESSAGES, RESPONSES):
            tool = {"tools": [MESSAGE_TOOL if path == MESSAGES else RESPONSE_TOOL]}
            for name, value in (("tools", tool), ("system", {"system": "Be brief."} if path == MESSAGES else {"instructions": "Be brief."}),
                                ("limit", {"max_tokens": 9} if path == MESSAGES else {"max_output_tokens": 9}),
                                ("options", {"stream_options": {"include_obfuscation": False}})):
                yield route.case(f"stream-field/{name}", stream=True, **value)


# --- history --------------------------------------------------------------------------------------

CALL = {"id": "call_abc123", "type": "function", "function": {"name": TOOL, "arguments": '{"city": "Zürich", "n": 1.50}'}}
ASSISTANT_CALL = {"role": "assistant", "content": None, "tool_calls": [CALL]}
RESULT = {"role": "tool", "tool_call_id": "call_abc123", "content": "12 degrees"}
_IMAGE = "data:image/png;base64," + base64.b64encode(PNG).decode()


def _parts(*parts):
    return [{"role": "user", "content": list(parts)}]


_text = {"type": "text", "text": "What is this?"}
HISTORIES = {
    "system": [{"role": "system", "content": "Be brief."}, USER], "developer": [{"role": "developer", "content": "Be brief."}, USER],
    "two-systems": [{"role": "system", "content": "One."}, {"role": "system", "content": "Two."}, USER], "late-system": [USER, {"role": "assistant", "content": "Hi"}, {"role": "system", "content": "French."}, USER],
    "system-only": [{"role": "system", "content": "Be brief."}], "assistant-first": [{"role": "assistant", "content": "Hi"}, USER],
    "multi-turn": [USER, {"role": "assistant", "content": "Hi"}, {"role": "user", "content": "Bye"}], "assistant-last": [USER, {"role": "assistant", "content": "The answer is"}],
    "two-users": [USER, {"role": "user", "content": "And goodbye."}], "empty-text": [{"role": "user", "content": ""}], "null-content": [{"role": "user", "content": None}],
    "unicode": [{"role": "user", "content": "Grüße 你好 \U0001f468\u200d\U0001f469\u200d\U0001f467 \u2028\u0000\u001f \\ \" /"}], "named-user": [{**USER, "name": "anna"}],
    "text-parts": _parts({"type": "text", "text": "Hello"}, {"type": "text", "text": "there"}), "empty-parts": _parts(),
    "cached-part": _parts({"type": "text", "text": "Hello", "cache_control": {"type": "ephemeral"}}), "cached-message": [{**USER, "cache_control": {"type": "ephemeral"}}],
    "image-data": _parts(_text, {"type": "image_url", "image_url": {"url": _IMAGE}}), "image-url": _parts(_text, {"type": "image_url", "image_url": {"url": "https://img.golden.example/a.png"}}),
    "image-string": _parts({"type": "image_url", "image_url": _IMAGE}), "image-detail": _parts(_text, {"type": "image_url", "image_url": {"url": _IMAGE, "detail": "low"}}),
    "image-format": _parts(_text, {"type": "image_url", "image_url": {"url": _IMAGE, "format": "image/png"}}),
    "pdf-file": _parts(_text, {"type": "file", "file": {"filename": "a.pdf", "file_data": "data:application/pdf;base64," + base64.b64encode(_PDF).decode()}}),
    "audio-part": _parts({"type": "input_audio", "input_audio": {"data": base64.b64encode(WAV).decode(), "format": "wav"}}),
    "tool-round": [USER, ASSISTANT_CALL, RESULT], "tool-round-text": [USER, {**ASSISTANT_CALL, "content": "Looking."}, RESULT, {"role": "assistant", "content": "It is 12."}, USER],
    "tool-named-result": [USER, ASSISTANT_CALL, {**RESULT, "name": TOOL}], "tool-json-result": [USER, ASSISTANT_CALL, {**RESULT, "content": '{"degrees": 12.0, "ok": true}'}],
    "tool-parts-result": [USER, ASSISTANT_CALL, {**RESULT, "content": [{"type": "text", "text": "12"}]}], "tool-empty-result": [USER, ASSISTANT_CALL, {**RESULT, "content": ""}],
    "tool-unanswered": [USER, ASSISTANT_CALL], "tool-unmatched": [USER, ASSISTANT_CALL, {**RESULT, "tool_call_id": "other"}], "tool-orphan": [USER, RESULT],
    "tool-interrupted": [USER, ASSISTANT_CALL, USER], "tool-two": [USER, {**ASSISTANT_CALL, "tool_calls": [CALL, {**CALL, "id": "call_def456"}]}, RESULT, {**RESULT, "tool_call_id": "call_def456"}],
    "tool-bad-arguments": [USER, {**ASSISTANT_CALL, "tool_calls": [{**CALL, "function": {"name": TOOL, "arguments": "{bad"}}]}, RESULT],
    "tool-empty-arguments": [USER, {**ASSISTANT_CALL, "tool_calls": [{**CALL, "function": {"name": TOOL, "arguments": ""}}]}, RESULT],
    "tool-empty-content": [USER, {**ASSISTANT_CALL, "content": ""}, RESULT], "tool-no-content": [USER, {"role": "assistant", "tool_calls": [CALL]}, RESULT],
    "tool-indexed": [USER, {**ASSISTANT_CALL, "tool_calls": [{**CALL, "index": 0}]}, RESULT],
    "tool-signed": [USER, {**ASSISTANT_CALL, "tool_calls": [{**CALL, "id": "call_abc123__thought__c2lnbmF0dXJl", "provider_specific_fields": {"thought_signature": "c2lnbmF0dXJl"}}]}, {**RESULT, "tool_call_id": "call_abc123__thought__c2lnbmF0dXJl"}],
    "sdk-nulls": [USER, {"role": "assistant", "content": "Hi", "refusal": None, "annotations": [], "audio": None, "function_call": None, "tool_calls": None}, USER],
    **{f"sdk-null-{name.replace('_', '-')}": [USER, {"role": "assistant", "content": "Hi", name: None}, USER] for name in ("refusal", "annotations", "audio", "function_call", "tool_calls")},
    "sdk-parsed": [USER, {"role": "assistant", "content": "{\"a\":1}", "parsed": {"a": 1}, "refusal": None}, USER],
    "sdk-parsed-arguments": [USER, {**ASSISTANT_CALL, "refusal": None, "tool_calls": [{**CALL, "function": {**CALL["function"], "parsed_arguments": {"city": "Z"}}}]}, RESULT],
    "assistant-refusal": [USER, {"role": "assistant", "content": None, "refusal": "No."}, USER],
    "reasoning-content": [USER, {"role": "assistant", "content": "Hi", "reasoning_content": "thinking"}, USER],
    "thinking-blocks": [USER, {"role": "assistant", "content": "Hi", "reasoning_content": "hm", "thinking_blocks": [{"type": "thinking", "thinking": "hm", "signature": "c2ln"}]}, USER],
    "specific-fields": [USER, {"role": "assistant", "content": "Hi", "provider_specific_fields": {"thought_signatures": ["c2ln"]}}, USER],
    "unknown-role": [{"role": "critic", "content": "Hi"}], "unknown-member": [{**USER, "golden_unknown": 1}], "not-objects": ["hi"], "none": [], "long": [{"role": "user", "content": "The quick brown fox. " * 400}],
}


def history():
    for (_, path), route in ROUTES.items():
        if path != CHAT:
            continue
        for name, messages in HISTORIES.items():
            tools = {"tools": [FUNCTION]} if name.startswith("tool-") or name == "sdk-parsed-arguments" else {}
            accounting = "hooks" if any(w in name for w in _UNPRICED) else None
            yield route.case(f"history/{name}", accounting=accounting, messages=messages, **tools)
        yield route.case("history/tool-round-undeclared", messages=HISTORIES["tool-round"])
        yield route.case("history/tool-round-stream", messages=HISTORIES["tool-round"], tools=[FUNCTION], stream=True)


def pairs():
    """Two fields at once. The pick depends only on the seed and the route."""
    amount = {CHAT: 60, MESSAGES: 60, RESPONSES: 40, EMBEDDINGS: 12, IMAGES: 25, EDITS: 25, SPEECH: 15, TRANSCRIPTIONS: 12}
    for (_, path), route in ROUTES.items():
        chance = random.Random(f"{SEED}/{route.prefix}")
        table = {k: v for k, v in FIELDS[path].items() if k not in ("unknown", "file-text", "file-empty", "file-broken", "input-long")}
        # Values that a route refuses alone stay in, because the order of refusals matters too.
        possible = [p for p in combinations(sorted(table), 2) if not set(table[p[0]]) & set(table[p[1]])]
        for pair in chance.sample(possible, min(amount.get(path, 8), len(possible))):
            fields = {**table[pair[0]], **table[pair[1]]}
            stream = path in STREAMING and "stream" not in fields and chance.random() < 0.3
            yield _field_case(route, "+".join(pair), {**fields, **({"stream": True} if stream else {})}, "pair")
        if path == CHAT:
            usual = ["temperature", "top-p", "stop-list", "max-tokens", "max-completion-tokens", "tools", "tool-choice-required", "parallel-false", "seed",
                     "user", "effort-high", "format-json", "format-schema-strict", "presence-penalty", "service-tier-default", "store-false", "verbosity-low"]
            turns = ["system", "developer", "multi-turn", "tool-round", "sdk-nulls", "text-parts", "reasoning-content"]
            for name in usual:
                turn = chance.choice(turns)
                yield route.case(f"pair/{name}+{turn}-history", messages=HISTORIES[turn], **{**({"tools": [FUNCTION]} if turn == "tool-round" else {}), **CHAT_FIELDS[name]})


# --- replies --------------------------------------------------------------------------------------

LIMIT_HEADERS = [("retry-after", "7"), ("x-request-id", "req_up1"), ("request-id", "req_up1"), ("x-ratelimit-remaining-requests", "0"), ("set-cookie", "a=b"), ("server", "golden")]


def _errors(route):
    """Provider refusals in the provider's own shape. The key appears in one, to prove it is masked."""
    secret = routes.provider_key(route.family)

    def body(message, kind, code=None):
        if route.format is formats.Anthropic or route.family in ("anthropic", "anthropic_compatible"):
            return {"type": "error", "error": {"type": kind, "message": message}, "request_id": "req_up1"}
        if route.format in (formats.Gemini, formats.Interactions):
            return {"error": {"code": code, "message": message, "status": kind.upper()}}
        if route.format in (formats.Bedrock, formats.Cohere):
            return {"message": message}
        return {"error": {"message": message, "type": kind, "param": None, "code": code}}

    return {
        "400": (400, body("Bad temperature", "invalid_request_error", "invalid_value")), "401": (401, body(f"Incorrect API key provided: {secret}", "authentication_error", "invalid_api_key")),
        "403": (403, body("Not allowed", "permission_error")), "404": (404, body("No such model", "not_found_error", "model_not_found")),
        "408": (408, body("Too slow", "timeout_error")), "413": (413, body("Too large", "request_too_large")), "422": (422, {"detail": [{"loc": ["body", "x"], "msg": "bad", "type": "value_error"}]}),
        "429": (429, body("Slow down", "rate_limit_error", "rate_limit_exceeded")), "500": (500, body("Oops", "server_error")), "503": (503, body("Overloaded", "overloaded_error")), "529": (529, body("Overloaded", "overloaded_error")),
        "302": (302, b""), "500-html": (502, b"<html><body>Bad gateway</body></html>"), "500-empty": (500, b""), "400-usage": (400, {**body("Bad", "invalid_request_error"), "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}}),
        "400-quoted-key": (400, body(f"key={secret} and Bearer {secret}", "invalid_request_error")),
    }


def _usages(format):
    base = format.USAGE
    counts = [k for k, v in base.items() if type(v) is int]
    if format is formats.Cohere:
        return {"missing": None, "empty": {}, "billed-only": {"billed_units": {"input_tokens": 9, "output_tokens": 7}},
                "tokens-string": {"tokens": {"input_tokens": "11", "output_tokens": 7}}, "tokens-negative": {"tokens": {"input_tokens": -1, "output_tokens": 7}}}
    first, total = counts[0], next((k for k in counts if "otal" in k), counts[-1])
    out = {"missing": None, "empty": {}, "string-count": {**base, first: "11"}, "negative-count": {**base, first: -1}, "float-count": {**base, first: 11.0},
           "bool-count": {**base, first: True}, "huge-count": {**base, first: 2**63, total: 2**63 + 7}, "zero": {k: 0 for k in counts},
           "wrong-total": {**base, total: base[total] + 1}, "null-details": {**base, **{k: None for k, v in base.items() if isinstance(v, dict)}},
           "plain": {k: v for k, v in base.items() if type(v) is int}}
    for key in counts:
        out["without-" + key.replace("_", "-").lower()] = {k: v for k, v in base.items() if k != key}
    return out


def _bodies(route):
    """Complete 2xx bodies that are unusual."""
    format, model = route.format, route.model
    good = format.buffered(model)
    out = {"reply-tool": format.buffered(model, tool=True), "reply-extra-member": {**good, "golden_extra": {"a": [1, 2.50, None]}},
           "reply-error-member": {**good, "error": {"message": "late failure", "code": 500}}, "reply-list": [good], "reply-null": b"null", "reply-text": b"hello",
           "reply-empty": b"", "reply-truncated": dumps(good)[:-9], "reply-duplicate-key": b'{"model":"x",' + dumps(good)[1:], "reply-bom": b"\xef\xbb\xbf" + dumps(good),
           "reply-bad-utf8": dumps(good).replace(b"Hello", b"Hel\xfflo"), "reply-surrogate": dumps(good).replace(b"Hello", b"Hel\\ud800lo"), "reply-spaced": json.dumps(good, indent=2).encode(),
           "reply-other-model": format.buffered("another-model-2026")}
    if format is formats.Interactions:
        return out
    for name, usage in _usages(format).items():
        out[f"usage-{name}"] = format.buffered(model, usage=usage)
    if format is formats.OpenAIChat:
        choice = good["choices"][0]
        for reason in ("length", "content_filter", "function_call", "insufficient_system_resource", None):
            out[f"finish-{str(reason).lower().replace('_', '-')}"] = {**good, "choices": [{**choice, "finish_reason": reason}]}
        out |= {"reply-refusal": format.buffered(model, content=None, refusal="I can't."), "reply-reasoning": format.buffered(model, reasoning_content="hm"),
                "reply-reasoning-alias": format.buffered(model, reasoning="hm"), "reply-annotations": format.buffered(model, annotations=[]), "reply-no-choices": {**good, "choices": []},
                "reply-two-choices": {**good, "choices": [choice, {**choice, "index": 1}]}, "reply-null-content": format.buffered(model, content=None), "reply-content-list": format.buffered(model, content=[{"type": "text", "text": "x"}]),
                "reply-fingerprint": {**good, "system_fingerprint": "fp_1", "service_tier": "default"}, "reply-filter": {**good, "prompt_filter_results": [{"prompt_index": 0, "content_filter_results": {}}]},
                "reply-tool-bad-arguments": {**good, "choices": [{**choice, "finish_reason": "tool_calls", "message": {"role": "assistant", "content": None, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": TOOL, "arguments": "{bad"}}]}}]}}
    if format is formats.Anthropic:
        for stop in ("max_tokens", "stop_sequence", "refusal", "pause_turn", "model_context_window_exceeded", "new_reason"):
            out[f"finish-{stop.replace('_', '-')}"] = format.buffered(model, stop=stop)
        text = {"type": "text", "text": "Hi"}
        out |= {"reply-thinking": format.buffered(model, content=[{"type": "thinking", "thinking": "hm", "signature": "c2ln"}, {"type": "redacted_thinking", "data": "eA=="}, text]),
                "reply-two-texts": format.buffered(model, content=[text, {**text, "text": " there"}]), "reply-citations": format.buffered(model, content=[{**text, "citations": [{"type": "char_location", "cited_text": "x"}]}]),
                "reply-server-tool": format.buffered(model, content=[{"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {}}, text]),
                "usage-cache-split": format.buffered(model, usage={**format.USAGE, "cache_creation_input_tokens": 30, "cache_creation": {"ephemeral_5m_input_tokens": 10, "ephemeral_1h_input_tokens": 20}}),
                "usage-cache-conflict": format.buffered(model, usage={**format.USAGE, "cache_creation_input_tokens": 30, "cache_creation": {"ephemeral_5m_input_tokens": 1, "ephemeral_1h_input_tokens": 20}}),
                "usage-server-tools": format.buffered(model, usage={**format.USAGE, "server_tool_use": {"web_search_requests": 1}})}
        out["reply-no-content"] = {**good, "content": []}
    if format is formats.Gemini:
        for reason in (
            "MAX_TOKENS", "SAFETY", "RECITATION", "LANGUAGE", "OTHER", "BLOCKLIST", "PROHIBITED_CONTENT", "SPII", "MALFORMED_FUNCTION_CALL", "IMAGE_SAFETY",
            "IMAGE_PROHIBITED_CONTENT", "IMAGE_OTHER", "NO_IMAGE", "IMAGE_RECITATION", "UNEXPECTED_TOOL_CALL", "TOO_MANY_TOOL_CALLS", "MISSING_THOUGHT_SIGNATURE",
            "MALFORMED_RESPONSE", "ESCALATION", "FINISH_REASON_UNSPECIFIED", "NEW_REASON",
        ):
            out[f"finish-{reason.lower().replace('_', '-')}"] = format.buffered(model, finish=reason)
        call = {"functionCall": {"name": TOOL, "args": {"city": "Z", "n": 1.50}, "id": "fc-1"}, "thoughtSignature": "c2lnbmF0dXJl"}
        out |= {"reply-thought": format.buffered(model, parts=[{"text": "hm", "thought": True}, {"text": "Hi", "thoughtSignature": "c2lnbmF0dXJl"}]),
                "reply-signed-call": format.buffered(model, parts=[call, {"functionCall": {"name": "clock"}}]), "reply-inline-data": format.buffered(model, parts=[{"inlineData": {"mimeType": "image/png", "data": "aGk="}}]),
                "reply-blocked": {"promptFeedback": {"blockReason": "SAFETY"}, "usageMetadata": {"promptTokenCount": 11, "totalTokenCount": 11}}, "reply-no-candidates": {"usageMetadata": format.USAGE},
                "reply-two-candidates": {**good, "candidates": good["candidates"] * 2}, "reply-no-id": {k: v for k, v in good.items() if k != "responseId"}, "reply-code": format.buffered(model, parts=[{"executableCode": {"language": "PYTHON", "code": "1"}}])}
    if format is formats.Bedrock:
        for stop in ("max_tokens", "stop_sequence", "guardrail_intervened", "content_filtered", "new_reason"):
            out[f"finish-{stop.replace('_', '-')}"] = format.buffered(model, stop=stop)
        out["usage-cache-details"] = format.buffered(model, usage={**format.USAGE, "inputTokens": 1, "cacheWriteInputTokens": 8, "cacheDetails": [{"ttl": "1h", "inputTokens": 3}, {"ttl": "5m", "inputTokens": 5}]})
    if format is formats.Cohere:
        for reason in ("MAX_TOKENS", "STOP_SEQUENCE", "ERROR", "TOOL_CALL"):
            out[f"finish-{reason.lower().replace('_', '-')}"] = format.buffered(model, finish=reason)
    if format is formats.Responses:
        failed = {"code": "server_error", "message": "Oops"}
        out |= {"finish-incomplete": format.buffered(model, status="incomplete", incomplete_details={"reason": "max_output_tokens"}), "finish-failed": format.buffered(model, status="failed", error=failed),
                "finish-failed-no-error": format.buffered(model, status="failed"), "finish-in-progress": format.buffered(model, status="in_progress"), "reply-stored": format.buffered(model, store=True),
                "reply-reasoning": {**good, "output": [{"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "opaque"}, *good["output"]]}, "reply-no-status": {k: v for k, v in good.items() if k != "status"},
                "reply-parallel-meta": format.buffered(model, tools=[], tool_choice="auto", parallel_tool_calls=True, metadata={}, temperature=1.0)}
    return out


def _unit_bodies(route):
    good = route.reply
    if isinstance(good, bytes):
        yield "reply-empty", Reply([b""], headers=list(route.reply_headers))
        yield "reply-json", Reply([b"{}"])
        yield "reply-no-type", Reply([good], headers=[])
        yield "reply-binary", Reply([bytes(range(256)) * 20], headers=[("content-type", "audio/wav; rate=24000")])
        return
    bodies = {"reply-extra-member": {**good, "golden_extra": 1.50}, "reply-error-member": {**good, "error": {"message": "late"}}, "reply-list": [good], "reply-text": b"hello", "reply-empty": b"",
              "reply-truncated": dumps(good)[:-5], "reply-duplicate-key": b'{"usage":1,' + dumps(good)[1:], "reply-spaced": json.dumps(good, indent=1).encode()}
    for key in good:
        bodies[f"reply-without-{key.replace('_', '-').lower()}"] = {k: v for k, v in good.items() if k != key}
    if isinstance(usage := good.get("usage"), dict) and "total_tokens" in usage:
        bodies |= {"usage-string-count": {**good, "usage": {**usage, "total_tokens": "3"}}, "usage-wrong-total": {**good, "usage": {**usage, "total_tokens": 99}},
                   "usage-zero": {**good, "usage": {k: 0 for k in usage if type(usage[k]) is int}}, "usage-total-only": {**good, "usage": {"total_tokens": 3}}, "usage-negative": {**good, "usage": {**usage, "total_tokens": -1}}}
    if isinstance(rows := good.get("data"), list) and route.path == EMBEDDINGS:
        bodies |= {"reply-no-rows": {**good, "data": []}, "reply-bad-vector": {**good, "data": [{**rows[0], "embedding": ["a"]}]}, "reply-base64-vector": {**good, "data": [{**rows[0], "embedding": "AACAPgAAAL8AAIA/"}]}}
    if route.path == MODERATIONS:
        row = good["results"][0]
        for name, extra in {
            "types": {"category_applied_input_types": {"hate": ["text"], "violence": ["text", "image"]}}, "types-text-only": {"category_applied_input_types": {"hate": ["image"]}},
            "types-odd": {"category_applied_input_types": {"hate": ["audio"]}}, "null-illicit": {"categories": {"illicit": None, "illicit/violent": None, "hate": False}},
            "null-hate": {"categories": {"hate": None}}, "flagged": {"categories": {"hate": True}, "flagged": True}, "flagged-conflict": {"categories": {"hate": True}, "flagged": False},
            "score-high": {"category_scores": {"hate": 1.5}}, "score-integer": {"category_scores": {"hate": 1}}, "score-string": {"category_scores": {"hate": "0.1"}},
            "categories-empty": {"categories": {}}, "category-blank": {"categories": {" ": False}},
        }.items():
            bodies[f"verdict-{name}"] = {**good, "results": [{**row, **extra}]}
        bodies["verdict-two"] = {**good, "results": [row, row]}
    if isinstance(rows := good.get("results", good.get("data")), list) and route.path == RERANK:
        for name, extra in {"index-high": {"index": 7}, "index-repeated": {"index": 1}, "score-string": {"relevance_score": "1"}, "score-integer": {"relevance_score": 1},
                            "document-text": {"document": "hello"}, "document-object": {"document": {"text": "hel"}}, "document-odd": {"document": 5}}.items():
            key = "results" if "results" in good else "data"
            bodies[f"row-{name}"] = {**good, key: [{**rows[0], **extra}, *rows[1:]]}
    for name, body in bodies.items():
        yield name, Reply([body if isinstance(body, bytes) else dumps(body)])


def replies():
    for (_, path), route in ROUTES.items():
        slim = route.format is formats.OpenAIChat and route.family not in ("openai", "azure", "openai_compatible", "openrouter", "mistral", "groq", "azureai")
        for name, (status, body) in _errors(route).items():
            if slim and name not in ("400", "401", "429", "500", "500-html"):
                continue
            content = body if isinstance(body, bytes) else dumps(body)
            headers = [("content-type", "text/html" if name.endswith("html") else "application/json"), *LIMIT_HEADERS]
            yield route.case(f"error/{name}", replies=[Reply([content], status, headers)])
            if path in STREAMING and name in ("400", "401", "429", "500-html"):
                yield route.case(f"error/{name}-stream", replies=[Reply([content], status, headers)], stream=True)
        for kind in ("connect", "connect_timeout", "write", "read", "read_timeout"):
            yield route.case(f"error/{kind.replace('_', '-')}", replies=[Reply(fail=kind)])
        yield route.case("error/cut-body", replies=[Reply([b'{"id":'], end="cut")])
        if path in STREAMING:
            yield route.case("error/connect-stream", replies=[Reply(fail="connect")], stream=True)
            yield route.case("error/read-stream", replies=[Reply(fail="read")], stream=True)
        if route.format:
            table = _bodies(route)
            for name, body in table.items():
                if slim and not name.startswith(("reply-tool", "reply-reasoning", "usage-missing", "usage-wrong", "usage-string", "finish-length", "reply-truncated", "reply-error")):
                    continue
                # These two refuse tools, which would hide how they treat the reply.
                tools = _tool_fields(path) if ("tool" in name or "call" in name) and route.family not in ("azureai", "cohere") else {}
                yield route.case(f"reply/{name}", replies=[Reply([body if isinstance(body, bytes) else dumps(body)])], **tools)
        else:
            for name, reply in _unit_bodies(route):
                yield route.case(f"reply/{name}", replies=[reply])
    route = ROUTES["anthropic", MESSAGES]
    refusal = {"type": "error", "error": {"type": "invalid_request_error", "message": "messages.1.content.0: Invalid `signature` in `thinking` block"}}
    for name, stream in (("recover-thinking", False), ("recover-thinking-stream", True)):
        yield route.case(f"error/{name}", replies=[Reply([dumps(refusal)], 400), route.stream_reply() if stream else route.default_reply()], stream=stream, **MESSAGES_FIELDS["thinking-history"])
    yield route.case("error/recover-thinking-twice", replies=[Reply([dumps(refusal)], 400)] * 2, **MESSAGES_FIELDS["thinking-history"])
    yield route.case("error/recover-thinking-disabled", replies=[Reply([dumps(refusal)], 400)], headers=[("x-litellm-num-retries", "0")], **MESSAGES_FIELDS["thinking-history"])


def _tool_fields(path):
    return {CHAT: {"tools": [FUNCTION, CLOCK]}, MESSAGES: {"tools": [MESSAGE_TOOL]}, RESPONSES: {"tools": [RESPONSE_TOOL]}}.get(path, {})


# --- endings --------------------------------------------------------------------------------------

VERTEX_FORMATS = {"claude-sonnet-4-6": formats.Anthropic, "mistral-medium-3": formats.OpenAIChat, "meta/llama-3.3-70b-instruct-maas": formats.OpenAIChat}
IDLE = {"FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S": "0.05"}


def endings():
    streaming = [r for (_, path), r in ROUTES.items() if path in STREAMING]
    for route in streaming + [ROUTES["vertex", CHAT].with_model(m, f) for m, f in VERTEX_FORMATS.items()]:
        where = "stream" if route.model not in VERTEX_FORMATS else f"stream-{route.model.split('/')[-1]}"
        for ending in formats.ENDINGS + formats.EXTRA_ENDINGS:
            if ending == "clean" and where == "stream":
                continue  # In the minimal stage.
            tools = _tool_fields(route.path) if ending == "tool" and route.family not in ("azureai", "cohere") else {}
            yield route.case(f"{where}/{ending}", replies=[route.stream_reply(ending)], stream=True, env=IDLE if ending == "idle" else None, **tools)
        options = {"stream_options": {"include_usage": True}} if route.path == CHAT else {}
        if options:
            for ending in formats.ENDINGS:
                yield route.case(f"{where}/{ending}-usage", replies=[route.stream_reply(ending)], stream=True, env=IDLE if ending == "idle" else None, **options)
        yield from _odd_streams(route, where)


def _odd_streams(route, where):
    chunks, _ = route.format.stream(route.model)
    whole = b"".join(chunks)
    head = list(route.format.headers)

    def case(name, chunks, end="clean", headers=head):
        return route.case(f"{where}/{name}", replies=[Reply(chunks, 200, headers, end)], stream=True)

    yield case("one-chunk", [whole])
    yield case("lost-last-byte", [whole[:-1]])
    yield case("half-event", [whole[: len(whole) - len(chunks[-1]) // 2]])
    yield case("cut-first-byte", [whole[:1]], "cut")
    yield case("cut-before-end", chunks[:-1], "cut")
    yield case("cut-after-end", chunks, "cut")
    yield case("wrong-type", chunks, headers=JSON)
    yield case("error-first", route.format.error())
    if route.format is formats.Bedrock:
        broken = bytearray(whole)
        broken[len(chunks[0]) + 30] ^= 1
        yield case("bad-checksum", [bytes(broken)])
        broken = bytearray(whole)
        broken[9] ^= 1
        yield case("bad-prelude", [bytes(broken)])
        return
    yield case("crlf", [whole.replace(b"\n", b"\r\n")])
    yield case("cr", [whole.replace(b"\n", b"\r")])
    yield case("comments", [b": hello\n\n", *[b": keep-alive\n\n" + c for c in chunks]])
    yield case("ids-and-retry", [b"id: 1\nretry: 100\n" + c for c in chunks])
    yield case("no-space", [whole.replace(b"data: ", b"data:")])
    yield case("folded-data", [c.replace(b',"', b',\ndata: "', 1) for c in chunks])
    yield case("bom", [b"\xef\xbb\xbf" + whole])
    yield case("large-event", [*chunks[:2], chunks[2].replace(b"wo", b"w" + b"o" * 9000).replace(b'l"', b"l" * 9000 + b'"'), *chunks[3:]])
    yield case("json-instead", [dumps(route.format.buffered(route.model))], headers=JSON)
    yield case("bad-utf8", [whole.replace(b"Hello", b"Hel\xfflo")])
    if route.format is formats.OpenAIChat:
        f, m = formats.OpenAIChat, route.model
        start, stop, done = f.chunk(m, {"role": "assistant", "content": ""}), f.chunk(m, {}, "stop"), b"data: [DONE]\n\n"
        text, usage = f.chunk(m, {"content": "Hi"}), f.chunk(m, usage=f.USAGE)
        yield case("reasoning", [start, f.chunk(m, {"reasoning_content": "hm"}), f.chunk(m, {"reasoning": "hm2"}), text, stop, usage, done])
        yield case("usage-with-choice", [start, text, f.chunk(m, {}, "stop", usage=f.USAGE), done])
        yield case("usage-null-members", [f.chunk(m, {"role": "assistant", "content": "Hi"}, usage=None), stop, usage, done])
        yield case("usage-wrong-total", [start, text, stop, f.chunk(m, usage={**f.USAGE, "total_tokens": 99}), done])
        yield case("usage-zero", [start, text, stop, f.chunk(m, usage={"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}), done])
        yield case("usage-string", [start, text, stop, f.chunk(m, usage={**f.USAGE, "prompt_tokens": "11"}), done])
        yield case("no-finish", [start, text, usage, done])
        yield case("finish-length", [start, text, f.chunk(m, {}, "length"), usage, done])
        yield case("filter-first", [sse({"id": "", "object": "", "created": 0, "model": "", "choices": [], "prompt_filter_results": []}), start, text, stop, usage, done])
        yield case("only-done", [done])
        yield case("two-calls", [f.chunk(m, {"role": "assistant", "content": None}), *[f.chunk(m, {"tool_calls": [{"index": i, "id": f"call_{i}", "type": "function", "function": {"name": TOOL, "arguments": "{}"}}]}) for i in (0, 1)],
                                 f.chunk(m, {}, "tool_calls"), usage, done])
    if route.format is formats.Anthropic:
        f = formats.Anthropic
        block = [f.event("content_block_start", index=0, content_block={"type": "thinking", "thinking": "", "signature": ""}), f.event("content_block_delta", index=0, delta={"type": "thinking_delta", "thinking": "hm"}),
                 f.event("content_block_delta", index=0, delta={"type": "signature_delta", "signature": "c2ln"}), f.event("content_block_stop", index=0)]
        yield case("thinking-only", [chunks[0], *block, f.delta("end_turn", {"output_tokens": 7}), chunks[-1]])
        yield case("usage-cumulative", [*chunks[:-2], f.delta("end_turn", {"input_tokens": 11, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 0, "output_tokens": 7}), chunks[-1]])
        yield case("usage-revised-input", [*chunks[:-2], f.delta("end_turn", {"input_tokens": 12, "output_tokens": 7}), chunks[-1]])
        yield case("stop-max-tokens", [*chunks[:-2], f.delta("max_tokens", {"output_tokens": 7}), chunks[-1]])
        yield case("stop-refusal", [*chunks[:-2], f.delta("refusal", {"output_tokens": 7}), chunks[-1]])
        yield case("stop-null", [*chunks[:-2], f.delta(None, {"output_tokens": 7}), chunks[-1]])
        yield case("two-starts", [chunks[0], *chunks])
        yield case("unknown-event", [*chunks[:3], f.event("golden_new", x=1), *chunks[3:]])
    if route.format is formats.Gemini:
        f, m = formats.Gemini, route.model
        yield case("thoughts", [sse(f.body(m, [{"text": "hm", "thought": True}])), *chunks])
        yield case("usage-each", [sse(f.body(m, [{"text": p}], None, {"promptTokenCount": 11, "candidatesTokenCount": i + 1, "totalTokenCount": 12 + i})) for i, p in enumerate(formats.PARTS)] + chunks[-1:])
        yield case("two-calls", [sse(f.body(m, [{"functionCall": {"name": TOOL, "args": {}}, "thoughtSignature": "c2ln"}, {"functionCall": {"name": TOOL, "args": {"city": "B"}}}], "STOP", f.USAGE))])
        yield case("finish-safety", [*chunks[:-1], sse(f.body(m, [{"text": ""}], "SAFETY", f.USAGE))])
        yield case("blocked", [sse({"promptFeedback": {"blockReason": "SAFETY"}, "usageMetadata": {"promptTokenCount": 11, "totalTokenCount": 11}})])
        yield case("usage-after-finish", [*chunks[:-1], sse(f.body(m, [{"text": ""}], "STOP")), sse({"usageMetadata": f.USAGE, "modelVersion": m})])
    if route.format is formats.Responses:
        f, m = formats.Responses, route.model
        kind = "response.failed"
        failed = f.buffered(m, status="failed", error={"code": "server_error", "message": f"Oops {routes.provider_key(route.family)}"})
        yield case("failed", [*chunks[:2], sse({"type": kind, "sequence_number": 2, "response": failed}, kind)])
        kind = "response.incomplete"
        short = f.buffered(m, status="incomplete", incomplete_details={"reason": "max_output_tokens"})
        yield case("incomplete", [*chunks[:-1], sse({"type": kind, "sequence_number": 20, "response": short}, kind)])
        yield case("done-marker", [*chunks, b"data: [DONE]\n\n"])


# --- models ---------------------------------------------------------------------------------------


def _models():
    from forgebench_gateway.providers import anthropic_chat, direct_chat, native, responses, vertex_chat, vertex_express

    catalog = direct_chat.text_models()
    extra = {"anthropic": anthropic_chat._OUTPUT_LIMITS, "openai": direct_chat.OPENAI_REASONING_MODELS | direct_chat.OPENAI_SEARCH_MODELS}
    for family in ("openai", "gemini", "anthropic"):
        for model in sorted(set(catalog[family]) | set(extra.get(family, ()))):
            yield family, CHAT, model, None
    for family, models in direct_chat.MODELS.items():
        for model in sorted(models):
            yield family, CHAT, model, None
    for model in sorted(vertex_express.MODELS):
        yield "vertex_express", CHAT, model, None
    for model in sorted(set(catalog["gemini"]) | {"gemini-3.8-flash-cyber"}):
        yield "vertex", CHAT, model, None
    for table, format in ((vertex_chat._CLAUDE_LIMITS, formats.Anthropic), (vertex_chat._MISTRAL, formats.OpenAIChat), (vertex_chat._OPENAPI, formats.OpenAIChat)):
        for model in sorted(table):
            yield "vertex", CHAT, model, format
    for model in sorted(responses.MANTLE_MODELS):
        yield "bedrock_mantle", RESPONSES, model, None
    for model in ("anthropic/claude-sonnet-4.5", "openai/gpt-5.4", "google/gemini-3-flash", "z-ai/glm-5.3", "minimax/minimax-m3", "meta-llama/llama-3.3-70b"):
        yield "openrouter", CHAT, model, None
    for model in ("whisper-1", "gpt-4o-transcribe", "gpt-4o-mini-transcribe"):
        yield "openai", TRANSCRIPTIONS, model, None
    for model in ("gpt-image-1", "gpt-image-1-mini", "gpt-image-1.5", "chatgpt-image-latest", "dall-e-2", "dall-e-3", "other-image"):
        yield "openai", IMAGES, model, None
        yield "openai", EDITS, model, None
    for model in ("gpt-5-nano", "gpt-5.4", "gpt-5.6-sol", "o3", "gpt-4.1"):
        yield "openai", RESPONSES, model, None
    for model in ("text-embedding-3-large", "text-embedding-ada-002"):
        yield "openai", EMBEDDINGS, model, None
    for model in ("gemini-embedding-001", "text-multilingual-embedding-002", "textembedding-gecko@003"):
        yield "vertex", EMBEDDINGS, model, None
    assert native.PROVIDERS


MODEL_PROBES = {
    "limit": {"max_tokens": 32}, "sampling": {"temperature": 0.2, "top_p": 0.9}, "penalties": {"presence_penalty": 0.1, "stop": ["END"]},
    "tools": {"tools": [FUNCTION], "tool_choice": "required"}, "effort": {"reasoning_effort": "high"}, "effort-none": {"reasoning_effort": "none"},
    "schema": {"response_format": {"type": "json_schema", "json_schema": {"name": "place", "strict": True, "schema": SCHEMA}}},
    "developer": {"messages": [{"role": "developer", "content": "Be brief."}, USER]}, "stream": {"stream": True},
}


def models():
    for family, path, model, format in _models():
        route = ROUTES[family, path].with_model(model, format)
        slug = model.replace("/", "_").replace(":", "_")
        # Search calls can't be priced, so they only work without a budget.
        accounting = "none" if "search" in model and family == "openai" else None
        yield route.case(f"model/{slug}/minimal", accounting=accounting)
        if path == CHAT:
            for name, probe in MODEL_PROBES.items():
                yield route.case(f"model/{slug}/{name}", accounting=accounting, **probe)
        if path == RESPONSES:
            yield route.case(f"model/{slug}/stream", stream=True)
            yield route.case(f"model/{slug}/reasoning", reasoning={"effort": "low"}, temperature=0.5)


# --- refusals -------------------------------------------------------------------------------------


def refusals():
    for (_, path), route in ROUTES.items():
        yield route.case("refusal/unknown-alias", {**route.body, "model": "missing"})
        yield route.case("header/unknown", accounting="none", headers=[("x-golden-unknown", "1")])
        if route.multipart:
            yield route.case("refusal/model-missing", {k: v for k, v in route.body.items() if k != "model"})
            yield route.case("body/truncated", raw=routes.multipart(route.body.items())[:-20])
            yield route.case("refusal/field-twice", [*route.body.items(), ("model", ALIAS)])
            continue
        yield route.case("refusal/model-missing", {k: v for k, v in route.body.items() if k != "model"})
        yield route.case("refusal/model-number", model=5)
        yield route.case("refusal/model-null", model=None)
        yield route.case("body/empty", raw=b"")
        yield route.case("body/list", raw=b"[]")
        yield route.case("body/truncated", raw=dumps(route.body)[:-1])
        yield route.case("body/trailing", raw=dumps(route.body) + b"x")
        yield route.case("body/bad-utf8", raw=dumps(route.body).replace(b"h", b"\xff", 1))
        yield route.case("body/nan", raw=dumps(route.body)[:-1] + b',"temperature":NaN}')
        yield route.case("body/duplicate", raw=dumps(route.body)[:-1] + b',"model":"public-alias"}')
        yield route.case("body/surrogate", raw=dumps(route.body)[:-1] + b',"user":"\\ud800"}')
        yield route.case("body/deep", raw=dumps(route.body)[:-1] + b',"metadata":' + b"[" * 600 + b"]" * 600 + b"}")
        yield route.case("body/big-number", raw=dumps(route.body)[:-1] + b',"seed":' + b"9" * 60 + b"}")
        yield route.case("body/exponent", raw=dumps(route.body)[:-1] + b',"temperature":1e0}')
        yield route.case("body/bom", raw=b"\xef\xbb\xbf" + dumps(route.body))
        yield route.case("body/spaced", raw=b"\n " + json.dumps(route.body, indent=2).encode() + b"\n")
        yield route.case("body/escaped", raw=json.dumps(route.body).replace("hello", "h\\u0065llo").encode())
        yield route.case("refusal/budget", policy={"client_budgets": {"client-a": {"daily": 1}}}, accounting="policy")
        yield route.case("refusal/no-price", policy={"model_prices": {"other": {"m": {"text": {"input_per_token": 1, "output_per_token": 1}}}}}, accounting="policy")
        yield route.case("refusal/no-grant", accounting="policy", operations=("/v1/models",))
        yield route.case("money/reserve-max", accounting="policy", policy={"model_prices": {
            route.family: {route.model: {"text": {"input_per_token": 3, "output_per_token": 15, "reserve_max_output": True}}}}})
    from forgebench_gateway.standalone_request_checks import _ROUTING_FIELDS

    openai, anthropic = ROUTES["openai", CHAT], ROUTES["anthropic", MESSAGES]
    for route in (openai, anthropic, ROUTES["openai", RESPONSES]):
        for name in sorted(_ROUTING_FIELDS) + ["client_id", "team_id"]:
            yield route.case(f"refusal/operator-{name}", **{name: "x"})
        for name, value in (("none", None), ("wrong", "Bearer nope"), ("basic", "Basic Z29sZGVu"), ("no-scheme", CLIENT_KEY), ("lower", f"bearer {CLIENT_KEY}"), ("two-spaces", f"Bearer  {CLIENT_KEY}"), ("empty", "Bearer "),
                            ("provider-key", f"Bearer {routes.provider_key(route.family)}")):
            yield _auth(route, f"refusal/auth-{name}", [] if value is None else [("authorization", value)])
        yield _auth(route, "auth/x-api-key", [("x-api-key", CLIENT_KEY)])
        yield _auth(route, "refusal/auth-both", [("x-api-key", CLIENT_KEY), ("authorization", f"Bearer {CLIENT_KEY}")])
        yield _auth(route, "refusal/auth-twice", [("authorization", f"Bearer {CLIENT_KEY}")] * 2)
        yield _auth(route, "refusal/auth-anthropic-shape", [("authorization", "Bearer nope"), ("anthropic-version", "2023-06-01")])
        yield _method(route, "GET")
        yield route.case("header/query", path=route.path + "?beta=true")
        yield route.case("header/idempotency-key", headers=[("idempotency-key", "k1")])
        for name, value in (("timeout", ("x-litellm-timeout", "5")), ("timeout-bad", ("x-litellm-timeout", "soon")), ("retries-zero", ("x-litellm-num-retries", "0")), ("beta-chat", ("openai-beta", "x")), ("organization", ("openai-organization", "org-1"))):
            yield route.case(f"header/{name}", headers=[value])
    for route in (anthropic, ROUTES["anthropic_compatible", MESSAGES], ROUTES["anthropic", COUNT]):
        for name, pairs in (("version", [("anthropic-version", "2023-06-01")]), ("version-other", [("anthropic-version", "2024-01-01")]), ("beta", [("anthropic-beta", "context-1m-2025-08-07")]),
                            ("beta-two", [("anthropic-beta", "b-two, a-one"), ]), ("beta-repeated", [("anthropic-beta", "b-two"), ("anthropic-beta", "a-one")]), ("retry-count", [("x-stainless-retry-count", "1")])):
            yield route.case(f"header/{name}", headers=pairs)
        yield route.case("header/beta-and-format", headers=[("anthropic-beta", "z-last")], output_config={"format": {"type": "json_schema", "schema": SCHEMA}})
    for route in (ROUTES["openai", COMPACT], ROUTES["openai", INPUT_TOKENS]):
        yield route.case("refusal/query", path=route.path + "?x=1")
        for name, pair in (("retry", ("x-stainless-retry-count", "1")), ("idempotency", ("idempotency-key", "k")), ("beta", ("openai-beta", "x"))):
            yield route.case(f"refusal/header-{name}", headers=[pair])


def _auth(route, name, headers):
    # The recorder adds a credential unless one is present, so an absent one is spelled as an empty header.
    case = route.case(name)
    case.headers = [*case.headers, *(headers or [("x-api-key", "")])]
    return case


def _method(route, method):
    case = route.case(f"refusal/method-{method.lower()}")
    case.method = method
    return case


# --- bridges --------------------------------------------------------------------------------------

GOOGLE_BODY = {"contents": [{"role": "user", "parts": [{"text": "Say hello."}]}]}
_CALL_TURN = {"role": "model", "parts": [{"functionCall": {"name": TOOL, "args": {"city": "Zürich"}}}]}
_RESULT_TURN = {"role": "user", "parts": [{"functionResponse": {"name": TOOL, "response": {"result": {"degrees": 12.0}}}}]}
_TURN = GOOGLE_BODY["contents"][0]
GOOGLE_TOOL = {"functionDeclarations": [{"name": TOOL, "description": "Weather", "parameters": {"type": "OBJECT", "properties": {"city": {"type": "STRING"}}, "required": ["city"]}}]}


def _generation(**config):
    return {"generationConfig": config}


GOOGLE_FIELDS = {
    "minimal": {}, "no-role": {"contents": [{"parts": [{"text": "Hi"}]}]}, "contents-string": {"contents": "Hi"}, "contents-empty": {"contents": []}, "unknown": {"goldenUnknown": 1},
    "system": {"systemInstruction": {"parts": [{"text": "Be"}, {"text": "brief."}]}}, "system-snake": {"system_instruction": {"parts": [{"text": "Be brief."}]}}, "system-string": {"systemInstruction": "Be brief."},
    "two-parts": {"contents": [{"role": "user", "parts": [{"text": "a"}, {"text": "ß"}]}]}, "multi-turn": {"contents": [_TURN, {"role": "model", "parts": [{"text": "Hi"}]}, _TURN]},
    "signed-text": {"contents": [_TURN, {"role": "model", "parts": [{"text": "Hi", "thoughtSignature": "c2ln"}]}, _TURN]}, "thought-text": {"contents": [_TURN, {"role": "model", "parts": [{"text": "hm", "thought": True}, {"text": "Hi"}]}, _TURN]},
    "tools": {"tools": [GOOGLE_TOOL]}, "tools-json-schema": {"tools": [{"functionDeclarations": [{"name": TOOL, "parametersJsonSchema": SCHEMA}]}]}, "tools-bare": {"tools": [{"functionDeclarations": [{"name": "clock"}]}]},
    "tools-search": {"tools": [{"googleSearch": {}}]}, "tool-round": {"tools": [GOOGLE_TOOL], "contents": [_TURN, _CALL_TURN, _RESULT_TURN]},
    "tool-round-signed": {"tools": [GOOGLE_TOOL], "contents": [_TURN, {"role": "model", "parts": [{**_CALL_TURN["parts"][0], "thoughtSignature": "c2ln"}]}, _RESULT_TURN]},
    "tool-round-ids": {"tools": [GOOGLE_TOOL], "contents": [_TURN, {"role": "model", "parts": [{"functionCall": {"id": "fc-1", "name": TOOL, "args": {}}}]}, {"role": "function", "parts": [{"functionResponse": {"id": "fc-1", "name": TOOL, "response": {"a": 1}}}]}]},
    "tool-orphan": {"tools": [GOOGLE_TOOL], "contents": [_RESULT_TURN]}, "mode-any": {"tools": [GOOGLE_TOOL], "toolConfig": {"functionCallingConfig": {"mode": "ANY"}}},
    "mode-named": {"tools": [GOOGLE_TOOL], "toolConfig": {"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": [TOOL]}}}, "mode-none": {"tools": [GOOGLE_TOOL], "tool_config": {"function_calling_config": {"mode": "NONE"}}},
    "mode-alone": {"toolConfig": {"functionCallingConfig": {"mode": "AUTO"}}}, "limit": _generation(maxOutputTokens=64), "sampling": _generation(temperature=0.5, topP=0.9), "top-k": _generation(topK=40), "seed": _generation(seed=7),
    "penalties": _generation(presencePenalty=0.1, frequencyPenalty=0.2), "stops": _generation(stopSequences=["END"]), "candidates-two": _generation(candidateCount=2), "snake-config": {"generation_config": {"max_output_tokens": 64}},
    "json": _generation(responseMimeType="application/json"), "json-schema": _generation(responseMimeType="application/json", responseJsonSchema=SCHEMA), "open-api-schema": _generation(responseMimeType="application/json", responseSchema={"type": "OBJECT", "properties": {"city": {"type": "STRING"}}}),
    "thinking-level": _generation(thinkingConfig={"thinkingLevel": "HIGH"}), "thinking-budget": _generation(thinkingConfig={"thinkingBudget": 2048, "includeThoughts": True}), "thinking-off": _generation(thinkingConfig={"thinkingBudget": 0}),
    "modalities": _generation(responseModalities=["TEXT"]), "modalities-image": _generation(responseModalities=["IMAGE"]), "inline-image": {"contents": [{"role": "user", "parts": [{"inlineData": {"mimeType": "image/png", "data": "aGk="}}]}]},
    "safety": {"safetySettings": []}, "cached": {"cachedContent": "cachedContents/1"},
}
GOOGLE = {"generate_content": "generateContent", "stream_generate_content": "streamGenerateContent", "count_tokens": "countTokens"}


def _google(family, method, name, body=GOOGLE_BODY, *, query="", alias=ALIAS, headers=None, replies=None, tool=False, ending="clean", **options):
    route = ROUTES[family, CHAT]
    if method == "stream_generate_content":
        answer = route.stream_reply("tool" if tool else ending)
        query = query or "?alt=sse"
    else:
        answer = Reply([dumps(route.format.buffered(route.model, tool=tool))])
    case = route.case(name, body, replies or ([] if method == "count_tokens" else [answer]), path=f"/v1beta/models/{alias}:{GOOGLE[method]}{query}", env=IDLE if ending == "idle" else None, **options)
    case.id = f"{family}/google_{method}/{name}"
    case.headers = [*case.headers, *(headers or [("x-goog-api-key", CLIENT_KEY if case.accounting == "policy" else TOKEN)])]
    return case


CHAT_POLICY = {"messages_via_chat": [ALIAS]}


def _via_chat(name, body, replies=None, model="gpt-4o-mini", policy=None, headers=(), **options):
    route = ROUTES["openai", CHAT].with_model(model)
    if replies is None:
        replies = [route.stream_reply("tool" if options.pop("tool", False) else options.pop("ending", "clean")) if body.get("stream") is True
                   else Reply([dumps(route.format.buffered(model, tool=options.pop("tool", False)))])]
    case = route.case(name, body, replies, path=MESSAGES, policy={**CHAT_POLICY, **(policy or {})}, headers=headers, **options)
    case.id = f"openai/messages_via_chat/{name}"
    return case


def bridges():
    families = ("openai", "anthropic", "gemini", "vertex", "vertex_express")
    for family in families:
        for method in ("generate_content", "stream_generate_content"):
            for name, value in GOOGLE_FIELDS.items():
                if family in ("openai", "gemini") or name in ("minimal", "system", "tools", "tool-round", "limit", "json-schema", "thinking-level", "tool-round-signed"):
                    yield _google(family, method, f"field/{name}", {**GOOGLE_BODY, **value})
            yield _google(family, method, "reply/tool", {**GOOGLE_BODY, "tools": [GOOGLE_TOOL]}, tool=True)
        for ending in formats.ENDINGS[1:] + ("no-terminal", "after-terminal"):
            yield _google(family, "stream_generate_content", f"stream/{ending}", ending=ending)
        for status in (400, 401, 429, 500):
            yield _google(family, "generate_content", f"error/{status}", replies=[Reply([dumps({"error": {"message": "secret detail", "code": status}})], status, [*JSON, ("retry-after", "3")])])
        yield _google(family, "generate_content", "error/connect", replies=[Reply(fail="connect")])
        for name in ("minimal", "system", "tools", "tool-round", "unknown", "limit"):
            yield _google(family, "count_tokens", f"field/{name}", {**GOOGLE_BODY, **GOOGLE_FIELDS[name]})
        yield _google(family, "count_tokens", "field/wrapped", {"generateContentRequest": {"model": f"models/{ALIAS}", **GOOGLE_BODY}})
    route = ROUTES["openai", CHAT]
    for reason in ("length", "content_filter", "tool_calls", None):
        body = route.format.buffered(route.model, finish=reason) if reason else {**route.format.buffered(route.model), "choices": []}
        yield _google("openai", "generate_content", f"reply/{str(reason).lower()}", replies=[Reply([dumps(body)])])
    for name, options in {"alt-json": {"query": "?alt=json"}, "alias-unknown": {"alias": "missing"}, "key-in-query": {"query": "?key=abc"}, "two-credentials": {"headers": [("x-goog-api-key", CLIENT_KEY), ("authorization", f"Bearer {CLIENT_KEY}")]},
                          "bearer": {"headers": [("authorization", f"Bearer {CLIENT_KEY}")]}, "wrong-key": {"headers": [("x-goog-api-key", "nope-golden")]}, "budget": {"policy": {"client_budgets": {"client-a": {"daily": 1}}}}}.items():
        yield _google("openai", "stream_generate_content", f"refusal/{name}", **options)
    yield _google("cohere", "generate_content", "refusal/family")

    for name, value in MESSAGES_FIELDS.items():
        body = {k: v for k, v in {**routes.MESSAGES_BODY, **value}.items() if not (v is None and k == "max_tokens")}
        yield _via_chat(f"field/{name}", body)
    yield _via_chat("reply/tool", {**routes.MESSAGES_BODY, "tools": [MESSAGE_TOOL]}, tool=True)
    yield _via_chat("stream/tool", {**routes.MESSAGES_BODY, "tools": [MESSAGE_TOOL], "stream": True}, tool=True)
    for ending in formats.ENDINGS + ("no-terminal", "after-terminal"):
        yield _via_chat(f"stream/{ending}", {**routes.MESSAGES_BODY, "stream": True}, ending=ending, env=IDLE if ending == "idle" else None)
    for name, body in _bodies(route).items():
        yield _via_chat(f"reply/{name.removeprefix('reply-')}-body", routes.MESSAGES_BODY, [Reply([body if isinstance(body, bytes) else dumps(body)])])
    for name, (status, body) in _errors(route).items():
        yield _via_chat(f"error/{name}", routes.MESSAGES_BODY, [Reply([body if isinstance(body, bytes) else dumps(body)], status, [*JSON, *LIMIT_HEADERS])])
    for model in ("gpt-5", "gpt-5.4", "o3", "gpt-4.1"):
        for name in ("tools", "system", "temperature", "tool-round"):
            yield _via_chat(f"model/{model}/{name}", {**routes.MESSAGES_BODY, **MESSAGES_FIELDS[name]}, model=model)
    for name, header in (("beta", ("anthropic-beta", "b")), ("version", ("anthropic-version", "2023-06-01")), ("version-other", ("anthropic-version", "2024-01-01"))):
        yield _via_chat(f"header/{name}", routes.MESSAGES_BODY, headers=[header])


# --- policies -------------------------------------------------------------------------------------


def policies():
    openai, anthropic, azure, customer = ROUTES["openai", CHAT], ROUTES["anthropic", MESSAGES], ROUTES["azure", CHAT], ROUTES["openai_compatible", CHAT]
    allowed, nothing = {"tool_allowlists": {ALIAS: [TOOL]}}, {"tool_allowlists": {ALIAS: []}}
    checked = {**allowed, "checked_chat_streams": [ALIAS]}
    # Tool rules on buffered Chat.
    for route in (openai, ROUTES["anthropic", CHAT], ROUTES["gemini", CHAT]):
        good = Reply([dumps(route.format.buffered(route.model, tool=True))])
        yield route.case("tool-rules/allowed", policy=allowed, tools=[FUNCTION], replies=[good])
        yield route.case("tool-rules/not-allowed", policy=allowed, tools=[CLOCK])
        yield route.case("tool-rules/none-allowed", policy=nothing, tools=[FUNCTION])
        yield route.case("tool-rules/no-tools", policy=allowed)
        yield route.case("tool-rules/reply-undeclared", policy=allowed, replies=[good])
        yield route.case("tool-rules/stream", policy=allowed, stream=True)
        yield route.case("tool-rules/history", policy=allowed, tools=[FUNCTION], messages=HISTORIES["tool-round"])
    other = json.loads(json.dumps(formats.OpenAIChat.buffered(openai.model, tool=True)).replace(TOOL, "clock"))
    yield openai.case("tool-rules/reply-other", policy=allowed, tools=[FUNCTION], replies=[Reply([dumps(other)])])
    # Checked streams.
    for route in (openai, azure, customer):
        for ending in formats.ENDINGS + ("tool",):
            tools = {"tools": [FUNCTION]} if ending == "tool" else {}
            yield route.case(f"checked-stream/{ending}", policy=checked, stream=True, replies=[route.stream_reply(ending)], env=IDLE if ending == "idle" else None, **tools)
        chunks, _ = route.format.stream(route.model, "tool")
        renamed = [c.replace(TOOL.encode(), b"clock") for c in chunks]
        yield route.case("checked-stream/tool-other", policy=checked, stream=True, tools=[FUNCTION], replies=[Reply(renamed, headers=SSE)])
        yield route.case("checked-stream/tool-undeclared", policy=checked, stream=True, replies=[Reply(chunks, headers=SSE)])
        yield route.case("checked-stream/tool-bad-arguments", policy=checked, stream=True, tools=[FUNCTION], replies=[Reply([c.replace(b'"arguments":"}"', b'"arguments":""') for c in chunks], headers=SSE)])
        yield route.case("checked-stream/two-choices", policy=checked, stream=True, tools=[FUNCTION], n=2)
        yield route.case("checked-stream/usage", policy=checked, stream=True, stream_options={"include_usage": True})
    # Checked Messages.
    rules = {**allowed, "checked_messages": [ALIAS]}
    for name, value in (("plain", {}), ("tool", {"tools": [MESSAGE_TOOL]}), ("tool-other", {"tools": [{**MESSAGE_TOOL, "name": "clock"}]}), *[(n, MESSAGES_FIELDS[n]) for n in ("server-tool", "mcp-servers", "tool-round", "thinking", "container", "system-blocks")]):
        for stream in (False, True):
            tool = name == "tool"
            answer = anthropic.stream_reply("tool" if tool else "clean") if stream else Reply([dumps(anthropic.format.buffered(anthropic.model, tool=tool))])
            yield anthropic.case(f"checked/{name}{'-stream' if stream else ''}", policy=rules, replies=[answer], **value, **({"stream": True} if stream else {}))
    for ending in formats.ENDINGS[1:] + ("no-terminal", "after-terminal"):
        yield anthropic.case(f"checked-stream/{ending}", policy=rules, stream=True, tools=[MESSAGE_TOOL], replies=[anthropic.stream_reply(ending)], env=IDLE if ending == "idle" else None)
    chunks, _ = anthropic.format.stream(anthropic.model, "tool")
    yield anthropic.case("checked-stream/tool-other", policy=rules, stream=True, tools=[MESSAGE_TOOL], replies=[Reply([c.replace(TOOL.encode(), b"clock") for c in chunks], headers=SSE)])
    yield ROUTES["anthropic", COUNT].case("checked/not-allowed", policy=rules, accounting="policy", tools=[{**MESSAGE_TOOL, "name": "clock"}])
    # Settled cost in a header.
    cost = {"response_cost_header": True, "cost_estimate_units_per_usd": 10**8}
    for route in (openai, anthropic, ROUTES["openai", RESPONSES], ROUTES["azure", RESPONSES], ROUTES["openai_compatible_responses", RESPONSES], ROUTES["openai", EMBEDDINGS], ROUTES["gemini", CHAT], ROUTES["openai", COMPACT]):
        yield route.case("cost-header/buffered", policy=cost)
        if route.path in STREAMING:
            yield route.case("cost-header/stream", policy=cost, stream=True)
            yield route.case("cost-header/no-usage", policy=cost, replies=[Reply([dumps(route.format.buffered(route.model, usage=None))])])
            yield route.case("cost-header/duplicate-key", policy=cost, replies=[Reply([b'{"usage":{},' + dumps(route.format.buffered(route.model))[1:]])])
    # Limits, teams and response headers.
    for route in (openai, anthropic):
        yield route.case("limits/client-minutes", policy={"client_limits": {"client-a": {"rpm": 5, "tpm": 10000}}})
        yield route.case("limits/client-minutes-stream", policy={"client_limits": {"client-a": {"rpm": 5, "tpm": 10000}}}, stream=True)
        yield route.case("limits/tokens-spent", policy={"client_limits": {"client-a": {"tpm": 1}}})
        yield route.case("limits/minutes-then-budget", policy={"client_limits": {"client-a": {"rpm": 5}}, "client_budgets": {"client-a": {"daily": 1}}})
        teams = {"client_teams": {"client-a": "team-a"}}
        yield route.case("limits/team", policy={**teams, "team_limits": {"team-a": {"rpm": 9}}, "client_limits": {"client-a": {"rpm": 5}}, "team_budgets": {"team-a": {"monthly": 10**12}}})
        yield route.case("limits/team-model-denied", policy={**teams, "team_models": {"team-a": []}})
        yield route.case("limits/team-operation-denied", policy={**teams, "team_operations": {"team-a": ["/v1/models"]}})
        yield route.case("limits/team-field", policy={**teams, "team_models": {"team-a": [ALIAS]}}, team_id="x")
        yield route.case("limits/not-in-team", policy={"client_teams": {"client-b": "team-a"}, "team_models": {"team-a": [ALIAS]}})
        yield route.case("limits/app-minutes", accounting="none", env={"FORGEBENCH_GATEWAY_RPM": "5", "FORGEBENCH_GATEWAY_TPM": "10000"})
        yield route.case("settings/correlation", env={"FORGEBENCH_GATEWAY_LITELLM_CORRELATION": "1"})
        yield route.case("settings/unversioned", env={"FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES": "1"}, path=route.path.removeprefix("/v1"))
        yield route.case("settings/unversioned-off", path=route.path.removeprefix("/v1"))
        for name, first in (("connect", Reply(fail="connect")), ("read", Reply(fail="read")), ("429", Reply([b"{}"], 429)), ("503", Reply([b"{}"], 503))):
            for headers in ((), [("x-litellm-num-retries", "0")]):
                yield route.case(f"retry/{name}{'-off' if headers else ''}", env={"FORGEBENCH_GATEWAY_MAX_ATTEMPTS": "3"}, replies=[first, route.default_reply()], headers=headers)
    # Pools and replicas.
    for family, route in (("openai", openai), ("anthropic", anthropic)):
        def pool(**extra):
            return {"FORGEBENCH_GATEWAY_MODELS": json.dumps({ALIAS: {"model": f"{family}/{route.model}", "strategy": "round_robin", "cooldown_seconds": 30, **extra, "deployments": [
                {"key_env": "FORGEBENCH_DEPLOYMENT_KEY_A"}, {"key_env": "FORGEBENCH_DEPLOYMENT_KEY_B"}]}}), "FORGEBENCH_DEPLOYMENT_KEY_A": "golden-key-pool-a", "FORGEBENCH_DEPLOYMENT_KEY_B": "golden-key-pool-b"}
        refused = Reply([dumps({"error": {"message": "Slow down", "type": "rate_limit_error"}})], 429)
        metered = Reply([dumps({"error": {"message": "Slow down"}, "usage": {"prompt_tokens": 1}})], 429)
        for name, extra, answers in (("first", {}, [route.default_reply()]), ("retry-429", {"retry_on_429": True}, [refused, route.default_reply()]), ("retry-429-twice", {"retry_on_429": True}, [refused, refused]),
                                     ("retry-429-metered", {"retry_on_429": True}, [metered, route.default_reply()]), ("no-retry-429", {}, [refused]), ("retry-429-stream", {"retry_on_429": True}, [refused, route.stream_reply()])):
            yield route.case(f"pool/{name}", env=pool(**extra), replies=answers, **({"stream": True} if name.endswith("stream") else {}))
        yield route.case("pool/session-state", env=pool(), **({"container": "c1"} if family == "anthropic" else {"store": True}))
    replicas = {"FORGEBENCH_GATEWAY_MODELS": json.dumps({ALIAS: ["azure/golden-east/gpt-prod", "azure/golden-west/gpt-prod"]}), "AZURE_API_KEY_GOLDEN_EAST": "golden-key-east", "AZURE_API_KEY_GOLDEN_WEST": "golden-key-west", "FORGEBENCH_GATEWAY_MAX_ATTEMPTS": "2"}
    for name, answers in (("first", [azure.default_reply()]), ("connect-then-second", [Reply(fail="connect"), azure.default_reply()]), ("429-then-second", [Reply([b"{}"], 429), azure.default_reply()]), ("503-then-second", [Reply([b"{}"], 503), azure.default_reply()]), ("both-refuse", [Reply(fail="connect")] * 2)):
        yield azure.case(f"replicas/{name}", env=replicas, replies=answers)
        yield azure.case(f"replicas/{name}-stream", env=replicas, replies=[azure.stream_reply() if r.status == 200 and not r.fail else r for r in answers], stream=True)


# --- hosted ---------------------------------------------------------------------------------------


def hosted_case(item):
    def raw(value):
        return base64.b64decode(value["base64"]) if isinstance(value, dict) else value.encode()

    route = ROUTES[item["family"], item["path"]].with_model(item["model"])
    answers = [Reply([raw(c) for c in r["chunks"]], r["status"], [tuple(h) for h in r["headers"]], r["end"], r.get("fail")) for r in item["replies"]]
    return route.case(
        f"hosted/{item['name']}", raw=raw(item["body"]), replies=answers, accounting=item["accounting"], note=item["origin"],
        headers=[tuple(h) for h in item["headers"]],
    )


def hosted():
    file = Path(__file__).with_name("hosted_inputs.json")
    for item in json.loads(file.read_text()) if file.exists() else ():
        yield hosted_case(item)


# --- coding agents --------------------------------------------------------------------------------
_CODEX_FUNCTION = {"type": "function", "name": "wait", "description": "Wait", "parameters": SCHEMA, "strict": False}
_CODEX_CUSTOM = {"type": "custom", "name": "exec", "description": "Run", "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}}
_CODEX_SPACE = {"type": "namespace", "name": "functions", "description": "Tools", "tools": [_CODEX_FUNCTION, _CODEX_CUSTOM]}
_CODEX_SEARCH = {"type": "web_search", "external_web_access": True}
_CODEX_MCP = {"type": "mcp", "server_label": "m", "server_url": "https://mcp.golden.example"}


def _added(*tools):
    return {"type": "additional_tools", "role": "developer", "id": "at_1", "tools": list(tools)}


def _codex_turn(*items):
    return {"input": [{"type": "message", "id": "msg_1", "role": "user", "content": [{"type": "input_text", "text": "Hi"}]}, *items]}


CODEX = {
    "namespace": {"tools": [_CODEX_SPACE]}, "custom": {"tools": [_CODEX_CUSTOM]},
    "namespace-bad-name": {"tools": [{**_CODEX_SPACE, "name": "a b"}]}, "namespace-empty": {"tools": [{**_CODEX_SPACE, "tools": []}]},
    "namespace-mcp": {"tools": [{**_CODEX_SPACE, "tools": [_CODEX_MCP]}]}, "namespace-search": {"tools": [{**_CODEX_SPACE, "tools": [_CODEX_SEARCH]}]},
    "custom-extra": {"tools": [{**_CODEX_CUSTOM, "server_url": "https://mcp.golden.example"}]}, "search-extra": {"tools": [{**_CODEX_SEARCH, "golden_unknown": 1}]},
    "metadata": {"client_metadata": {"session": "s1"}}, "metadata-null": {"client_metadata": None}, "metadata-number": {"client_metadata": {"session": 1}},
    "added-tools": _codex_turn(_added(_CODEX_SPACE)), "added-mcp": _codex_turn(_added(_CODEX_MCP)), "added-search": _codex_turn(_added(_CODEX_SEARCH)),
    "custom-round": _codex_turn({"type": "custom_tool_call", "id": "ctc_1", "status": "completed", "call_id": "call_1", "name": "exec", "input": "ls", "namespace": "functions"},
                                {"type": "custom_tool_call_output", "id": "ctco_1", "call_id": "call_1", "output": "a.txt"}),
    "function-round": _codex_turn({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "wait", "arguments": "{}", "namespace": "functions"},
                                  {"type": "function_call_output", "id": "fco_1", "call_id": "call_1", "output": [{"type": "input_text", "text": "done"}]}),
    "search-round": _codex_turn({"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "search", "query": "rust"}}),
}


def clients():
    route = ROUTES["openai", RESPONSES]
    for name, body in CODEX.items():
        yield route.case(f"codex/{name}", {**route.body, **body})
        if name in ("namespace", "added-tools", "custom-round"):
            yield route.case(f"codex/{name}-stream", {**route.body, **body, "stream": True})
    other = ROUTES["azure", RESPONSES]
    for name in ("namespace", "metadata", "custom-round"):  # Only OpenAI itself takes these.
        yield other.case(f"codex/{name}", {**other.body, **CODEX[name]})


STAGES = {
    "minimal": minimal, "fields": fields, "history": history, "pairs": pairs, "replies": replies, "endings": endings, "models": models, "refusals": refusals, "bridges": bridges, "policies": policies, "hosted": hosted, "clients": clients,
}


# --- strict holds ---------------------------------------------------------------------------------
_BIG_IMAGE = "data:image/png;base64," + base64.b64encode(PNG).decode()
_STRICT_ROUTES = [("openai", CHAT), ("anthropic", CHAT), ("gemini", CHAT), ("openrouter", CHAT), ("mistral", CHAT), ("anthropic", MESSAGES),
                  ("openai", RESPONSES), ("azure", RESPONSES), ("openai", COMPACT), ("openai", EMBEDDINGS), ("openai", SPEECH), ("openai", MODERATIONS), ("anthropic", COUNT)]


def strict():
    """The same requests without reserve_max_output in the policy. In a corpus of their own (record.py --strict)."""
    for key in _STRICT_ROUTES:
        route = ROUTES[key]
        path = key[1]
        for name, value in FIELDS[path].items():
            case = _field_case(route, name, value, "strict")
            case.accounting = "policy" if route.accounting == "policy" else case.accounting
            yield case
        if path in STREAMING:
            yield route.case("strict/stream", stream=True)
    openai, claude, items = ROUTES["openai", CHAT], ROUTES["anthropic", MESSAGES], ROUTES["openai", RESPONSES]
    for name, body in CODEX.items():
        yield items.case(f"strict/codex-{name}", {**items.body, **body}, accounting="policy")
    for name, options in {
        "two-choices": {"n": 2, "max_tokens": 9}, "choices-zero": {"n": 0, "max_tokens": 9}, "tier-priority": {"service_tier": "priority"}, "tier-flex": {"service_tier": "flex", "max_tokens": 9},
        "image": {"messages": [{"role": "user", "content": [_text, {"type": "image_url", "image_url": {"url": _BIG_IMAGE}}]}]},
        "image-in-schema": {"tools": [{"type": "function", "function": {"name": TOOL, "description": _BIG_IMAGE, "parameters": SCHEMA}}]},
    }.items():
        yield openai.case(f"strict/{name}", {**openai.body, **options}, accounting="policy")
    for name, options in {
        "tier-priority": {"service_tier": "priority"}, "speed-fast": {"speed": "fast"}, "geo-us": {"inference_geo": "us"}, "code-execution": {"tools": [{"type": "code_execution_20250825", "name": "code_execution"}]},
        "bash": {"tools": [{"type": "bash_20250124", "name": "bash"}]}, "mcp": {"mcp_servers": [{"type": "url", "url": "https://mcp.golden.example", "name": "m"}]},
        "compaction": {"context_management": {"edits": [{"type": "compact_20260112"}]}}, "image-in-arguments": {"messages": [
            USER, {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": TOOL, "input": {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": _BIG_IMAGE[22:]}}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": _BIG_IMAGE[22:]}}]}]}]},
    }.items():
        yield claude.case(f"strict/{name}", {**claude.body, **options}, accounting="policy")
    # Usage above the hold: possible for the model, and impossible.
    for name, prompt, completion in (("usage-above", 90_000, 9), ("usage-impossible", 3_000_000, 9), ("usage-long-answer", 11, 400_000)):
        reply = openai.format.buffered(openai.model)
        reply["usage"] = {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion}
        yield openai.case(f"strict/{name}", {**openai.body, "max_tokens": 9}, [Reply([dumps(reply)])], accounting="policy")


def all_cases(stages=None):
    if stages == ["strict"]:
        for case in strict():
            case.strict = True
            yield case
        return
    for name in stages or STAGES:
        yield from STAGES[name]()
