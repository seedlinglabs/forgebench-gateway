"""Stateless Azure OpenAI Responses over HTTP for one resolved operator target."""

import re
from collections.abc import AsyncIterator
from functools import partial
from sys import float_info

import httpx

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import OwnedStream, PassthroughResult
from . import (
    cloud_config,
    errors,
    openai_response_contract,
    responses,
    transport,
)
from .native import Target
from ..sse_frame import SseFrame

_V1_VERSIONS = frozenset({"preview", "latest", "v1"})
_DATED_VERSION = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}(?:-preview)?")
_DEPLOYMENT = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}")


def v1_destination(destination: tuple[tuple[str, str], ...], version: str):
    """Add explicit v1 opt-in to the resource resolved by standalone."""
    if version not in _V1_VERSIONS:
        raise ValueError("FORGEBENCH_GATEWAY_AZURE_RESPONSES_API_VERSION must select the Azure OpenAI v1 API")
    return (*destination, ("api_version", version))


def _url(target: Target) -> str:
    invalid = GatewayError(400, "Expected one configured Azure OpenAI Responses target")
    if (
        not isinstance(target, Target)
        or target.family != "azure"
        or target.replicas
        or not isinstance(target.model, str)
        or not _DEPLOYMENT.fullmatch(target.model)
        or not isinstance(target.key, str)
        or not re.fullmatch(r"[!-~]+", target.key)
        or type(target.timeout) not in (float, int)
        or not 0 < target.timeout <= float_info.max
    ):
        raise invalid
    try:
        destination = dict(target.destination)
        if len(target.destination) != 2 or destination.keys() != {
            "resource", "api_version",
        }:
            raise invalid
        resource = destination["resource"]
        cloud_config.destination("azure", {"AZURE_OPENAI_RESOURCE": resource})
    except (TypeError, ValueError):
        raise invalid from None
    version = destination["api_version"]
    if not isinstance(version, str) or (
        version not in _V1_VERSIONS and not _DATED_VERSION.fullmatch(version)
    ):
        raise invalid
    # LiteLLM 1.105.1's Azure Responses HTTP transform keeps the version query
    # for both paths. Only the v1 versions insert /v1 before /responses.
    path = "/openai/v1/responses" if version in _V1_VERSIONS else "/openai/responses"
    return f"https://{resource}.openai.azure.com{path}?api-version={version}"


class _Stream(responses._ResponsesStream):
    def __init__(self, alias: str, secrets: tuple[str, ...]):
        super().__init__(alias, secrets)
        self.terminal = False

    def _frame(self, frame: SseFrame) -> bytes:
        if frame.done:
            if not self.terminal:
                raise errors.stream_error(502, "Missing terminal Azure response")
            return frame.raw
        if frame.data is None:
            return frame.raw
        event = frame.event
        if event is None or self.terminal or not isinstance(kind := event.get("type"), str):
            raise errors.stream_error(502, "Invalid Azure Responses stream event")
        if kind in responses._TERMINAL:
            reply = event.get("response")
            if (
                not isinstance(reply, dict)
                or reply.get("object") != "response"
                or reply.get("status") != kind.removeprefix("response.")
            ):
                raise errors.stream_error(502, "Invalid terminal Azure response")
            self.terminal = True
        elif kind in ("error", "response.error") or event.get("error") is not None:
            self.terminal = True
        return super()._frame(frame)

    def finish(self) -> bytes:
        tail = self.events.finish()
        if not self.terminal or (tail is not None and tail.data is not None):
            raise errors.stream_error(502, "Incomplete Azure Responses stream")
        return tail.raw if tail else b""


async def _chunks(opened: transport.ProviderStream, secrets: tuple[str, ...]) -> AsyncIterator[bytes]:
    try:
        async for chunk in opened:
            yield chunk
    except (httpx.HTTPError, TimeoutError) as exc:
        raise errors.transport_error(exc, secrets=secrets) from exc


def prepare_responses(body: dict, *, target: Target):
    """Validate before admission and return the single provider dispatch."""
    url = _url(target)
    alias = body.get("model") if isinstance(body, dict) else None
    if not isinstance(alias, str) or not alias.isprintable():
        raise GatewayError(400, "Expected Azure Responses model alias")
    # Keep local calls self-contained. The shared transport also checks the
    # stateless top-level fields and forces store=false on the wire.
    tools = body.get("tools", [])
    choice = body.get("tool_choice")
    if (
        body.get("include", []) != []
        or not openai_response_contract._text_input(body.get("input"), replay=True)
        or not isinstance(tools, list)
        or any(
            not isinstance(tool, dict)
            or tool.keys() - {"type", "name", "description", "parameters", "strict"}
            for tool in tools
        )
        or (isinstance(choice, dict) and choice.keys() != {"type", "name"})
    ):
        raise GatewayError(400, "Unsupported Azure Responses request")
    responses._validate(body)
    try:
        responses._encode(body)
    except (TypeError, ValueError, RecursionError) as exc:
        raise GatewayError(400, "Invalid Azure Responses JSON") from exc
    return partial(_dispatch, url, body, target)


async def send_responses(body: dict, *, target: Target) -> PassthroughResult:
    """Send via a trusted Azure target with explicit resource and API version options."""
    return await prepare_responses(body, target=target)()


async def _dispatch(url: str, body: dict, target: Target) -> PassthroughResult:
    resource = dict(target.destination)["resource"]
    # A deployment may be a substring of the resource or its DNS suffix.
    # Redact entire values before a shorter name can fragment them.
    private = tuple(sorted((f"{resource}.openai.azure.com", target.model, resource), key=len, reverse=True))
    secrets = (target.key, *private)
    with transport.native_attempts(1, stream_idle=transport._stream_idle.get()):
        result = await responses._send(
            url,
            body,
            model=target.model,
            key=target.key,
            timeout=target.timeout,
            api_key_header="api-key",
            stream_type=_Stream,
            private_target=private,
        )
    result.headers = {
        name: errors.mask(value, secrets) for name, value in result.headers.items()
    }
    if result.chunks is not None:
        opened = result.chunks
        result.chunks = OwnedStream(_chunks(opened, secrets), opened)
    elif (
        result.json_body.get("status") not in ("completed", "failed", "incomplete")
        or "type" in result.json_body
        or "response" in result.json_body
    ):
        raise GatewayError(502, "Invalid terminal Azure response", upstream=True)
    return result
