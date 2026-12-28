"""Translate Gemini streamGenerateContent?alt=sse to chat completion events."""

import json
import time
from typing import Any
from uuid import uuid4

from ...gateway_core.errors import GatewayError, UnusableReply
from ...gateway_core.tokens import json_renderer
from ..errors import mask, stream_error
from .response import _BLOCKED, _message, finish_reason
from ..streams import NativeUsageEvidence, SseEvents
from ..usage import _grounded, gemini_usage, valid_gemini_text_usage
from ...sse_frame import SseFrame

_render = json_renderer(separators=(",", ":"))


class GeminiStream(NativeUsageEvidence):
    """One translator per call. Only a clean EOF after all candidates finish emits DONE."""

    def __init__(
        self,
        model: str,
        *,
        alias: str | None = None,
        secrets: tuple[str, ...] = (),
        require_usage: bool = False,
    ) -> None:
        self._require_usage = require_usage
        self.failure_frame = b""
        self._events = SseEvents()
        self._model = model
        self._alias = alias
        self._secrets = secrets
        self._id = ""
        self._head = ""  # The rendered fields that every chunk repeats.
        self._created = int(time.time())
        self._tools: dict[int, int] = {}
        self._ended: set[int] = set()
        self._usage: dict[str, Any] = {}
        self._grounding: list[dict[str, Any]] = []
        self._closed = False
        self._clean = True
        self._done = False
        self._final_snapshot = False
        self._usage_final = False

    @property
    def usage_final(self) -> bool:
        """True only after clean EOF verifies an independent native usage report."""
        return self._usage_final

    def _observe(self, frame: SseFrame) -> None:
        # Translation tolerates stray lines and replacement characters. Evidence
        # requires intact SSE, even for events the translator would ignore.
        raw = frame.raw
        if not raw.isascii():
            try:
                raw.decode("utf-8")
            except UnicodeDecodeError:
                self._clean = False
        if not (
            raw.startswith(b"data:") and raw.endswith(b"\n\n")
            and raw.find(b"\n") == len(raw) - 2 and b"\r" not in raw
        ):  # Anything but a single data line.
            for line in raw.split(b"\n"):
                line = line.removesuffix(b"\r")
                if b"\r" in line or (
                    line
                    and not line.startswith((b":", b"data:", b"event:", b"id:", b"retry:"))
                ):
                    self._clean = False
        if frame.data is None:
            return
        if self._done or not frame.data:
            self._clean = False
        if frame.done:
            self._done = True
            return

        body = frame.event
        if body is None:
            return  # Translation raises the existing provider error.
        feedback = body.get("promptFeedback")
        if body.get("candidates") or (
            isinstance(feedback, dict) and "blockReason" in feedback
        ):
            if self._ended and self._ended == self._tools.keys():
                self._clean = False
            self._final_snapshot = False
        if "usageMetadata" in body:
            meta = body["usageMetadata"]
            if self._final_snapshot and self._ended and self._ended == self._tools.keys():
                # A second terminal report must not replace a charge, even
                # when the replacement is internally consistent.
                self._clean = False
            # Never prove finality by merging partial snapshots. In particular,
            # no earlier cache or reasoning counts may leak into the report.
            self._final_snapshot = (
                valid_gemini_text_usage(meta)
                and "candidatesTokenCount" in meta
                and (self._usage.keys() <= meta.keys() or all(
                    key in meta or key not in self._usage
                    for key in (
                        "cachedContentTokenCount",
                        "thoughtsTokenCount",
                        "toolUsePromptTokenCount",
                        "cacheTokensDetails",
                        "promptTokensDetails",
                        "candidatesTokensDetails",
                    )
                ))
            )

    def _emit(self, choices: list[dict[str, Any]], usage: dict[str, Any] | None = None) -> bytes:
        if not self._head:
            self._head = "data: " + _render({
                "object": "chat.completion.chunk",
                "id": self._id,
                "created": self._created,
                "model": self._alias or self._model,
            })[:-1] + ',"choices":'
        tail = "}\n\n" if usage is None else f',"usage":{_render(usage)}}}\n\n'
        return f"{self._head}{_render(choices)}{tail}".encode()

    def _choice(
        self, candidate: dict[str, Any], position: int
    ) -> dict[str, Any] | None:
        index = candidate.get("index", position)
        if type(index) is not int or index < 0:
            raise UnusableReply("invalid Gemini candidate index")
        native = candidate.get("finishReason")
        parts = (candidate.get("content") or {}).get("parts") or []
        if not parts and not native:
            return None
        if index in self._ended:
            raise UnusableReply("Gemini candidate continued after finish")
        delta = _message([] if native in _BLOCKED else parts, self._tools.get(index, 0))
        # Streaming conveys thoughts as reasoning_content and signatures on the delta.
        delta.pop("images", None)
        delta.pop("thinking_blocks", None)
        if index in self._tools:
            delta.pop("role", None)
        self._tools[index] = self._tools.get(index, 0) + len(
            delta.get("tool_calls", [])
        )
        reason = None
        if native:
            if (
                not isinstance(native, str)
                or not native.strip()
                or native == "FINISH_REASON_UNSPECIFIED"
            ):
                self._clean = False
            self._ended.add(index)
            reason = finish_reason(
                native, bool(self._tools[index]) and native not in _BLOCKED
            )
        return {"index": index, "delta": delta, "finish_reason": reason}

    def _translate(self, frame: SseFrame) -> bytes:
        if not frame.data or frame.done:
            return b""
        body = frame.event
        if body is None:
            raise UnusableReply("invalid Gemini SSE payload")
        if "error" in body:
            error = body["error"]
            status = error.get("code") if isinstance(error, dict) else None
            if type(status) is not int or not 400 <= status <= 599:
                status = 502
            detail = error.get("message") if isinstance(error, dict) else error
            raise stream_error(
                status, mask(str(detail or "Gemini stream error"), self._secrets)
            )
        if not self._id:
            self._id = body.get("responseId") or f"chatcmpl-{uuid4()}"
            self._head = ""
            if body.get("modelVersion"):
                self._model = body["modelVersion"].partition("@")[0]
        # Usage snapshots are cumulative. Search evidence can precede the final counts.
        if self._require_usage and not isinstance(body.get("usageMetadata", {}), dict):
            raise UnusableReply("invalid Gemini usageMetadata")
        if body.get("usageMetadata"):
            self._usage.update(body["usageMetadata"])
        candidates = body.get("candidates") or []
        if not self._grounding and _grounded(body):
            self._grounding = [
                {"groundingMetadata": c["groundingMetadata"]}
                for c in candidates
                if c.get("groundingMetadata")
            ]
        if "blockReason" in (body.get("promptFeedback") or {}):
            candidates = [{"finishReason": "SAFETY"}]
        choices = [
            choice for i, c in enumerate(candidates) if (choice := self._choice(c, i))
        ]
        return self._emit(choices) if choices else b""

    def _read(self, frame: SseFrame) -> bytes:
        try:
            self._observe(frame)
            return self._translate(frame)
        except (KeyError, TypeError, ValueError, AttributeError, RecursionError) as exc:
            raise UnusableReply("malformed Gemini stream event") from exc

    def _usage_chunk(self) -> bytes:
        if self._require_usage and not valid_gemini_text_usage(self._usage):
            return b""
        usage = gemini_usage(
            {"usageMetadata": self._usage, "candidates": self._grounding}
        )
        return self._emit([], usage=usage) if usage else b""

    def _failure(self, exc: GatewayError) -> bytes:
        self._closed = True
        if not self._require_usage or not (usage := self._usage_chunk()):
            raise exc
        # The relay cannot yield a final usage chunk if we raise on the same call.
        error = {
            "message": mask(str(exc.detail), self._secrets),
            "code": str(exc.status_code),
        }
        self.failure_frame = b"data: " + json.dumps({"error": error}).encode() + b"\n\n"
        return usage + self.failure_frame

    def feed(self, chunk: bytes) -> bytes:
        if self._closed:
            return b""
        out = []
        try:
            for frame in self._events.feed(chunk):
                out.append(self._read(frame))
        except GatewayError as exc:
            try:
                out.append(self._failure(exc))
            except GatewayError:
                exc.delivered = b"".join(out)  # See streams.each_event.
                raise
        return b"".join(out)

    def finish(self) -> bytes:
        if self._closed:
            return b""
        self._closed = True
        tail = self._events.finish()
        out = b""
        try:
            if tail:
                self._clean = False
                out = self._read(tail)
            if not self._ended or self._ended != self._tools.keys():
                raise UnusableReply("Gemini stream ended before finishReason")
        except GatewayError as exc:
            return out + self._failure(exc)
        usage = self._usage_chunk()
        if self._require_usage and not usage:
            raise UnusableReply("missing or invalid Gemini usageMetadata")
        self._usage_final = self._clean and self._final_snapshot and bool(usage)
        return out + usage + b"data: [DONE]\n\n"
