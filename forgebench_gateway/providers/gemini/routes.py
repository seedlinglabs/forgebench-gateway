"""Google Gen AI v1beta over the standalone native Chat execution path.

Grants use the registered route templates, independently for each method.
countTokens returns a local estimate. These routes accept inline inputs
and do not resolve external files, built-in tools or stateful resources.
"""

import json
import re
from functools import lru_cache

import httpx
from fastapi import HTTPException, Request
from fastapi.responses import JSONResponse

from ... import gemini_formats as formats
from ...gateway_core.errors import GatewayError
from ...gateway_core.results import GatewayCompletion, OwnedStream, by_event
from ...prompt_sizing import token_sizes
from .. import direct_chat, execution, vertex_express
from .chat import _MODEL
from .request import _DEVELOPER_LATEST, _GEMMA_2
from ..streams import SseEvents, drain_usage_tail

LIST = "/v1beta/models"
GET = LIST + "/{model:path}"
GENERATE = GET + ":generateContent"
STREAM = GET + ":streamGenerateContent"
COUNT = GET + ":countTokens"
POST = (GENERATE, STREAM, COUNT)
PATHS = frozenset((LIST, GET, *POST))


def supported(alias, target):
    # A provider registration alone also admits speech, embeddings, search
    # and Interactions models. Only expose known text Chat implementations.
    if not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.:@-]*(?:/[A-Za-z0-9_][A-Za-z0-9_.:@-]*)*", alias):
        return False
    family, model = target.family, target.model
    if family == "vertex_express":
        return model in vertex_express.MODELS
    if family == "vertex":
        return model in direct_chat.text_models().get("gemini", ()) and bool(_MODEL.fullmatch(model))
    if family == "openai":
        return direct_chat.supports_openai_bridge(model)
    if model not in direct_chat.text_models().get(family, ()):
        return False
    if family == "gemini":
        return bool(_MODEL.fullmatch(model)) or model in (
            _DEVELOPER_LATEST | _GEMMA_2 | {"gemini-robotics-er-2-preview"}
        )
    return family == "anthropic"


def discovery(request, aliases, allowed):
    methods = [path.rpartition(":")[2] for path in POST if path in allowed]

    def entry(alias):
        return {**formats.model_entry(alias), "supportedGenerationMethods": methods}

    if "model" in request.path_params:
        alias = request.path_params["model"]
        if alias not in aliases:
            raise HTTPException(404, "Model is not configured")
        return entry(alias)
    query = request.query_params
    size, offset = query.get("pageSize", "50"), query.get("pageToken", "0")
    if not re.fullmatch(r"[0-9]{1,4}", size) or not 1 <= int(size) <= 1000 or not re.fullmatch(
        r"[0-9]{1,10}", offset
    ):
        raise HTTPException(400, "Invalid model page")
    end = int(offset) + int(size)
    result = {"models": [entry(alias) for alias in aliases[int(offset):end]]}
    if end < len(aliases):
        result["nextPageToken"] = str(end)
    return result


def _credentials(request):
    # Refuse URL credentials even alongside a valid header. Scrub the scope
    # before the server writes its access log.
    if "key" in request.query_params:
        request.scope["query_string"] = b""
        raise HTTPException(400, "Send credentials in x-goog-api-key")
    names = (b"x-goog-api-key", b"x-api-key", b"authorization")
    headers = request.scope["headers"]
    if sum(name.lower() in names for name, _ in headers) != 1:
        raise HTTPException(401, "Invalid gateway token")
    request.scope["headers"] = [
        (b"x-api-key" if name.lower() == b"x-goog-api-key" else name, value)
        for name, value in headers
    ]
    return Request(request.scope, request.receive)


def install(app, invoke):
    async def handle(request: Request):
        try:
            response = await invoke(_credentials(request))
        except HTTPException as exc:
            return JSONResponse(formats.error_body(exc.status_code, exc.detail), exc.status_code)
        if isinstance(response, JSONResponse) and response.status_code >= 400:
            # Do not echo provider error details or headers into a different protocol.
            retry = response.headers.get("retry-after")
            headers = {"Retry-After": retry} if retry else {}
            if response.headers.get("x-should-retry") == "false":
                headers["x-should-retry"] = "false"
            return JSONResponse(
                formats.error_body(response.status_code, "Gateway request failed"),
                response.status_code, headers=headers,
            )
        return response

    for path in (LIST, GET, *POST):
        app.add_api_route(path, handle, methods=["POST" if path in POST else "GET"])


_FIELDS = {
    "contents", "systemInstruction", "system_instruction", "tools", "toolConfig", "tool_config",
    "generationConfig", "generation_config",
}

@lru_cache(maxsize=None)
def _spellings(names):
    result = {}
    for name in names:
        result[name] = name
        result[re.sub(r"[A-Z]", lambda m: "_" + m[0].lower(), name)] = name
    return result


_GENERATION_FIELDS = (
    "temperature", "seed", "topP", "topK", "maxOutputTokens", "stopSequences",
    "presencePenalty", "frequencyPenalty", "candidateCount", "responseModalities",
    "responseMimeType", "responseSchema", "responseJsonSchema", "thinkingConfig",
)


def _canonical(obj, names):
    """Accept one SDK spelling per field and reject options the bridge would silently ignore."""
    if not isinstance(obj, dict):
        raise ValueError
    fields = _spellings(names)
    result = {}
    for key, value in obj.items():
        name = fields.get(key)
        if name is None or name in result:
            raise ValueError
        result[name] = value
    return result


def _validate_choice(body, names):
    choice = body.get("toolConfig", body.get("tool_config"))
    if choice is None:
        return
    config = _canonical(choice, ("functionCallingConfig",))
    calling = _canonical(config.get("functionCallingConfig"), ("mode", "allowedFunctionNames"))
    mode = calling.get("mode")
    if not names or mode not in ("AUTO", "ANY", "NONE"):
        raise ValueError
    if "allowedFunctionNames" in calling:
        allowed = calling["allowedFunctionNames"]
        # A named tool choice can express only one required function.
        if (mode != "ANY" or not isinstance(allowed, list) or len(allowed) != 1
                or not isinstance(allowed[0], str) or allowed[0] not in names):
            raise ValueError


def _validate(body):
    if not isinstance(body, dict) or body.keys() - _FIELDS:
        raise ValueError
    if any(a in body and b in body for a, b in (
        ("toolConfig", "tool_config"), ("generationConfig", "generation_config"),
        ("systemInstruction", "system_instruction"),
    )):
        raise ValueError
    contents = body.get("contents")
    if not isinstance(contents, list) or not contents:
        raise ValueError
    instruction = body.get("systemInstruction", body.get("system_instruction", ""))
    if not isinstance(instruction, str):
        if not isinstance(instruction, dict) or not isinstance(instruction.get("parts"), list):
            raise ValueError
        if any(not isinstance(p, dict) or not isinstance(p.get("text"), str) for p in instruction["parts"]):
            raise ValueError
    for turn in contents:
        if not isinstance(turn, dict) or turn.get("role") not in (None, "model", "user", "function"):
            raise ValueError
        parts = turn.get("parts")
        if not isinstance(parts, list) or not parts:
            raise ValueError
        for part in parts:
            if not isinstance(part, dict):
                raise ValueError
            data = part.keys() - {"thought", "thoughtSignature", "thought_signature"}
            if data == {"text"} and isinstance(part["text"], str):
                continue
            allowed = ("functionCall", "function_call") if turn.get("role") == "model" else (
                "functionResponse", "function_response",
            )
            if len(data) != 1 or not data.issubset(allowed):
                raise ValueError
            function = part[next(iter(data))]
            if not isinstance(function, dict) or not isinstance(function.get("name"), str) or not function["name"]:
                raise ValueError
    tools = body.get("tools", [])
    if not isinstance(tools, list):
        raise ValueError
    names = set()
    for tool in tools:
        if not isinstance(tool, dict) or tool.keys() not in ({"functionDeclarations"}, {"function_declarations"}):
            raise ValueError
        declarations = next(iter(tool.values()))
        if not isinstance(declarations, list) or not declarations:
            raise ValueError
        for declaration in declarations:
            item = _canonical(declaration, ("name", "description", "parameters", "parametersJsonSchema"))
            name = item.get("name")
            if not isinstance(name, str) or not name or name in names:
                raise ValueError
            names.add(name)
            if ("parametersJsonSchema" in item and "parameters" in item) or not isinstance(
                item.get("parametersJsonSchema", item.get("parameters", {})), dict
            ) or not isinstance(item.get("description", ""), str):
                raise ValueError
    _validate_choice(body, names)
    cfg = _canonical(body.get("generationConfig", body.get("generation_config", {})), _GENERATION_FIELDS)
    for key in ("temperature", "topP", "presencePenalty", "frequencyPenalty"):
        if key in cfg and type(cfg[key]) not in (int, float):
            raise ValueError
    if type(cfg.get("seed", 0)) is not int or type(cfg.get("topK", 1)) is not int or cfg.get("topK", 1) <= 0:
        raise ValueError
    mime = cfg.get("responseMimeType", "text/plain")
    schemas = [cfg[key] for key in ("responseSchema", "responseJsonSchema") if key in cfg]
    if mime not in ("text/plain", "application/json") or (
        schemas and (mime != "application/json" or len(schemas) != 1 or not isinstance(schemas[0], dict))
    ):
        raise ValueError
    stops = cfg.get("stopSequences", [])
    if not isinstance(stops, list) or any(not isinstance(stop, str) for stop in stops):
        raise ValueError
    count = cfg.get("candidateCount", 1)
    limit = cfg.get("maxOutputTokens", 1)
    if type(count) is not int or count != 1 or type(limit) is not int or limit <= 0:
        raise ValueError
    if cfg.get("responseModalities", ["TEXT"]) != ["TEXT"]:
        raise ValueError
    if "thinkingConfig" in cfg:
        thinking = _canonical(cfg["thinkingConfig"], ("thinkingLevel", "thinkingBudget", "includeThoughts"))
        if thinking.get("includeThoughts", True) is not True:
            raise ValueError
        if ("thinkingLevel" in thinking) == ("thinkingBudget" in thinking):
            raise ValueError
        if "thinkingLevel" in thinking and thinking["thinkingLevel"] not in ("LOW", "MEDIUM", "HIGH"):
            raise ValueError
        if "thinkingBudget" in thinking and (
            type(thinking["thinkingBudget"]) is not int or thinking["thinkingBudget"] <= 0
        ):
            raise ValueError
    return cfg


def translate(request, body, path):
    alias = request.path_params["model"]
    if path == STREAM and request.query_params.getlist("alt") not in ([], ["sse"]):
        raise HTTPException(400, "Expected alt=sse")
    try:
        if path == COUNT and isinstance(body, dict) and body.keys() in (
            {"generateContentRequest"}, {"generate_content_request"}
        ):
            body = next(iter(body.values()))
            if not isinstance(body, dict) or body.pop("model", alias) not in (alias, "models/" + alias):
                raise ValueError
        generation = _validate(body)
        # Reject non-finite numbers and unpaired surrogates before any admission.
        json.dumps(body, allow_nan=False, ensure_ascii=False).encode()
        messages, extra, _ = formats.to_chat(body, alias)
        if "topK" in generation:
            extra["top_k"] = generation["topK"]
        if not any(m["role"] != "system" for m in messages):
            raise ValueError
        # The standalone Gemini adapter reads text signatures as a list.
        for message in messages:
            fields = message.get("provider_specific_fields")
            if fields and "thought_signature" in fields:
                fields["thought_signatures"] = [fields.pop("thought_signature")]
        return {"model": alias, "messages": messages, "stream": path == STREAM, **extra}
    except (TypeError, KeyError, ValueError, AttributeError, RecursionError, OverflowError) as exc:
        raise HTTPException(400, "Invalid or unsupported Gemini request") from exc


def estimate(target, body):
    prompt, _, bound = token_sizes(body["messages"], body)
    return execution.Call(COUNT, body["model"], target.family, target.model, False, prompt, 0, bound, None)


_CONVERSION_ERRORS = (TypeError, KeyError, ValueError, AttributeError, RecursionError, OverflowError)


async def _relay(chunks, alias):
    events = SseEvents()
    translator = formats.StreamTranslator(alias)
    done = False
    final = None
    try:
        async for chunk in chunks:
            for frame in events.feed(chunk):
                if frame.data is None:
                    continue
                if done:
                    raise ValueError
                if frame.done:
                    done = True
                    continue
                event = frame.event
                if not event or "error" in event:
                    raise ValueError
                try:
                    for item in translator.feed(event):
                        if item["candidates"][0].get("finishReason"):
                            final = item
                        else:
                            yield formats.sse(item)
                except _CONVERSION_ERRORS:
                    await drain_usage_tail(chunks)
                    raise
        # Drain the accounting iterator to natural EOF before publishing
        # success. An early close must not certify prefetched native usage.
        if not done or events.finish() is not None:
            raise ValueError
        for item in translator.close():
            if item["candidates"][0].get("finishReason"):
                final = item
        if final is None:
            raise ValueError
        yield formats.sse(final)
    except (GatewayError, httpx.HTTPError, TimeoutError, *_CONVERSION_ERRORS):
        yield formats.sse(formats.error_body(502, "Upstream stream failed"))


def convert(result, alias):
    if isinstance(result, GatewayCompletion):
        result.body = formats.from_chat(result.body, alias)
    else:
        # OwnedStream also closes a never-started relay on response.start failure.
        result.chunks = OwnedStream(_relay(by_event(result.chunks), alias), result.chunks)
    return result
